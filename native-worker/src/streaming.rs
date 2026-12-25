//! Bounded capture DSP. CPAL timestamps select positions on a shared 16 kHz timeline.
//! Mono conversion and the 50 ms RMS ducking policy come from the implemented Talk audio path.
use crate::protocol::Failure;
use rubato::{
    Resampler, SincFixedIn, SincInterpolationParameters, SincInterpolationType, WindowFunction,
};
use std::collections::{BTreeMap, VecDeque};

pub const RATE: u32 = 16_000;
pub const WINDOW: usize = 800;
pub const HOLDBACK: u64 = RATE as u64 / 2;
const MAX_AHEAD: u64 = RATE as u64 * 5;

#[derive(Clone, Copy, Debug)]
pub enum Source {
    Microphone,
    System,
}
pub struct Block {
    pub source: Source,
    pub at: i64,
    pub rate: u32,
    pub samples: Vec<f32>,
}

struct Window {
    mic: Vec<f32>,
    system: Vec<f32>,
}
pub struct Mixer {
    windows: BTreeMap<u64, Window>,
    pub cursor: u64,
    pub late_samples: u64,
}
impl Mixer {
    pub fn new() -> Self {
        Self {
            windows: BTreeMap::new(),
            cursor: 0,
            late_samples: 0,
        }
    }
    pub fn push(&mut self, source: Source, at: i64, samples: &[f32]) -> Result<(), Failure> {
        if at.saturating_add(samples.len() as i64) > (self.cursor + MAX_AHEAD) as i64 {
            return Err(Failure::new(
                "timestamp_out_of_range",
                "Audio timestamp exceeds bounded mixer window",
            ));
        }
        for (index, sample) in samples.iter().enumerate() {
            let position = at + index as i64;
            if position < 0 {
                continue;
            }
            let position = position as u64;
            if position < self.cursor {
                self.late_samples += 1;
                continue;
            }
            let key = position / WINDOW as u64;
            let window = self.windows.entry(key).or_insert_with(|| Window {
                mic: vec![0.; WINDOW],
                system: vec![0.; WINDOW],
            });
            let target = match source {
                Source::Microphone => &mut window.mic,
                Source::System => &mut window.system,
            };
            target[(position % WINDOW as u64) as usize] =
                if sample.is_finite() { *sample } else { 0. };
        }
        Ok(())
    }
    pub fn drain(
        &mut self,
        until: u64,
        mut write: impl FnMut(&[f32]) -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        while self.cursor < until {
            let key = self.cursor / WINDOW as u64;
            let offset = (self.cursor % WINDOW as u64) as usize;
            let length = (WINDOW - offset).min((until - self.cursor) as usize);
            let mixed = if let Some(window) = self.windows.get(&key) {
                let mic = &window.mic[offset..offset + length];
                let system = &window.system[offset..offset + length];
                // Existing audio/ffmpeg_mixer.rs AudioMixer::mix policy: mic RMS > .01 ducks system to .60.
                let rms = (mic.iter().map(|x| x * x).sum::<f32>() / mic.len().max(1) as f32).sqrt();
                let gain = if rms > 0.01 { 0.60 } else { 1.0 };
                mic.iter()
                    .zip(system)
                    .map(|(m, s)| (m + s * gain).clamp(-1., 1.))
                    .collect::<Vec<_>>()
            } else {
                vec![0.; length]
            };
            write(&mixed)?;
            self.cursor += length as u64;
            if offset + length == WINDOW {
                self.windows.remove(&key);
            }
        }
        Ok(())
    }
    #[cfg(test)]
    fn buffered_windows(&self) -> usize {
        self.windows.len()
    }
}

