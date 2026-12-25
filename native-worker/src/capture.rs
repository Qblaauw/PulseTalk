use crate::{
    audio_processing::audio_to_mono,
    journal::Journal,
    protocol::Failure,
    storage::{CaptureError, DeviceInfo, Devices, Recording, Sources, Store},
    streaming::{Block, Mixer, Source, SourceResampler, HOLDBACK, RATE},
};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use serde_json::{json, Value};
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

#[derive(Default)]
struct Metrics {
    frames: AtomicU64,
    queued: AtomicU64,
    dropped: AtomicU64,
    late: AtomicU64,
    last_mic_ms: AtomicU64,
    faulted: AtomicBool,
    error: Mutex<Option<CaptureError>>,
}
impl Metrics {
    fn fail(&self, code: &str, message: impl ToString) {
        if !self.faulted.swap(true, Ordering::SeqCst) {
            if let Ok(mut error) = self.error.lock() {
                *error = Some(CaptureError {
                    code: code.into(),
                    message: message.to_string(),
                });
            }
        }
    }
    fn error(&self) -> Option<CaptureError> {
        self.error.lock().ok().and_then(|e| e.clone()).or_else(|| {
            self.faulted.load(Ordering::SeqCst).then(|| CaptureError {
                code: "capture_failed".into(),
                message: "Capture callback failed".into(),
            })
        })
    }
    fn status(&self) -> Value {
        json!({"durationSeconds":self.frames.load(Ordering::SeqCst) as f64/RATE as f64,"queuedBlocks":self.queued.load(Ordering::SeqCst),"droppedBlocks":self.dropped.load(Ordering::SeqCst),"lateSamples":self.late.load(Ordering::SeqCst),"error":self.error()})
    }
}

/// WASAPI capture instants are shared QPC timestamps (CPAL 0.15.3 stream.rs).
/// One shared anchor maps both devices to the recording's monotonic timeline.
/// Never anchor on `timestamp.callback`: CPAL reads it from IAudioClock, which reports 0 until
/// that stream's clock starts, so the first block would place all later audio days ahead.
struct Clock {
    origin: Instant,
    anchor: Mutex<Option<(cpal::StreamInstant, i64)>>,
}
impl Clock {
    /// Timeline position of a block's first sample; `duration` is the length of the block.
    fn at(&self, info: &cpal::InputCallbackInfo, duration: Duration) -> i64 {
        let capture = info.timestamp().capture;
        let mut anchor = self.anchor.lock().unwrap_or_else(|e| e.into_inner());
        let (base, position) = *anchor.get_or_insert_with(|| {
            let start = self.origin.elapsed().as_secs_f64() - duration.as_secs_f64();
            (capture, (start * RATE as f64).round() as i64)
        });
        let delta = capture
            .duration_since(&base)
            .map(|d| d.as_secs_f64())
            .unwrap_or_else(|| {
                -base
                    .duration_since(&capture)
                    .unwrap_or_default()
                    .as_secs_f64()
            });
        position + (delta * RATE as f64).round() as i64
    }
}

