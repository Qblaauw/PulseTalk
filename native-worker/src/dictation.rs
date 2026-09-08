#[path = "../../frontend/src-tauri/src/dictation/cleanup.rs"]
mod cleanup;
#[path = "../../frontend/src-tauri/src/dictation/delivery.rs"]
mod delivery;
#[cfg(target_os = "windows")]
#[path = "../../frontend/src-tauri/src/dictation/windows_delivery.rs"]
mod windows_delivery;
use crate::{model::ParakeetModel, protocol::Failure, storage::Store};
use delivery::DeliveryError;
pub use delivery::{deliver_text, ClipboardPort, PastePort};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    fs,
    io::Write,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryRecord {
    pub id: String,
    pub created_at: String,
    pub text: String,
    pub delivered: bool,
    pub error: Option<String>,
}

fn history_path(store: &Store, id: &str) -> Result<PathBuf, Failure> {
    let parsed = uuid::Uuid::parse_str(id)
        .map_err(|_| Failure::new("invalid_args", "Invalid dictation ID"))?;
    if parsed.to_string() != id {
        return Err(Failure::new(
            "invalid_args",
            "Dictation ID must be canonical",
        ));
    }
    let root = store.root.join("dictation-history");
    if root.exists() && !root.canonicalize()?.starts_with(&store.root) {
        return Err(Failure::new(
            "invalid_path",
            "Dictation history escapes data directory",
        ));
    }
    let path = root.join(format!("{id}.json"));
    if path.exists() && !path.canonicalize()?.starts_with(&root) {
        return Err(Failure::new(
            "invalid_path",
            "Dictation file escapes history directory",
        ));
    }
    Ok(path)
}
fn save(store: &Store, record: &HistoryRecord) -> Result<(), Failure> {
    let path = history_path(store, &record.id)?;
    let root = path.parent().unwrap();
    fs::create_dir_all(root)?;
    let mut temp = tempfile::NamedTempFile::new_in(root)?;
    serde_json::to_writer_pretty(&mut temp, record)?;
    temp.write_all(b"\n")?;
    temp.as_file().sync_all()?;
    temp.persist(path)
        .map_err(|e| Failure::new("storage_error", e))?;
    Ok(())
}
pub fn get(store: &Store, id: &str) -> Result<HistoryRecord, Failure> {
    let path = history_path(store, id)?;
    let bytes = fs::read(path).map_err(|e| {
        Failure::new(
            if e.kind() == std::io::ErrorKind::NotFound {
                "not_found"
            } else {
                "storage_error"
            },
            e,
        )
    })?;
    let record: HistoryRecord = serde_json::from_slice(&bytes)?;
    if record.id != id {
        return Err(Failure::new(
            "invalid_data",
            "Dictation history ID mismatch",
        ));
    }
    Ok(record)
}
pub fn list(store: &Store) -> Result<Value, Failure> {
    let root = store.root.join("dictation-history");
    if !root.exists() {
        return Ok(json!({"history":[]}));
    }
    if !root.canonicalize()?.starts_with(&store.root) {
        return Err(Failure::new(
            "invalid_path",
            "Dictation history escapes data directory",
        ));
    }
    let mut records = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let filename = entry.file_name().to_string_lossy().into_owned();
        let Some(id) = filename.strip_suffix(".json") else {
            continue;
        };
        if uuid::Uuid::parse_str(id).is_err() {
            continue;
        }
        let mut record = get(store, id)?;
        let truncated = record.text.chars().count() > 240;
        record.text = record.text.chars().take(240).collect();
        let mut value = json!(record);
        value["textTruncated"] = json!(truncated);
        records.push(value);
    }
    records.sort_by(|a, b| b["createdAt"].as_str().cmp(&a["createdAt"].as_str()));
    records.truncate(100);
    Ok(json!({"history":records}))
}

/// Persist recognized text before invoking a clipboard/paste implementation.
fn save_and_deliver(
    store: &Store,
    text: String,
    deliver: impl FnOnce(&str) -> Result<delivery::DeliveryReceipt, DeliveryError>,
) -> Result<HistoryRecord, Failure> {
    let mut record = HistoryRecord {
        id: uuid::Uuid::new_v4().to_string(),
        created_at: chrono::Utc::now().to_rfc3339(),
        text,
        delivered: false,
        error: Some("Delivery outcome not yet recorded".into()),
    };
    save(store, &record)?;
    match deliver(&record.text) {
        Ok(receipt) => {
            record.delivered = receipt.pasted;
            record.error =
                (!receipt.clipboard_restored).then(|| "Clipboard was not restored".into());
        }
        Err(error) => {
            record.delivered = matches!(error, DeliveryError::Restore(_));
            record.error = Some(error.to_string());
        }
    }
    // If this second write fails, the initial durable record remains. Return the delivery
    // outcome plus persistence error so the host must not retry a possibly successful paste.
    if let Err(error) = save(store, &record) {
        record.error = Some(format!(
            "{}; could not persist final delivery status: {}",
            record.error.as_deref().unwrap_or("Text delivery completed"),
            error.message
        ));
    }
    Ok(record)
}