/// Stateful band-limited resampling; history survives callbacks and the filter tail is flushed.
/// Timestamp discontinuities over 20 ms reset only that source, preserving real gaps in the mix.
pub struct SourceResampler {
    source: Source,
    rate: u32,
    resampler: SincFixedIn<f32>,
    pending: VecDeque<f32>,
    origin: i64,
    total_input: u64,
    total_output: u64,
    initialized: bool,
}
impl SourceResampler {
    pub fn new(source: Source, rate: u32) -> Result<Self, Failure> {
        if !(8_000..=192_000).contains(&rate) {
            return Err(Failure::new(
                "unsupported_audio",
                "Supported device rates are 8–192 kHz",
            ));
        }
        let resampler = SincFixedIn::<f32>::new(
            RATE as f64 / rate as f64,
            2.,
            SincInterpolationParameters {
                sinc_len: 512,
                f_cutoff: 0.95,
                interpolation: SincInterpolationType::Cubic,
                oversampling_factor: 512,
                window: WindowFunction::BlackmanHarris2,
            },
            1024,
            1,
        )
        .map_err(|e| Failure::new("resample_failed", e))?;
        Ok(Self {
            source,
            rate,
            resampler,
            pending: VecDeque::new(),
            origin: 0,
            total_input: 0,
            total_output: 0,
            initialized: false,
        })
    }
    pub fn push(&mut self, block: Block, mixer: &mut Mixer) -> Result<(), Failure> {
        if block.rate != self.rate {
            return Err(Failure::new(
                "device_changed",
                "Capture sample rate changed",
            ));
        }
        let expected =
            self.origin + (self.total_input as f64 * RATE as f64 / self.rate as f64).round() as i64;
        if self.initialized && (block.at - expected).abs() > RATE as i64 / 50 {
            self.finish(mixer)?;
            *self = Self::new(self.source, self.rate)?;
        }
        if !self.initialized {
            self.origin = block.at;
            self.initialized = true;
        }
        self.total_input += block.samples.len() as u64;
        self.pending.extend(block.samples);
        while self.pending.len() >= self.resampler.input_frames_next() {
            let count = self.resampler.input_frames_next();
            let input = self.pending.drain(..count).collect::<Vec<_>>();
            let output = self
                .resampler
                .process(&[input], None)
                .map_err(|e| Failure::new("resample_failed", e))?;
            self.emit(&output[0], mixer)?;
        }
        Ok(())
    }
    /// Call before draining the mixer to `until`. Loopback sends no callbacks during silence, so
    /// a source that stopped must release its tail now; later it would land behind the cursor.
    pub fn flush_idle(&mut self, until: u64, mixer: &mut Mixer) -> Result<(), Failure> {
        if self.initialized && self.origin + (self.total_output as i64) < until as i64 {
            self.finish(mixer)?;
            *self = Self::new(self.source, self.rate)?;
        }
        Ok(())
    }
    fn emit(&mut self, samples: &[f32], mixer: &mut Mixer) -> Result<(), Failure> {
        // Pinned SincFixedIn emits a shorter first block for lookahead, not prepended silence.
        // Subtracting output_delay here would cut actual audio off both ends.
        let at = self.origin + self.total_output as i64;
        let expected_end =
            self.origin + (self.total_input as f64 * RATE as f64 / self.rate as f64).round() as i64;
        let skip = (self.origin - at).max(0).min(samples.len() as i64) as usize;
        let length = (expected_end - at).max(0).min(samples.len() as i64) as usize;
        if length > skip {
            mixer.push(self.source, at + skip as i64, &samples[skip..length])?;
        }
        self.total_output += samples.len() as u64;
        Ok(())
    }
    pub fn finish(&mut self, mixer: &mut Mixer) -> Result<(), Failure> {
        if !self.initialized {
            return Ok(());
        }
        let input = self.pending.drain(..).collect::<Vec<_>>();
        // Rubato rejects an empty final chunk; the loop below still flushes its tail.
        if !input.is_empty() {
            let output = self
                .resampler
                .process_partial(Some(&[input]), None)
                .map_err(|e| Failure::new("resample_failed", e))?;
            self.emit(&output[0], mixer)?;
        }
        let expected = (self.total_input as f64 * RATE as f64 / self.rate as f64).round() as u64;
        while self.total_output < expected {
            let output = self
                .resampler
                .process_partial::<Vec<f32>>(None, None)
                .map_err(|e| Failure::new("resample_failed", e))?;
            self.emit(&output[0], mixer)?;
        }
        self.initialized = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn timestamp_alignment_is_independent_of_callback_arrival_order() {
        let mut mixer = Mixer::new();
        mixer.push(Source::System, 800, &vec![0.5; 800]).unwrap();
        mixer.push(Source::Microphone, 0, &vec![0.25; 800]).unwrap();
        mixer
            .push(Source::Microphone, 800, &vec![0.25; 800])
            .unwrap();
        let mut output = vec![];
        mixer
            .drain(1600, |v| {
                output.extend_from_slice(v);
                Ok(())
            })
            .unwrap();
        assert!(output[..800].iter().all(|v| (*v - 0.25).abs() < 0.0001));
        assert!(output[800..].iter().all(|v| (*v - 0.55).abs() < 0.0001));
        assert_eq!(mixer.buffered_windows(), 0);
    }
    #[test]
    fn multi_hour_synthetic_timeline_stays_bounded_and_drains_partial_tail() {
        let mut mixer = Mixer::new();
        let samples = vec![0.05; 800];
        let mut written = 0_u64;
        // Two hours of timestamped audio, streamed in 50 ms blocks; no wall-clock wait.
        for index in 0..144_000_u64 {
            mixer
                .push(Source::Microphone, (index * 800) as i64, &samples)
                .unwrap();
            mixer
                .drain((index + 1) * 800, |v| {
                    written += v.len() as u64;
                    Ok(())
                })
                .unwrap();
            assert!(mixer.buffered_windows() <= 1);
        }
        mixer
            .push(Source::System, written as i64, &[0.3; 17])
            .unwrap();
        mixer
            .drain(written + 17, |v| {
                assert_eq!(v, [0.3; 17]);
                Ok(())
            })
            .unwrap();
        assert_eq!(mixer.cursor, 115_200_017);
    }
    #[test]
    fn resampling_flush_preserves_duration_and_gap() {
        let mut mixer = Mixer::new();
        let mut resampler = SourceResampler::new(Source::Microphone, 48000).unwrap();
        for i in 0..10 {
            resampler
                .push(
                    Block {
                        source: Source::Microphone,
                        at: i * 160,
                        rate: 48000,
                        samples: vec![0.2; 480],
                    },
                    &mut mixer,
                )
                .unwrap();
        }
        resampler.finish(&mut mixer).unwrap();
        let mut out = vec![];
        mixer
            .drain(1600, |v| {
                out.extend_from_slice(v);
                Ok(())
            })
            .unwrap();
        assert_eq!(out.len(), 1600);
        assert!(out[400..1200].iter().all(|v| (*v - 0.2).abs() < 0.005));
        assert!(
            out[1580..].iter().any(|v| v.abs() > 0.05),
            "last nonzero {:?}; delay {}; total {}",
            out.iter().rposition(|v| v.abs() > 0.05),
            resampler.resampler.output_delay(),
            resampler.total_output
        );
        let mut resampler = SourceResampler::new(Source::System, 48000).unwrap();
        resampler
            .push(
                Block {
                    source: Source::System,
                    at: 2400,
                    rate: 48000,
                    samples: vec![0.4; 2400],
                },
                &mut mixer,
            )
            .unwrap();
        resampler.finish(&mut mixer).unwrap();
        let mut tail = vec![];
        mixer
            .drain(3200, |v| {
                tail.extend_from_slice(v);
                Ok(())
            })
            .unwrap();
        assert!(tail[..800].iter().all(|v| *v == 0.));
        assert!(tail[1000..1400].iter().all(|v| (*v - 0.4).abs() < 0.005));
    }
    #[test]
    fn system_audio_resuming_after_silence_is_not_late() {
        let mut mixer = Mixer::new();
        let mut system = SourceResampler::new(Source::System, 48000).unwrap();
        let mut out = vec![];
        // Loopback delivers no callbacks while nothing plays: 100 ms, two idle seconds, 100 ms.
        for tick in 0..250_i64 {
            if !(10..210).contains(&tick) && tick < 220 {
                system
                    .push(
                        Block {
                            source: Source::System,
                            at: tick * 160,
                            rate: 48000,
                            samples: vec![0.4; 480],
                        },
                        &mut mixer,
                    )
                    .unwrap();
            }
            let safe = ((tick + 1) as u64 * 160).saturating_sub(HOLDBACK);
            system.flush_idle(safe, &mut mixer).unwrap();
            mixer
                .drain(safe, |v| {
                    out.extend_from_slice(v);
                    Ok(())
                })
                .unwrap();
        }
        assert_eq!(mixer.late_samples, 0);
        assert!(out[1500..1590].iter().any(|v| v.abs() > 0.05));
        assert!(out[1700..30000].iter().all(|v| *v == 0.));
    }
    #[test]
    fn finish_succeeds_when_input_ends_on_a_chunk_boundary() {
        let mut mixer = Mixer::new();
        let mut mic = SourceResampler::new(Source::Microphone, 48000).unwrap();
        // 32 * 480 == 15 * 1024, so nothing is pending when the gap or stop arrives.
        for i in 0..32 {
            mic.push(
                Block {
                    source: Source::Microphone,
                    at: i * 160,
                    rate: 48000,
                    samples: vec![0.2; 480],
                },
                &mut mixer,
            )
            .unwrap();
        }
        assert!(mic.pending.is_empty());
        mic.finish(&mut mixer).unwrap();
        assert!(mic.total_output >= 32 * 160);
    }
}