pub struct Capture {
    pub id: String,
    stop: mpsc::Sender<()>,
    done: mpsc::Receiver<Result<Recording, Failure>>,
    metrics: Arc<Metrics>,
}
impl Capture {
    pub fn start(
        store: Store,
        title: String,
        sources: Sources,
    ) -> Result<(Self, Recording), Failure> {
        if !sources.microphone && !sources.system_audio {
            return Err(Failure::new(
                "invalid_args",
                "Enable microphone or systemAudio",
            ));
        }
        if sources.system_audio && !cfg!(target_os = "windows") {
            return Err(Failure::new(
                "unsupported",
                "System loopback is available on Windows only",
            ));
        }
        let record = Recording {
            id: uuid::Uuid::new_v4().to_string(),
            title,
            started_at: chrono::Utc::now().to_rfc3339(),
            duration_seconds: 0.,
            audio_path: String::new(),
            transcript: None,
            status: "recording".into(),
            sources,
            devices: Devices::default(),
            error: None,
            recovered: false,
        };
        let id = record.id.clone();
        let metrics = Arc::new(Metrics::default());
        let worker_metrics = metrics.clone();
        let (stop, stop_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let (done_tx, done) = mpsc::sync_channel(1);
        thread::spawn(move || {
            let result = run_capture(store, record, stop_rx, &ready_tx, worker_metrics);
            if let Err(error) = &result {
                let _ = ready_tx.send(Err(Failure::new(error.code, &error.message)));
            }
            let _ = done_tx.send(result);
        });
        let record = ready_rx
            .recv_timeout(Duration::from_secs(15))
            .map_err(|e| Failure::new("capture_failed", e))??;
        Ok((
            Self {
                id,
                stop,
                done,
                metrics,
            },
            record,
        ))
    }
    pub fn status(&self) -> Value {
        self.metrics.status()
    }
    pub fn poll(&self) -> Option<Result<Recording, Failure>> {
        match self.done.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(_) => Some(Err(Failure::new("capture_failed", "Capture thread exited"))),
        }
    }
    pub fn stop(self) -> Result<Recording, Failure> {
        let _ = self.stop.send(());
        self.done
            .recv_timeout(Duration::from_secs(30))
            .map_err(|e| Failure::new("capture_failed", e))?
    }
}

