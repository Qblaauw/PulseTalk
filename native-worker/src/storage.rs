use crate::protocol::Failure;
use serde::{Deserialize, Serialize};
use std::{fs, io::Write, path::PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Recording {
    pub id: String,
    pub title: String,
    pub started_at: String,
    pub duration_seconds: f64,
    pub audio_path: String,
    pub transcript: Option<String>,
    pub status: String,
    #[serde(default)]
    pub sources: Sources,
    #[serde(default)]
    pub devices: Devices,
    #[serde(default)]
    pub error: Option<CaptureError>,
    #[serde(default)]
    pub recovered: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Sources {
    pub microphone: bool,
    pub system_audio: bool,
}
impl Default for Sources {
    fn default() -> Self {
        Self {
            microphone: true,
            system_audio: false,
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceInfo {
    pub name: String,
    pub sample_rate: u32,
    pub channels: u16,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Devices {
    pub microphone: Option<DeviceInfo>,
    pub system_audio: Option<DeviceInfo>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptureError {
    pub code: String,
    pub message: String,
}

#[derive(Clone)]
pub struct Store {
    pub root: PathBuf,
}
impl Store {
    pub fn new(root: PathBuf) -> Result<Self, Failure> {
        if !root.is_absolute() {
            return Err(Failure::new("invalid_args", "--data-dir must be absolute"));
        }
        fs::create_dir_all(root.join("recordings"))?;
        Ok(Self {
            root: root.canonicalize()?,
        })
    }
    pub fn folder(&self, id: &str) -> Result<PathBuf, Failure> {
        let parsed = uuid::Uuid::parse_str(id)
            .map_err(|_| Failure::new("invalid_args", "Invalid recording ID"))?;
        if parsed.to_string() != id {
            return Err(Failure::new(
                "invalid_args",
                "Recording ID must be canonical",
            ));
        }
        let folder = self.root.join("recordings").join(id);
        if folder.exists()
            && !folder
                .canonicalize()?
                .starts_with(self.root.join("recordings"))
        {
            return Err(Failure::new(
                "invalid_path",
                "Recording path escapes data directory",
            ));
        }
        Ok(folder)
    }
    pub fn get(&self, id: &str) -> Result<Recording, Failure> {
        let folder = self.folder(id)?;
        self.check_file(&folder.join("recording.json"))?;
        let mut record: Recording =
            serde_json::from_slice(&fs::read(folder.join("recording.json")).map_err(|e| {
                Failure::new(
                    if e.kind() == std::io::ErrorKind::NotFound {
                        "not_found"
                    } else {
                        "storage_error"
                    },
                    e,
                )
            })?)?;
        record.audio_path = folder.join("audio.wav").to_string_lossy().into_owned();
        if record.id != id {
            return Err(Failure::new(
                "invalid_data",
                "Recording metadata ID mismatch",
            ));
        }
        Ok(record)
    }
    pub fn list(&self) -> Result<Vec<Recording>, Failure> {
        let mut records = Vec::new();
        for entry in fs::read_dir(self.root.join("recordings"))? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let id = entry.file_name().to_string_lossy().into_owned();
            if uuid::Uuid::parse_str(&id).is_err() {
                continue;
            }
            // Incomplete/invalid metadata is surfaced, never silently invented.
            if entry.path().join("recording.json").exists() {
                let mut record = self.get(&id)?;
                record.transcript = None;
                records.push(record);
            }
        }
        records.sort_by(|a, b| b.started_at.cmp(&a.started_at));
        Ok(records)
    }
    pub fn save_metadata(&self, record: &Recording) -> Result<(), Failure> {
        let folder = self.folder(&record.id)?;
        fs::create_dir_all(&folder)?;
        let mut tmp = tempfile::NamedTempFile::new_in(&folder)?;
        serde_json::to_writer_pretty(&mut tmp, record)?;
        tmp.write_all(b"\n")?;
        tmp.as_file().sync_all()?;
        tmp.persist(folder.join("recording.json"))
            .map_err(|e| Failure::new("storage_error", e))?;
        Ok(())
    }
    #[cfg(test)]
    pub fn save_audio(&self, mut record: Recording, samples: &[f32]) -> Result<Recording, Failure> {
        let folder = self.folder(&record.id)?;
        fs::create_dir_all(&folder)?;
        let tmp = tempfile::NamedTempFile::new_in(&folder)?;
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 16000,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        {
            let mut writer = hound::WavWriter::new(tmp.as_file(), spec)
                .map_err(|e| Failure::new("storage_error", e))?;
            for sample in samples {
                writer
                    .write_sample(*sample)
                    .map_err(|e| Failure::new("storage_error", e))?;
            }
            writer
                .finalize()
                .map_err(|e| Failure::new("storage_error", e))?;
        }
        tmp.as_file().sync_all()?;
        let path = folder.join("audio.wav");
        tmp.persist(&path)
            .map_err(|e| Failure::new("storage_error", e))?;
        record.audio_path = path.to_string_lossy().into_owned();
        record.duration_seconds = samples.len() as f64 / 16000.0;
        record.status = "recorded".into();
        self.save_metadata(&record)?;
        Ok(record)
    }
    #[cfg(test)]
    pub fn samples(&self, id: &str) -> Result<Vec<f32>, Failure> {
        let path = self.folder(id)?.join("audio.wav");
        self.check_file(&path)?;
        if fs::metadata(&path)?.len() > 80_000_000 {
            return Err(Failure::new(
                "audio_too_large",
                "Recording exceeds inference limit",
            ));
        }
        let mut reader =
            hound::WavReader::open(path).map_err(|e| Failure::new("invalid_audio", e))?;
        let spec = reader.spec();
        if spec.channels != 1
            || spec.sample_rate != 16000
            || spec.sample_format != hound::SampleFormat::Float
        {
            return Err(Failure::new(
                "invalid_audio",
                "Expected worker mono 16 kHz float WAV",
            ));
        }
        reader
            .samples::<f32>()
            .map(|s| s.map_err(|e| Failure::new("invalid_audio", e)))
            .collect()
    }
    pub fn transcribe_chunks(
        &self,
        id: &str,
        mut transcribe: impl FnMut(Vec<f32>) -> Result<String, Failure>,
    ) -> Result<String, Failure> {
        let path = self.folder(id)?.join("audio.wav");
        self.check_file(&path)?;
        let mut reader =
            hound::WavReader::open(path).map_err(|e| Failure::new("invalid_audio", e))?;
        let spec = reader.spec();
        if spec.channels != 1
            || spec.sample_rate != 16000
            || spec.sample_format != hound::SampleFormat::Float
        {
            return Err(Failure::new(
                "invalid_audio",
                "Expected mono 16 kHz float WAV",
            ));
        }
        let mut samples = reader.samples::<f32>();
        let mut text = String::new();
        loop {
            let chunk = samples
                .by_ref()
                .take(30 * 16000)
                .map(|s| s.map_err(|e| Failure::new("invalid_audio", e)))
                .collect::<Result<Vec<_>, _>>()?;
            if chunk.is_empty() {
                break;
            }
            let part = transcribe(chunk)?;
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(part.trim());
        }
        Ok(text)
    }
    pub fn check_file(&self, path: &std::path::Path) -> Result<(), Failure> {
        if path.exists()
            && !path
                .canonicalize()?
                .starts_with(self.root.join("recordings"))
        {
            return Err(Failure::new(
                "invalid_path",
                "File escapes recording directory",
            ));
        }
        Ok(())
    }
    pub fn delete(&self, id: &str) -> Result<(), Failure> {
        self.get(id)?;
        fs::remove_dir_all(self.folder(id)?)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn audio_survives_restart_and_delete_is_confined() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().to_path_buf()).unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        let record = Recording {
            id: id.clone(),
            title: "Fixture".into(),
            started_at: "2026-09-08T00:00:00Z".into(),
            duration_seconds: 0.,
            audio_path: String::new(),
            transcript: None,
            status: "recording".into(),
            sources: Sources::default(),
            devices: Devices::default(),
            error: None,
            recovered: false,
        };
        store.save_audio(record, &vec![0.125; 16000]).unwrap();
        let reopened = Store::new(dir.path().to_path_buf()).unwrap();
        assert_eq!(reopened.list().unwrap()[0].duration_seconds, 1.);
        assert_eq!(reopened.samples(&id).unwrap(), vec![0.125; 16000]);
        assert!(reopened.delete("../outside").is_err());
        reopened.delete(&id).unwrap();
        assert!(reopened.list().unwrap().is_empty());
    }
}
