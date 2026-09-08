//! Stream WAV frames directly to disk, checkpoint its header and metadata once per second.
//! On restart the data length, not an unfinished header, determines recoverable complete frames.
use crate::{
    protocol::Failure,
    storage::{CaptureError, Recording, Store},
    streaming::RATE,
};
use std::{
    fs::{self, File, OpenOptions},
    io::{BufWriter, Read, Seek, SeekFrom, Write},
};

const HEADER: u64 = 44;
const MAX_DATA: u64 = u32::MAX as u64 - 36;
pub struct Journal {
    store: Store,
    pub record: Recording,
    writer: BufWriter<File>,
    frames: u64,
    last_sync: u64,
}
impl Journal {
    pub fn create(store: Store, mut record: Recording) -> Result<Self, Failure> {
        let folder = store.folder(&record.id)?;
        fs::create_dir_all(&folder)?;
        let path = folder.join("audio.wav");
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .read(true)
            .open(&path)?;
        write_header(&mut file, 0)?;
        file.sync_all()?;
        record.audio_path = path.to_string_lossy().into_owned();
        store.save_metadata(&record)?;
        Ok(Self {
            store,
            record,
            writer: BufWriter::with_capacity(64 * 1024, file),
            frames: 0,
            last_sync: 0,
        })
    }
    pub fn write(&mut self, samples: &[f32]) -> Result<(), Failure> {
        if (self.frames + samples.len() as u64) * 4 > MAX_DATA {
            return Err(Failure::new(
                "wav_size_limit",
                "WAV reached its 4 GiB format limit; the completed audio is retained",
            ));
        }
        for sample in samples {
            self.writer.write_all(&sample.to_le_bytes())?;
        }
        self.frames += samples.len() as u64;
        if self.frames - self.last_sync >= RATE as u64 {
            self.checkpoint()?;
        }
        Ok(())
    }
    pub fn checkpoint(&mut self) -> Result<(), Failure> {
        self.writer.flush()?;
        write_header(self.writer.get_mut(), self.frames * 4)?;
        self.writer.get_mut().seek(SeekFrom::End(0))?;
        self.writer.get_ref().sync_all()?;
        self.record.duration_seconds = self.frames as f64 / RATE as f64;
        self.store.save_metadata(&self.record)?;
        self.last_sync = self.frames;
        Ok(())
    }
    pub fn finish(mut self, error: Option<CaptureError>) -> Result<Recording, Failure> {
        self.record.status = if error.is_some() {
            "failed"
        } else {
            "recorded"
        }
        .into();
        self.record.error = error;
        self.checkpoint()?;
        Ok(self.record.clone())
    }
}

fn write_header(file: &mut File, data_bytes: u64) -> Result<(), Failure> {
    if data_bytes > MAX_DATA {
        return Err(Failure::new("invalid_audio", "WAV exceeds RIFF size limit"));
    }
    file.seek(SeekFrom::Start(0))?;
    file.write_all(b"RIFF")?;
    file.write_all(&((data_bytes + 36) as u32).to_le_bytes())?;
    file.write_all(b"WAVEfmt ")?;
    file.write_all(&16_u32.to_le_bytes())?;
    file.write_all(&3_u16.to_le_bytes())?; // IEEE float
    file.write_all(&1_u16.to_le_bytes())?;
    file.write_all(&RATE.to_le_bytes())?;
    file.write_all(&(RATE * 4).to_le_bytes())?;
    file.write_all(&4_u16.to_le_bytes())?;
    file.write_all(&32_u16.to_le_bytes())?;
    file.write_all(b"data")?;
    file.write_all(&(data_bytes as u32).to_le_bytes())?;
    Ok(())
}

