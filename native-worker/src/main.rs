pub mod audio_processing;
mod capture;
mod dictation;
mod journal;
#[path = "../../frontend/src-tauri/src/parakeet_engine/model.rs"]
mod model;
mod protocol;
#[path = "../../frontend/src-tauri/src/dictation/short_audio.rs"]
#[allow(dead_code)] // Shared dictation implementation; meeting capture now streams to disk.
mod short_audio;
mod storage;
mod streaming;
// Preserve the original ShortAudioCapture import without pulling the Tauri audio tree.
pub mod audio {
    pub use crate::audio_processing;
}

use protocol::{Failure, Output, Request};
use serde_json::{json, Value};
use std::{
    io,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};
use storage::Store;

struct State {
    store: Store,
    active: Option<capture::Capture>,
    last_capture_error: Option<String>,
    last_recording: Option<Value>,
    model: Arc<Mutex<Option<model::ParakeetModel>>>,
    loaded: Arc<AtomicBool>,
    busy: Arc<AtomicBool>,
    jobs: Vec<std::thread::JoinHandle<()>>,
    recovered_recordings: usize,
    dictation: Arc<dictation::Control>,
}
impl State {
    fn refresh(&mut self) {
        if let Some(result) = self.active.as_ref().and_then(|a| a.poll()) {
            self.active = None;
            match result {
                Ok(record) => {
                    self.last_capture_error = record.error.as_ref().map(|e| e.message.clone());
                    self.last_recording = Some(summary(json!(record)));
                }
                Err(error) => self.last_capture_error = Some(error.message),
            }
        }
    }
    fn status(&self) -> Value {
        json!({"name":"pulse-talk-worker","version":env!("CARGO_PKG_VERSION"),"protocolVersion":1,
            "capabilities":{"microphone":true,"systemAudio":cfg!(target_os="windows"),"dictationDelivery":cfg!(target_os="windows"),"parakeet":true},
            "recording":self.active.is_some(),"activeRecordingId":self.active.as_ref().map(|a|&a.id),
            "modelLoaded":self.loaded.load(Ordering::SeqCst),"inferenceBusy":self.busy.load(Ordering::SeqCst),
            "dataDir":self.store.root,"maxRecordingSeconds":null,"lastCaptureError":self.last_capture_error,
            "activeCapture":self.active.as_ref().map(|a|a.status()),"recoveredRecordings":self.recovered_recordings,
            "lastRecording":self.last_recording,"dictationActive":self.dictation.active.load(Ordering::SeqCst),"dictationPhase":self.dictation.phase()})
    }
    fn dispatch(&mut self, req: &Request) -> Result<Value, Failure> {
        self.refresh();
        match req.op.as_str() {
            "hello" | "status" => Ok(self.status()),
            "dictation.history.list" => dictation::list(&self.store),
            "dictation.history.get" => Ok(json!(dictation::get(
                &self.store,
                protocol::text(&req.args, "id")?
            )?)),
            "dictation.cancel" => {
                self.dictation.cancel.store(true, Ordering::SeqCst);
                Ok(json!({"cancelled":true}))
            }
            "recordings.list" => {
                let recordings = self
                    .store
                    .list()?
                    .into_iter()
                    .take(100)
                    .map(|r| summary(json!(r)))
                    .collect::<Vec<_>>();
                Ok(json!({"recordings":recordings}))
            }
            "recordings.get" => Ok(json!(self.store.get(protocol::text(&req.args, "id")?)?)),
            "recordings.open" => {
                let record = self.store.get(protocol::text(&req.args, "id")?)?;
                let path = self
                    .store
                    .folder(&record.id)?
                    .join("audio.wav")
                    .canonicalize()?;
                if !path.starts_with(&self.store.root) {
                    return Err(Failure::new(
                        "invalid_path",
                        "Audio path escapes data directory",
                    ));
                }
                Ok(json!({"path":path}))
            }
            "recordings.start" => {
                if self.dictation.active.load(Ordering::SeqCst) {
                    return Err(Failure::new(
                        "busy",
                        "Finish dictation before starting a recording",
                    ));
                }
                if self.active.is_some() {
                    return Err(Failure::new(
                        "already_recording",
                        "A recording is already active",
                    ));
                }
                let title = req
                    .args
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("Recording")
                    .trim();
                if title.is_empty() || title.len() > 200 {
                    return Err(Failure::new(
                        "invalid_args",
                        "Title must contain 1–200 bytes",
                    ));
                }
                let option = |key: &str, default: bool| -> Result<bool, Failure> {
                    match req.args.get(key) {
                        None => Ok(default),
                        Some(Value::Bool(value)) => Ok(*value),
                        _ => Err(Failure::new(
                            "invalid_args",
                            format!("{key} must be boolean"),
                        )),
                    }
                };
                let sources = storage::Sources {
                    microphone: option("microphone", true)?,
                    system_audio: option("systemAudio", false)?,
                };
                let (capture, record) =
                    match capture::Capture::start(self.store.clone(), title.to_owned(), sources) {
                        Ok(result) => result,
                        Err(error) => {
                            self.last_capture_error = Some(error.message.clone());
                            return Err(error);
                        }
                    };
                self.active = Some(capture);
                self.last_capture_error = None;
                self.last_recording = None;
                Ok(json!(record))
            }
            "recordings.stop" => {
                if let Some(active) = self.active.take() {
                    let record = active.stop()?;
                    self.last_capture_error = record.error.as_ref().map(|e| e.message.clone());
                    self.last_recording = Some(summary(json!(record)));
                    Ok(json!(record))
                } else if let Some(record) = &self.last_recording {
                    Ok(record.clone())
                } else {
                    Err(Failure::new("not_recording", "No active recording"))
                }
            }
            "recordings.delete" => {
                let id = protocol::text(&req.args, "id")?;
                if self.busy.load(Ordering::SeqCst)
                    || self.active.as_ref().is_some_and(|a| a.id == id)
                {
                    return Err(Failure::new("busy", "Recording or inference is active"));
                }
                self.store.delete(id)?;
                if self
                    .last_recording
                    .as_ref()
                    .and_then(|r| r.get("id"))
                    .and_then(Value::as_str)
                    == Some(id)
                {
                    self.last_recording = None;
                }
                Ok(json!({"deleted":true}))
            }
            "shutdown" => {
                self.dictation.cancel.store(true, Ordering::SeqCst);
                if let Some(active) = self.active.take() {
                    let record = active.stop()?;
                    self.last_capture_error = record.error.as_ref().map(|e| e.message.clone());
                    self.last_recording = Some(summary(json!(record)));
                }
                for job in self.jobs.drain(..) {
                    let _ = job.join();
                }
                Ok(json!({"shutdown":true}))
            }
            _ => Err(Failure::new(
                "unknown_operation",
                format!("Unsupported operation: {}", req.op),
            )),
        }
    }
    fn inference(&mut self, req: Request, output: Output) {
        if self.busy.swap(true, Ordering::SeqCst) {
            protocol::respond(
                &output,
                json!(req.id),
                Err(Failure::new("busy", "Inference operation already active")),
            );
            return;
        }
        let model = self.model.clone();
        let loaded = self.loaded.clone();
        let busy = self.busy.clone();
        let store = self.store.clone();
        self.jobs.retain(|job| !job.is_finished());
        self.jobs.push(std::thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                || -> Result<Value, Failure> {
                    if req.op == "model.load" {
                        let path = PathBuf::from(protocol::text(&req.args, "path")?);
                        if !path.is_absolute() || !path.is_dir() {
                            return Err(Failure::new(
                                "model_not_found",
                                "Model path must be an existing absolute directory",
                            ));
                        }
                        let new_model = model::ParakeetModel::new(
                            &path,
                            req.args
                                .get("quantized")
                                .and_then(Value::as_bool)
                                .unwrap_or(true),
                        )
                        .map_err(|e| Failure::new("model_load_failed", e))?;
                        *model
                            .lock()
                            .map_err(|_| Failure::new("internal", "Model lock unavailable"))? =
                            Some(new_model);
                        loaded.store(true, Ordering::SeqCst);
                        Ok(json!({"loaded":true,"path":path}))
                    } else {
                        if !loaded.load(Ordering::SeqCst) {
                            return Err(Failure::new(
                                "model_not_loaded",
                                "Load an existing Parakeet model first",
                            ));
                        }
                        let id = protocol::text(&req.args, "id")?;
                        let mut record = store.get(id)?;
                        if record.status == "recording" {
                            return Err(Failure::new(
                                "busy",
                                "Stop the recording before transcription",
                            ));
                        }
                        let mut model_guard = model
                            .lock()
                            .map_err(|_| Failure::new("internal", "Model lock unavailable"))?;
                        let engine = model_guard
                            .as_mut()
                            .ok_or_else(|| Failure::new("model_not_loaded", "No model loaded"))?;
                        let text = store.transcribe_chunks(id, |samples| {
                            engine
                                .transcribe_samples(samples)
                                .map(|r| r.text)
                                .map_err(|e| Failure::new("transcription_failed", e))
                        })?;
                        record.transcript = Some(text);
                        record.status = "transcribed".into();
                        store.save_metadata(&record)?;
                        Ok(json!(record))
                    }
                },
            ))
            .unwrap_or_else(|_| {
                Err(Failure::new(
                    "inference_failed",
                    "Native inference panicked",
                ))
            });
            busy.store(false, Ordering::SeqCst);
            protocol::respond(&output, json!(req.id), result);
        }));
    }
    fn start_dictation(&mut self, req: Request, output: Output) {
        self.refresh();
        let error = if self.active.is_some() {
            Some(Failure::new(
                "busy",
                "Stop the meeting recording before dictation",
            ))
        } else if !cfg!(target_os = "windows") {
            Some(Failure::new(
                "unsupported",
                "Native dictation is available on Windows only",
            ))
        } else if !self.loaded.load(Ordering::SeqCst) {
            Some(Failure::new(
                "model_not_loaded",
                "Load an existing Parakeet model before dictation",
            ))
        } else {
            None
        };
        if let Some(error) = error {
            protocol::respond(&output, json!(req.id), Err(error));
            return;
        }
        if self.busy.swap(true, Ordering::SeqCst) {
            protocol::respond(
                &output,
                json!(req.id),
                Err(Failure::new(
                    "busy",
                    "Inference or dictation is already active",
                )),
            );
            return;
        }
        self.dictation.begin();
        let control = self.dictation.clone();
        let model = self.model.clone();
        let store = self.store.clone();
        let busy = self.busy.clone();
        self.jobs.retain(|job| !job.is_finished());
        self.jobs.push(std::thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                dictation::hold(&store, &model, &control)
            }))
            .unwrap_or_else(|_| {
                Err(Failure::new(
                    "dictation_failed",
                    "Native dictation panicked; any recognized text remains in history",
                ))
            });
            control.end();
            busy.store(false, Ordering::SeqCst);
            protocol::respond(&output, json!(req.id), result);
        }));
    }
}

