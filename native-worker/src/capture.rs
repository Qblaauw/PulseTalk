use crate::{
    protocol::Failure,
    short_audio::ShortAudioCapture,
    storage::{Recording, Store},
};
use std::{sync::mpsc, thread, time::Duration};

pub struct Capture {
    pub id: String,
    stop: mpsc::Sender<()>,
    done: mpsc::Receiver<Result<Recording, Failure>>,
}
impl Capture {
    pub fn start(store: Store, title: String) -> Result<(Self, Recording), Failure> {
        let record = Recording {
            id: uuid::Uuid::new_v4().to_string(),
            title,
            started_at: chrono::Utc::now().to_rfc3339(),
            duration_seconds: 0.,
            audio_path: String::new(),
            transcript: None,
            status: "recording".into(),
        };
        let info = record.clone();
        let (stop, stop_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let (done_tx, done) = mpsc::sync_channel(1);
        thread::spawn(move || {
            let result = (|| {
                let capture =
                    ShortAudioCapture::start().map_err(|e| Failure::new("capture_failed", e))?;
                let _ = ready_tx.send(Ok(()));
                // Bound the original short-capture buffer and save on timeout/host EOF.
                let _ = stop_rx.recv_timeout(Duration::from_secs(300));
                let samples = capture
                    .finish()
                    .map_err(|e| Failure::new("capture_failed", e))?;
                store.save_audio(record, &samples)
            })();
            if let Err(error) = &result {
                let _ = ready_tx.send(Err(Failure::new(error.code, &error.message)));
            }
            let _ = done_tx.send(result);
        });
        ready_rx
            .recv_timeout(Duration::from_secs(10))
            .map_err(|e| Failure::new("capture_failed", e))??;
        Ok((
            Self {
                id: info.id.clone(),
                stop,
                done,
            },
            info,
        ))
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