pub fn recover_interrupted(store: &Store) -> Result<usize, Failure> {
    let mut count = 0;
    for mut record in store.list()? {
        if !matches!(record.status.as_str(), "recording" | "finalizing") {
            continue;
        }
        let path = store.folder(&record.id)?.join("audio.wav");
        store.check_file(&path)?;
        let result = (|| -> Result<u64, Failure> {
            let mut file = OpenOptions::new().read(true).write(true).open(&path)?;
            let length = file.metadata()?.len();
            if length < HEADER {
                return Err(Failure::new(
                    "invalid_audio",
                    "Interrupted WAV header is incomplete",
                ));
            }
            let mut header = [0_u8; 44];
            file.read_exact(&mut header)?;
            if &header[0..4] != b"RIFF"
                || &header[8..16] != b"WAVEfmt "
                || &header[36..40] != b"data"
                || u16::from_le_bytes([header[20], header[21]]) != 3
                || u32::from_le_bytes(header[24..28].try_into().unwrap()) != RATE
            {
                return Err(Failure::new(
                    "invalid_audio",
                    "Interrupted file is not worker float WAV",
                ));
            }
            let bytes = (length - HEADER) / 4 * 4;
            file.set_len(HEADER + bytes)?;
            write_header(&mut file, bytes)?;
            file.sync_all()?;
            Ok(bytes / 4)
        })();
        match result {
            Ok(frames) => {
                record.duration_seconds = frames as f64 / RATE as f64;
                record.status = "interrupted".into();
                record.recovered = true;
                record.error = Some(CaptureError {
                    code: "interrupted".into(),
                    message: "Recovered complete audio frames after recording process interruption"
                        .into(),
                });
                count += 1;
            }
            Err(error) => {
                record.status = "failed".into();
                record.error = Some(CaptureError {
                    code: error.code.into(),
                    message: error.message,
                });
            }
        }
        store.save_metadata(&record)?;
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{Devices, Sources};
    fn record() -> Recording {
        Recording {
            id: uuid::Uuid::new_v4().to_string(),
            title: "Synthetic recovery".into(),
            started_at: chrono::Utc::now().to_rfc3339(),
            duration_seconds: 0.,
            audio_path: String::new(),
            transcript: None,
            status: "recording".into(),
            sources: Sources::default(),
            devices: Devices::default(),
            error: None,
            recovered: false,
        }
    }
    #[test]
    fn stale_header_and_partial_frame_recover_without_audio_capture() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path().to_path_buf()).unwrap();
        let recording = record();
        let id = recording.id.clone();
        let mut journal = Journal::create(store.clone(), recording).unwrap();
        journal.write(&vec![0.25; 16000]).unwrap();
        drop(journal);
        // Simulate a killed writer: append frames past last synced header plus two torn bytes.
        let mut file = OpenOptions::new()
            .append(true)
            .open(store.folder(&id).unwrap().join("audio.wav"))
            .unwrap();
        file.write_all(&0.5_f32.to_le_bytes()).unwrap();
        file.write_all(&[1, 2]).unwrap();
        file.sync_all().unwrap();
        drop(file);
        assert_eq!(recover_interrupted(&store).unwrap(), 1);
        let record = store.get(&id).unwrap();
        assert_eq!(record.status, "interrupted");
        assert!(record.recovered);
        assert_eq!(store.samples(&id).unwrap().len(), 16001);
        assert_eq!(store.samples(&id).unwrap()[16000], 0.5);
        assert_eq!(recover_interrupted(&store).unwrap(), 0);
    }
    #[test]
    fn streaming_past_old_limit_and_error_retains_playable_audio() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path().to_path_buf()).unwrap();
        let recording = record();
        let id = recording.id.clone();
        let mut journal = Journal::create(store.clone(), recording).unwrap();
        let one_second = vec![0.1; RATE as usize];
        for _ in 0..305 {
            journal.write(&one_second).unwrap();
        }
        let record = journal
            .finish(Some(CaptureError {
                code: "device_error".into(),
                message: "Synthetic disconnect".into(),
            }))
            .unwrap();
        assert_eq!(record.duration_seconds, 305.);
        assert_eq!(record.status, "failed");
        assert_eq!(store.samples(&id).unwrap().len(), 305 * RATE as usize);
        assert_eq!(recover_interrupted(&store).unwrap(), 0);
    }
}
