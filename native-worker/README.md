# Pulse Talk native worker

This headless Rust executable records the default microphone and optional Windows system audio, streaming mono 16 kHz float WAV plus JSON metadata under an explicit data directory. It can load an existing Parakeet model and transcribe a saved recording on request. It has no Tauri window, updater, tray, HTTP server, or automatic model download.

Recordings have no timed stop and do not accumulate whole meetings in memory. WAV/header and metadata checkpoints sync once per second. Normal stop, shutdown and stdin EOF drain native callbacks, resampling tails and timestamp-aligned mixing before finalization. After forced termination, startup repairs the WAV header from complete frames actually on disk and marks the recording `interrupted`. A process lock prevents a second worker from recovering a live recording. Unsynced buffers can still be lost on process/power failure. The single WAV format has a 4 GiB limit (about 18.6 hours at this format); reaching it stops with an explicit error and retains prior audio. Disk exhaustion likewise remains an error, not successful completion.

Windows dictation paste/hotkeys and old Talk database migration are not supplied by this checkpoint. Device names and sample rates are recorded; changing Windows default devices does not silently switch an active stream. Device errors, queue overflow or audio later than the 500 ms mixing holdback stop with `failed` metadata and retained partial audio. System playback silence produces silence on the timeline, not a stalled-microphone error.

## Build and run

Use the Windows MSVC Rust toolchain and Visual Studio C++ Build Tools:

```powershell
cargo test --manifest-path native-worker/Cargo.toml --locked
cargo build --release --manifest-path native-worker/Cargo.toml --locked
./native-worker/package.ps1 -SkipBuild
native-worker/target/release/pulse-talk-worker.exe --data-dir C:/Users/you/AppData/Local/Pulse/talk
```

`ort` and `ort-sys` are pinned to 2.0.0-rc.10, CPAL to 0.15.3, ndarray to 0.16.1, and rubato to 0.15.0, matching the source application lockfile. The worker has an independent lockfile/workspace and does not run the application's FFmpeg/Tauri build scripts. The ort build may obtain its native ONNX Runtime binary; this is a build dependency, not a speech model. `package.ps1` copies the executable and generated DLL bytes (dereferencing Cargo cache links) into `dist/windows-x64`, with a SHA256 manifest. This Windows build statically links ONNX Runtime 1.22.0 and generates companion `DirectML.dll` 1.15.4; ship that DLL even though the model selects CPU inference. `LICENSE.md` and combined `THIRD_PARTY_NOTICES.txt` are manifest-listed artifacts. The latter combines official ONNX Runtime/DirectML terms and license texts for locked Rust dependencies. No Python, FFmpeg or Whisper runtime is needed.

## Protocol v1

One JSON request per stdin line, at most 64 KiB including newline:

```json
{"v":1,"id":"request-1","op":"hello","args":{}}
```

Responses have either `{ "v":1, "id":"request-1", "ok":true, "result":{} }` or `{ "v":1, "id":"request-1", "ok":false, "error":{"code":"invalid_args","message":"..."} }`. Malformed frames use `id:null`. All stdout is protocol output. Diagnostics/panics go to stderr. Inference responds asynchronously; correlate by ID rather than response order. Only one model load/transcription operation runs at a time. Status remains responsive during inference. Shutdown waits for outstanding inference and active recording finalization before replying.

| Operation | Arguments | Result |
|---|---|---|
| `hello`, `status` | `{}` | name/version/protocolVersion, capabilities, recording, modelLoaded, inferenceBusy, dataDir, maxRecordingSeconds:null, lastCaptureError, lastRecording summary, activeCapture metrics, recoveredRecordings count |
| `recordings.start` | `{ "title":"Meeting", "microphone":true, "systemAudio":false }` | Recording metadata with status `recording`; devices open only here; at least one source required |
| `recordings.stop` | `{}` | Completed Recording; idempotently returns most recent completed recording if already stopped |
| `recordings.list` | `{}` | `{ "recordings": [...] }`, at most 100 newest summaries with transcript:null |
| `recordings.get` | `{ "id":"UUID" }` | Recording |
| `recordings.open` | `{ "id":"UUID" }` | `{ "path":"absolute audio.wav" }`; Electron opens the validated path |
| `recordings.delete` | `{ "id":"UUID" }` | `{ "deleted":true }`; rejected for active recording or while inference runs |
| `model.load` | `{ "path":"absolute existing directory", "quantized":true }` | `{ "loaded":true, "path":"..." }` |
| `recordings.transcribe` | `{ "id":"UUID" }` | Recording with transcript persisted and status `transcribed` |
| `shutdown` | `{}` | `{ "shutdown":true }`, then process exits |

Recording fields are `id`, `title`, `startedAt` (RFC3339), `durationSeconds`, `audioPath`, `transcript` (nullable), `status`, `sources:{microphone,systemAudio}`, `devices:{microphone,systemAudio}` (nullable `{name,sampleRate,channels}`), `error` (nullable `{code,message}`), and `recovered`. Status can be `recording`, `recorded`, `transcribed`, `failed`, or `interrupted`. `activeCapture` reports `durationSeconds`, `queuedBlocks`, `droppedBlocks`, `lateSamples`, and `error`. Get a single recording for its full transcript; list/status omit transcript bodies. Responses are capped at 1 MiB with structured `response_too_large` errors. System loopback capability is true only on Windows. Dictation delivery remains false.

Parakeet requires `encoder-model.onnx`, `decoder_joint-model.onnx`, `nemo128.onnx`, and `vocab.txt`. With `quantized:true`, encoder and decoder `.int8.onnx` are preferred when present. CPU inference uses the existing Talk implementation. Long-file inference reads 30-second chunks instead of loading the entire WAV into memory; hard chunk boundaries can affect words crossing those boundaries. Hello/status never opens microphone, initializes a model, or downloads anything.

## Source reuse and verification

The worker includes `../frontend/src-tauri/src/parakeet_engine/model.rs` and retains `../frontend/src-tauri/src/dictation/short_audio.rs` for dictation reuse. `src/audio_processing.rs` extracts existing mono/resampling functions from source commit `3fe2d48a29ab3f68ae3e5704b23a3b531a5c966e`. The worker short-audio helper fails closed instead of returning wrong-rate samples when resampling fails. Meeting capture uses the existing Windows output-config/input-stream loopback semantics, original mono conversion and 50 ms RMS ducking policy (microphone speech ducks system gain to .60), with a new bounded timestamp mixer and stateful rubato resampler. Pinned CPAL 0.15.3 `host/wasapi/device.rs` enables `AUDCLNT_STREAMFLAGS_LOOPBACK` on output endpoints; `stream.rs` supplies common QPC capture timestamps for alignment. No `audio_v2` placeholder or existing app source edit is involved.

Tests exercise the actual process with malformed/oversized/BOM requests, hello/status, invalid sources, empty durable history, missing model, traversal rejection, shutdown and EOF. Synthetic tests cover two hours of bounded timestamp mixing, out-of-order sources, silence gaps, resampler tail drain, 305 seconds of streamed disk audio, device-error metadata, restart header repair and torn frames. Included upstream short-audio tests validate sample preparation. Tests do not capture audio or download/load speech models. Hardware loopback/microphone acceptance and model transcription remain separate explicit checks; a successful build does not establish hardware acceptance.
