use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Write},
    process::{Command, Stdio},
};

#[test]
fn actual_worker_protocol_without_capture_or_model_download() {
    let root = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_pulse-talk-worker"))
        .arg("--data-dir")
        .arg(root.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    fn response(output: &mut impl BufRead) -> Value {
        let mut line = String::new();
        assert!(output.read_line(&mut line).unwrap() > 0);
        serde_json::from_str(&line).unwrap()
    }
    input
        .write_all(b"\xef\xbb\xbf{\"v\":1,\"id\":\"bom\",\"op\":\"hello\",\"args\":{}}\n")
        .unwrap();
    assert_eq!(response(&mut output)["id"], "bom");
    writeln!(input, "not json").unwrap();
    assert_eq!(response(&mut output)["error"]["code"], "invalid_request");
    input.write_all(&vec![b'x'; 70_000]).unwrap();
    input.write_all(b"\n").unwrap();
    assert_eq!(response(&mut output)["error"]["code"], "frame_too_large");
    writeln!(input,"{}",json!({"v":1,"id":"disabled","op":"recordings.start","args":{"microphone":false,"systemAudio":false}})).unwrap();
    assert_eq!(response(&mut output)["error"]["code"], "invalid_args");
    writeln!(
        input,
        "{}",
        json!({"v":1,"id":"dictation-list","op":"dictation.history.list","args":{}})
    )
    .unwrap();
    assert_eq!(response(&mut output)["result"]["history"], json!([]));
    writeln!(
        input,
        "{}",
        json!({"v":1,"id":"dictation-hold","op":"dictation.hold","args":{}})
    )
    .unwrap();
    assert_eq!(
        response(&mut output)["error"]["code"],
        if cfg!(target_os = "windows") {
            "model_not_loaded"
        } else {
            "unsupported"
        }
    );
    writeln!(
        input,
        "{}",
        json!({"v":1,"id":"dictation-cancel","op":"dictation.cancel","args":{}})
    )
    .unwrap();
    assert_eq!(response(&mut output)["result"]["cancelled"], true);
    for (id, op, args) in [
        ("a", "hello", json!({})),
        ("b", "recordings.list", json!({})),
        (
            "c",
            "model.load",
            json!({"path":root.path().join("missing-model")}),
        ),
        ("d", "recordings.delete", json!({"id":"../outside"})),
        ("e", "unknown", json!({})),
        ("f", "status", json!({})),
        ("g", "shutdown", json!({})),
    ] {
        writeln!(input, "{}", json!({"v":1,"id":id,"op":op,"args":args})).unwrap();
        let result = response(&mut output);
        assert_eq!(result["id"], id);
        match id {
            "a" | "f" => {
                assert_eq!(result["result"]["recording"], false);
                assert_eq!(result["result"]["modelLoaded"], false);
                assert_eq!(
                    result["result"]["capabilities"]["systemAudio"],
                    cfg!(target_os = "windows")
                );
            }
            "b" => assert_eq!(result["result"]["recordings"], json!([])),
            "c" => assert_eq!(result["error"]["code"], "model_not_found"),
            "d" => assert_eq!(result["error"]["code"], "invalid_args"),
            "e" => assert_eq!(result["error"]["code"], "unknown_operation"),
            "g" => assert_eq!(result["result"]["shutdown"], true),
            _ => unreachable!(),
        }
    }
    assert!(child.wait().unwrap().success());
    assert!(root
        .path()
        .join("recordings")
        .read_dir()
        .unwrap()
        .next()
        .is_none());
}

#[test]
fn requires_explicit_data_root_and_exits_on_eof() {
    let status = Command::new(env!("CARGO_BIN_EXE_pulse-talk-worker"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(!status.success());
    let root = tempfile::tempdir().unwrap();
    let status = Command::new(env!("CARGO_BIN_EXE_pulse-talk-worker"))
        .arg("--data-dir")
        .arg(root.path())
        .stdin(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());
}