fn run_capture(
    store: Store,
    mut record: Recording,
    stop: mpsc::Receiver<()>,
    ready: &mpsc::SyncSender<Result<Recording, Failure>>,
    metrics: Arc<Metrics>,
) -> Result<Recording, Failure> {
    #[cfg(target_os = "windows")]
    let host =
        cpal::host_from_id(cpal::HostId::Wasapi).map_err(|e| Failure::new("device_error", e))?;
    #[cfg(not(target_os = "windows"))]
    let host = cpal::default_host();
    let origin = Instant::now();
    let clock = Arc::new(Clock {
        origin,
        anchor: Mutex::new(None),
    });
    let (sender, receiver) = mpsc::sync_channel::<Block>(128);
    let mut streams = Vec::new();
    let mut mic = None;
    let mut system = None;
    if record.sources.microphone {
        let device = host
            .default_input_device()
            .ok_or_else(|| Failure::new("device_not_found", "No default microphone"))?;
        let config = device
            .default_input_config()
            .map_err(|e| Failure::new("device_error", e))?;
        record.devices.microphone = Some(device_info(&device, &config)?);
        mic = Some(SourceResampler::new(
            Source::Microphone,
            config.sample_rate().0,
        )?);
        streams.push(build_stream(
            &device,
            &config,
            Source::Microphone,
            sender.clone(),
            clock.clone(),
            metrics.clone(),
        )?);
    }
    if record.sources.system_audio {
        let device = host
            .default_output_device()
            .ok_or_else(|| Failure::new("device_not_found", "No default system playback device"))?;
        // Existing Talk Windows semantics: output config, input stream on output endpoint.
        // CPAL 0.15.3 device.rs enables AUDCLNT_STREAMFLAGS_LOOPBACK for this endpoint.
        let config = device
            .default_output_config()
            .map_err(|e| Failure::new("device_error", e))?;
        record.devices.system_audio = Some(device_info(&device, &config)?);
        system = Some(SourceResampler::new(
            Source::System,
            config.sample_rate().0,
        )?);
        streams.push(build_stream(
            &device,
            &config,
            Source::System,
            sender.clone(),
            clock.clone(),
            metrics.clone(),
        )?);
    }
    drop(sender);
    let microphone = record.sources.microphone;
    let mut journal = Journal::create(store, record)?;
    for stream in &streams {
        if let Err(error) = stream.play() {
            metrics.fail("device_error", error);
        }
    }
    if metrics.faulted.load(Ordering::SeqCst) {
        drop(streams);
        let error = metrics.error().unwrap();
        let message = error.message.clone();
        let _ = journal.finish(Some(error));
        return Err(Failure::new("device_error", message));
    }
    if ready.send(Ok(journal.record.clone())).is_err() {
        drop(streams);
        return journal.finish(Some(CaptureError {
            code: "host_disconnected".into(),
            message: "Host disconnected during capture startup".into(),
        }));
    }
    let mut mixer = Mixer::new();
    loop {
        match stop.try_recv() {
            Ok(()) | Err(mpsc::TryRecvError::Disconnected) => break,
            Err(mpsc::TryRecvError::Empty) => (),
        }
        if metrics.faulted.load(Ordering::SeqCst) {
            break;
        }
        match receiver.recv_timeout(Duration::from_millis(20)) {
            Ok(block) => {
                if let Err(error) = process(block, &mut mic, &mut system, &mut mixer, &metrics) {
                    metrics.fail(error.code, error.message);
                    break;
                }
                for block in receiver.try_iter() {
                    if let Err(error) = process(block, &mut mic, &mut system, &mut mixer, &metrics)
                    {
                        metrics.fail(error.code, error.message);
                        break;
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => (),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                metrics.fail("device_error", "All capture streams disconnected");
                break;
            }
        }
        let elapsed = origin.elapsed();
        if microphone
            && elapsed.as_millis() as u64 > metrics.last_mic_ms.load(Ordering::SeqCst) + 5000
        {
            metrics.fail(
                "device_stalled",
                "Microphone has not supplied audio for five seconds",
            );
            break;
        }
        let until = (elapsed.as_secs_f64() * RATE as f64) as u64;
        // A 500 ms holdback absorbs callback jitter and resampler filter delay.
        let safe = until.saturating_sub(HOLDBACK) / crate::streaming::WINDOW as u64
            * crate::streaming::WINDOW as u64;
        let flushed = [&mut mic, &mut system]
            .into_iter()
            .flatten()
            .try_for_each(|source| source.flush_idle(safe, &mut mixer));
        if let Err(error) =
            flushed.and_then(|()| mixer.drain(safe, |samples| journal.write(samples)))
        {
            metrics.fail(error.code, error.message);
            break;
        }
        metrics.frames.store(mixer.cursor, Ordering::SeqCst);
        metrics.late.store(mixer.late_samples, Ordering::SeqCst);
        if mixer.late_samples > 0 {
            metrics.fail(
                "audio_late",
                "Audio arrived after the 500 ms mixing buffer; partial recording retained",
            );
            break;
        }
    }
    let stopped_at = (origin.elapsed().as_secs_f64() * RATE as f64).round() as u64;
    // Drop joins native callback threads before draining their queued blocks and DSP tail.
    drop(streams);
    for block in receiver.try_iter() {
        if let Err(error) = process(block, &mut mic, &mut system, &mut mixer, &metrics) {
            metrics.fail(error.code, error.message);
        }
    }
    for source in [&mut mic, &mut system].into_iter().flatten() {
        if let Err(error) = source.finish(&mut mixer) {
            metrics.fail(error.code, error.message);
        }
    }
    if let Err(error) = mixer.drain(stopped_at, |samples| journal.write(samples)) {
        metrics.fail(error.code, error.message);
    }
    metrics.frames.store(mixer.cursor, Ordering::SeqCst);
    metrics.late.store(mixer.late_samples, Ordering::SeqCst);
    journal.finish(metrics.error())
}

fn process(
    block: Block,
    mic: &mut Option<SourceResampler>,
    system: &mut Option<SourceResampler>,
    mixer: &mut Mixer,
    metrics: &Metrics,
) -> Result<(), Failure> {
    metrics.queued.fetch_sub(1, Ordering::SeqCst);
    let source = match block.source {
        Source::Microphone => mic,
        Source::System => system,
    };
    source
        .as_mut()
        .ok_or_else(|| Failure::new("internal", "Unexpected capture source"))?
        .push(block, mixer)
}
fn device_info(
    device: &cpal::Device,
    config: &cpal::SupportedStreamConfig,
) -> Result<DeviceInfo, Failure> {
    if config.channels() == 0 || config.channels() > 32 {
        return Err(Failure::new(
            "unsupported_audio",
            "Unsupported device channel count",
        ));
    }
    Ok(DeviceInfo {
        name: device.name().map_err(|e| Failure::new("device_error", e))?,
        sample_rate: config.sample_rate().0,
        channels: config.channels(),
    })
}
fn build_stream(
    device: &cpal::Device,
    config: &cpal::SupportedStreamConfig,
    source: Source,
    sender: mpsc::SyncSender<Block>,
    clock: Arc<Clock>,
    metrics: Arc<Metrics>,
) -> Result<cpal::Stream, Failure> {
    macro_rules! build {
        ($sample:ty) => {
            typed_stream::<$sample>(
                device,
                &config.clone().into(),
                source,
                sender,
                clock,
                metrics,
            )
        };
    }
    match config.sample_format() {
        cpal::SampleFormat::F32 => build!(f32),
        cpal::SampleFormat::F64 => build!(f64),
        cpal::SampleFormat::I8 => build!(i8),
        cpal::SampleFormat::I16 => build!(i16),
        cpal::SampleFormat::I32 => build!(i32),
        cpal::SampleFormat::I64 => build!(i64),
        cpal::SampleFormat::U8 => build!(u8),
        cpal::SampleFormat::U16 => build!(u16),
        cpal::SampleFormat::U32 => build!(u32),
        cpal::SampleFormat::U64 => build!(u64),
        _ => Err(Failure::new(
            "unsupported_audio",
            "Device sample format is unsupported",
        )),
    }
}
fn typed_stream<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    source: Source,
    sender: mpsc::SyncSender<Block>,
    clock: Arc<Clock>,
    metrics: Arc<Metrics>,
) -> Result<cpal::Stream, Failure>
where
    T: cpal::SizedSample + Copy + 'static,
    f32: cpal::FromSample<T>,
{
    let rate = config.sample_rate.0;
    let channels = config.channels;
    let errors = metrics.clone();
    device
        .build_input_stream(
            config,
            move |data: &[T], info: &cpal::InputCallbackInfo| {
                if metrics.faulted.load(Ordering::SeqCst) {
                    return;
                }
                if data.len() > rate as usize * channels as usize / 2 {
                    metrics.fail(
                        "audio_block_too_large",
                        "Device callback exceeded bounded block size",
                    );
                    return;
                }
                let frames = data.len() / channels as usize;
                let at = clock.at(info, Duration::from_secs_f64(frames as f64 / rate as f64));
                if matches!(source, Source::Microphone) {
                    metrics
                        .last_mic_ms
                        .store(clock.origin.elapsed().as_millis() as u64, Ordering::SeqCst);
                }
                let floats = data
                    .iter()
                    .map(|v| v.to_sample::<f32>())
                    .collect::<Vec<_>>();
                let samples = audio_to_mono(&floats, channels);
                metrics.queued.fetch_add(1, Ordering::SeqCst);
                if sender
                    .try_send(Block {
                        source,
                        at,
                        rate,
                        samples,
                    })
                    .is_err()
                {
                    metrics.queued.fetch_sub(1, Ordering::SeqCst);
                    metrics.dropped.fetch_add(1, Ordering::SeqCst);
                    metrics.fail(
                        "audio_queue_overflow",
                        "Capture writer could not keep up; partial recording retained",
                    );
                }
            },
            move |error| errors.fail("device_error", error),
            None,
        )
        .map_err(|e| Failure::new("device_error", e))
}