fn run() -> Result<(), Failure> {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() != Some("--data-dir") {
        return Err(Failure::new(
            "invalid_args",
            "Usage: pulse-talk-worker --data-dir ABSOLUTE_PATH",
        ));
    }
    let root = args
        .next()
        .ok_or_else(|| Failure::new("invalid_args", "--data-dir requires a path"))?;
    if args.next().is_some() {
        return Err(Failure::new("invalid_args", "Unexpected arguments"));
    }
    let store = Store::new(root.into())?;
    // Recovery must not rewrite another live worker's recording. Hold this OS lock until exit.
    let worker_lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(store.root.join("worker.lock"))?;
    worker_lock
        .try_lock()
        .map_err(|e| Failure::new("already_running", e))?;
    let recovered_recordings = journal::recover_interrupted(&store)?;
    let mut state = State {
        store,
        active: None,
        last_capture_error: None,
        last_recording: None,
        model: Arc::new(Mutex::new(None)),
        loaded: Arc::new(AtomicBool::new(false)),
        busy: Arc::new(AtomicBool::new(false)),
        jobs: Vec::new(),
        recovered_recordings,
        dictation: Arc::new(dictation::Control::default()),
    };
    let output = Arc::new(Mutex::new(io::stdout()));
    let stdin = io::stdin();
    let mut input = stdin.lock();
    while let Some(frame) = protocol::read_frame(&mut input)? {
        let req = match frame.and_then(|line| {
            // Windows .NET redirected stdin can prepend a UTF-8 BOM.
            let line = line.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&line);
            serde_json::from_slice::<Request>(line).map_err(|e| Failure::new("invalid_request", e))
        }) {
            Ok(req) => req,
            Err(error) => {
                protocol::respond(&output, Value::Null, Err(error));
                continue;
            }
        };
        if req.v != 1
            || req.id.is_empty()
            || req.id.len() > 128
            || !matches!(req.args, Value::Object(_) | Value::Null)
        {
            protocol::respond(
                &output,
                json!(req.id),
                Err(Failure::new(
                    "invalid_request",
                    "Expected v=1, a 1–128 byte id, and object args",
                )),
            );
            continue;
        }
        if matches!(req.op.as_str(), "model.load" | "recordings.transcribe") {
            state.inference(req, output.clone());
            continue;
        }
        if req.op == "dictation.hold" {
            state.start_dictation(req, output.clone());
            continue;
        }
        let shutdown = req.op == "shutdown";
        let result = state.dispatch(&req);
        let succeeded = result.is_ok();
        protocol::respond(&output, json!(req.id), result);
        if shutdown && succeeded {
            return Ok(());
        }
    }
    state.dictation.cancel.store(true, Ordering::SeqCst);
    if let Some(active) = state.active.take() {
        if let Err(error) = active.stop() {
            eprintln!("{}: {}", error.code, error.message);
        }
    }
    for job in state.jobs {
        let _ = job.join();
    }
    Ok(())
}
fn main() {
    if let Err(error) = run() {
        eprintln!("{}: {}", error.code, error.message);
        std::process::exit(2);
    }
}

fn summary(mut value: Value) -> Value {
    if let Some(object) = value.as_object_mut() {
        object.insert("transcript".into(), Value::Null);
    }
    value
}