#[derive(Default)]
pub struct Control {
    pub cancel: Arc<AtomicBool>,
    pub active: AtomicBool,
    phase: Mutex<&'static str>,
}
impl Control {
    pub fn begin(&self) {
        self.cancel.store(false, Ordering::SeqCst);
        self.active.store(true, Ordering::SeqCst);
        self.set_phase("listening");
    }
    pub fn end(&self) {
        self.active.store(false, Ordering::SeqCst);
        self.set_phase("idle");
    }
    fn set_phase(&self, phase: &'static str) {
        if let Ok(mut value) = self.phase.lock() {
            *value = phase;
        }
    }
    pub fn phase(&self) -> &'static str {
        self.phase
            .lock()
            .map(|p| if p.is_empty() { "idle" } else { *p })
            .unwrap_or("idle")
    }
}

#[derive(Debug, PartialEq, Eq)]
enum HoldDecision {
    Continue,
    Stop,
    Cancel,
}
fn hold_decision(chord: [bool; 3], escape: bool, cancel: bool, elapsed: Duration) -> HoldDecision {
    if escape || cancel || elapsed >= Duration::from_secs(120) {
        HoldDecision::Cancel
    } else if chord.iter().all(|key| *key) {
        HoldDecision::Continue
    } else {
        HoldDecision::Stop
    }
}

#[cfg(target_os = "windows")]
fn key_down(key: u16) -> bool {
    unsafe {
        windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(key as i32) as u16
            & 0x8000
            != 0
    }
}

#[cfg(target_os = "windows")]
struct EscapeWatch {
    stop: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}
