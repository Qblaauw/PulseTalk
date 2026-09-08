# Pulse Talk native worker

This headless Rust executable records the default microphone and saves mono 16 kHz float WAV plus JSON metadata under an explicit data directory. It can load an existing Parakeet model and transcribe a saved recording on request. It has no Tauri window, updater, tray, HTTP server, or automatic model download.

This first slice does **not** capture system audio, supply Windows dictation paste/hotkeys, or migrate the old Talk database. Recording history is durable JSON in the worker's isolated data directory. Recordings stop automatically after five minutes and save; status reports the completed recording on its next request. Normal stop, shutdown and stdin EOF also stop and save. Forced process termination can lose the in-memory active recording; completed files are written through temporary files and persisted before success is returned.

## Build and run

Use the Windows MSVC Rust toolchain and Visual Studio C++ Build Tools:

```powershell
cargo test --manifest-path native-worker/Cargo.toml --locked
cargo build --release --manifest-path native-worker/Cargo.toml --locked
./native-worker/package.ps1 -SkipBuild
native-worker/target/release/pulse-talk-worker.exe --data-dir C:/Users/you/AppData/Local/Pulse/talk
```

`ort` and `ort-sys` are pinned to 2.0.0-rc.10, CPAL to 0.15.3, ndarray to 0.16.1, and rubato to 0.15.0, matching the source application lockfile. The worker has an independent lockfile/workspace and does not run the application's FFmpeg/Tauri build scripts. The ort build may obtain its native ONNX Runtime binary; this is a build dependency, not a speech model. `package.ps1` copies the executable and generated DLL bytes (dereferencing Cargo cache links) into `dist/windows-x64`, with a SHA256 manifest. This Windows build statically links ONNX Runtime and generates a companion `DirectML.dll`; package that DLL even though the model selects CPU inference. No Python, FFmpeg or Whisper runtime is needed for this WAV/Parakeet slice. Final installer redistribution must include applicable third-party license notices as well as the source MIT notice copied here.

## Protocol v1

One JSON request per stdin line, at most 64 KiB including newline:

```json
{"v":1,"id":"request-1","op":"hello","args":{}}
```

Responses have either `{ "v":1, "id":"request-1", "ok":true, "result":{} }` or `{ "v":1, "id":"request-1", "ok":false, "error":{"code":"invalid_args","message":"..."} }`. Malformed frames use `id:null`. All stdout is protocol output. Diagnostics/panics go to stderr. Inference responds asynchronously; correlate by ID rather than response order. Only one model load/transcription operation runs at a time. Status remains responsive during inference. Shutdown waits for outstanding inference and active recording finalization before replying.

| Operation | Arguments | Result |
|---|---|---|
| `hello`, `status` | `{}` | name/version/protocolVersion, capability booleans, recording, modelLoaded, inferenceBusy, dataDir, maxRecordingSeconds, lastCaptureError, lastRecording |
| `recordings.start` | `{ "title":"Meeting" }` | Recording metadata with status `recording`; microphone opens only here |
| `recordings.stop` | `{}` | Completed Recording; idempotently returns most recent completed recording if already stopped |
| `recordings.list` | `{}` | `{ "recordings": [...] }`, newest first |
| `recordings.get` | `{ "id":"UUID" }` | Recording |
| `recordings.open` | `{ "id":"UUID" }` | `{ "path":"absolute audio.wav" }`; Electron opens the validated path |
| `recordings.delete` | `{ "id":"UUID" }` | `{ "deleted":true }`; rejected for active recording or while inference runs |
| `model.load` | `{ "path":"absolute existing directory", "quantized":true }` | `{ "loaded":true, "path":"..." }` |
| `recordings.transcribe` | `{ "id":"UUID" }` | Recording with transcript persisted and status `transcribed` |
| `shutdown` | `{}` | `{ "shutdown":true }`, then process exits |

Recording fields are `id`, `title`, `startedAt` (RFC3339), `durationSeconds`, `audioPath`, `transcript` (nullable), and `status`. Unknown operations and systemAudio:true recording requests fail explicitly. The host should render system audio and dictation delivery unavailable for this worker version.

Parakeet requires `encoder-model.onnx`, `decoder_joint-model.onnx`, `nemo128.onnx`, and `vocab.txt`. With `quantized:true`, encoder and decoder `.int8.onnx` are preferred when present. CPU inference uses the existing Talk implementation. Hello/status never opens microphone, initializes a model, or downloads anything.

## Source reuse and verification

The worker includes `../frontend/src-tauri/src/parakeet_engine/model.rs` and `../frontend/src-tauri/src/dictation/short_audio.rs` directly. `src/audio_processing.rs` extracts the existing mono/resampling functions from source commit `3fe2d48a29ab3f68ae3e5704b23a3b531a5c966e`; the parent repository's MIT license applies. Its one adaptation returns an empty result on resampling failure, causing capture to fail instead of labeling original-rate audio as 16 kHz. No `audio_v2` placeholder is used, and no existing app source file is edited.

Tests exercise the actual process with malformed/oversized requests, hello/status, empty durable history, missing model, traversal rejection, shutdown and EOF. Storage tests write synthetic PCM, reopen it through a fresh Store and delete only the selected recording. Included upstream short-audio tests validate sample preparation without recording. These tests do not capture audio or download/load speech models. Hardware capture and model transcription acceptance remain separate explicit checks; a successful build alone is not evidence those have run.