#[cfg(target_os = "windows")]
impl EscapeWatch {
    fn start(cancel: Arc<AtomicBool>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let join = std::thread::spawn(move || {
            while !worker_stop.load(Ordering::SeqCst) {
                if key_down(windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE) {
                    cancel.store(true, Ordering::SeqCst);
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        Self {
            stop,
            join: Some(join),
        }
    }
}
#[cfg(target_os = "windows")]
impl Drop for EscapeWatch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

#[cfg(target_os = "windows")]
pub fn hold(
    store: &Store,
    model: &Arc<Mutex<Option<ParakeetModel>>>,
    control: &Control,
) -> Result<Value, Failure> {
    use windows_delivery::{WindowsClipboard, WindowsPaste, WindowsTarget};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        VK_CONTROL, VK_ESCAPE, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT, VK_SPACE,
    };
    let chord = || [key_down(VK_CONTROL), key_down(VK_SHIFT), key_down(VK_SPACE)];
    if hold_decision(
        chord(),
        key_down(VK_ESCAPE),
        control.cancel.load(Ordering::SeqCst),
        Duration::ZERO,
    ) != HoldDecision::Continue
    {
        return Ok(json!({"cancelled":true}));
    }
    // Capture before audio or host overlay work can move the target. Never force focus later.
    let target = WindowsTarget::capture().map_err(|e| Failure::new("target_unavailable", e))?;
    let capture = crate::short_audio::ShortAudioCapture::start()
        .map_err(|e| Failure::new("capture_failed", e))?;
    let started = Instant::now();
    loop {
        match hold_decision(
            chord(),
            key_down(VK_ESCAPE),
            control.cancel.load(Ordering::SeqCst),
            started.elapsed(),
        ) {
            HoldDecision::Cancel => {
                drop(capture);
                return Ok(json!({"cancelled":true}));
            }
            HoldDecision::Stop => break,
            HoldDecision::Continue => std::thread::sleep(Duration::from_millis(10)),
        }
    }
    let samples = capture
        .finish()
        .map_err(|e| Failure::new("capture_failed", e))?;
    // Model inference is blocking; remember even a brief Escape press during that interval.
    let _escape_watch = EscapeWatch::start(control.cancel.clone());
    if control.cancel.load(Ordering::SeqCst) {
        return Ok(json!({"cancelled":true}));
    }
    control.set_phase("transcribing");
    let transcript = model
        .lock()
        .map_err(|_| Failure::new("internal", "Model lock unavailable"))?
        .as_mut()
        .ok_or_else(|| Failure::new("model_not_loaded", "Load a model before dictation"))?
        .transcribe_samples(samples)
        .map_err(|e| Failure::new("transcription_failed", e))?
        .text;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .map_err(|e| Failure::new("internal", e))?;
    let cleaned = runtime
        .block_on(cleanup::cleanup_transcript(transcript, None))
        .text;
    if cleaned.trim().is_empty() {
        return Err(Failure::new("no_speech", "No speech was recognized"));
    }
    control.set_phase("delivering");
    let result = save_and_deliver(store, cleaned, |text| {
        if control.cancel.load(Ordering::SeqCst) || key_down(VK_ESCAPE) {
            return Err(DeliveryError::Paste(
                "Dictation cancelled before delivery".into(),
            ));
        }
        // Any chord release stops recording. Wait for the remaining modifiers before Ctrl+V,
        // otherwise a still-held Shift/Alt/Windows key could change the paste gesture.
        let release_started = Instant::now();
        while [VK_CONTROL, VK_SHIFT, VK_MENU, VK_LWIN, VK_RWIN]
            .iter()
            .any(|key| key_down(*key))
        {
            if control.cancel.load(Ordering::SeqCst)
                || key_down(VK_ESCAPE)
                || release_started.elapsed() > Duration::from_secs(2)
            {
                return Err(DeliveryError::Paste(
                    "Release modifier keys before pasting; text is saved in dictation history"
                        .into(),
                ));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        deliver_text(
            &mut WindowsClipboard,
            &mut WindowsPaste::for_target(target),
            text,
        )
    })?;
    Ok(json!(result))
}

#[cfg(not(target_os = "windows"))]
pub fn hold(
    _store: &Store,
    _model: &Arc<Mutex<Option<ParakeetModel>>>,
    _control: &Control,
) -> Result<Value, Failure> {
    Err(Failure::new(
        "unsupported",
        "Native dictation delivery is available on Windows only",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn release_any_key_stops_and_escape_timeout_cancel() {
        assert_eq!(
            hold_decision([true; 3], false, false, Duration::from_secs(1)),
            HoldDecision::Continue
        );
        for index in 0..3 {
            let mut chord = [true; 3];
            chord[index] = false;
            assert_eq!(
                hold_decision(chord, false, false, Duration::ZERO),
                HoldDecision::Stop
            );
        }
        assert_eq!(
            hold_decision([true; 3], true, false, Duration::ZERO),
            HoldDecision::Cancel
        );
        assert_eq!(
            hold_decision([true; 3], false, true, Duration::ZERO),
            HoldDecision::Cancel
        );
        assert_eq!(
            hold_decision([true; 3], false, false, Duration::from_secs(120)),
            HoldDecision::Cancel
        );
    }
    #[test]
    fn durable_text_precedes_delivery_and_restore_failure_stays_delivered() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path().to_path_buf()).unwrap();
        let record = save_and_deliver(&store, "Recognized words".into(), |_| {
            let history = list(&store).unwrap();
            assert_eq!(history["history"][0]["text"], "Recognized words");
            assert_eq!(history["history"][0]["delivered"], false);
            Err(DeliveryError::Restore("synthetic clipboard busy".into()))
        })
        .unwrap();
        assert!(record.delivered);
        assert!(record.error.as_ref().unwrap().contains("clipboard busy"));
        let persisted = get(&store, &record.id).unwrap();
        assert!(persisted.delivered);
        assert_eq!(persisted.error, record.error);
        assert!(get(&store, "../outside").is_err());
    }
    #[test]
    fn changed_target_error_preserves_text_and_lists_only_previews() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path().to_path_buf()).unwrap();
        let text = "word ".repeat(100);
        let record = save_and_deliver(&store, text.clone(), |_| {
            Err(DeliveryError::Paste("ForegroundTargetChanged".into()))
        })
        .unwrap();
        assert!(!record.delivered);
        assert_eq!(get(&store, &record.id).unwrap().text, text);
        let listed = list(&store).unwrap();
        assert_eq!(listed["history"][0]["textTruncated"], true);
        assert_eq!(
            listed["history"][0]["text"]
                .as_str()
                .unwrap()
                .chars()
                .count(),
            240
        );
    }
}
