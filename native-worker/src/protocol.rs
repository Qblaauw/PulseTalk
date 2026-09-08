use serde::Deserialize;
use serde_json::{json, Value};
use std::io::{self, BufRead, Write};
use std::sync::{Arc, Mutex};

pub const MAX_FRAME: usize = 64 * 1024;
const MAX_RESPONSE: usize = 1024 * 1024;
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub v: u32,
    pub id: String,
    pub op: String,
    #[serde(default)]
    pub args: Value,
}

pub type Output = Arc<Mutex<io::Stdout>>;
pub fn respond(output: &Output, id: Value, result: Result<Value, Failure>) {
    let value = match result {
        Ok(result) => json!({"v":1,"id":id,"ok":true,"result":result}),
        Err(error) => {
            json!({"v":1,"id":id,"ok":false,"error":{"code":error.code,"message":error.message}})
        }
    };
    let mut encoded = serde_json::to_vec(&value).expect("protocol value serializes");
    if encoded.len() + 1 > MAX_RESPONSE {
        encoded = serde_json::to_vec(&json!({"v":1,"id":value["id"],"ok":false,"error":{"code":"response_too_large","message":"Response exceeds 1 MiB; request a single recording"}})).expect("protocol error serializes");
    }
    if let Ok(mut out) = output.lock() {
        let _ = out.write_all(&encoded);
        let _ = out.write_all(b"\n");
        let _ = out.flush();
    }
}

#[derive(Debug)]
pub struct Failure {
    pub code: &'static str,
    pub message: String,
}
impl Failure {
    pub fn new(code: &'static str, message: impl ToString) -> Self {
        Self {
            code,
            message: message.to_string(),
        }
    }
}
impl From<std::io::Error> for Failure {
    fn from(e: std::io::Error) -> Self {
        Self::new("storage_error", e)
    }
}
impl From<serde_json::Error> for Failure {
    fn from(e: serde_json::Error) -> Self {
        Self::new("invalid_data", e)
    }
}

// A malicious or damaged frame cannot grow the buffer beyond MAX_FRAME.
// Drain an oversized line so the next valid request can still be handled.
pub fn read_frame(reader: &mut impl BufRead) -> io::Result<Option<Result<Vec<u8>, Failure>>> {
    let mut data = Vec::new();
    let mut oversized = false;
    loop {
        let buffer = reader.fill_buf()?;
        if buffer.is_empty() {
            return if data.is_empty() && !oversized {
                Ok(None)
            } else if oversized {
                Ok(Some(Err(Failure::new(
                    "frame_too_large",
                    "Frame exceeds 64 KiB",
                ))))
            } else {
                Ok(Some(Ok(data)))
            };
        }
        let end = buffer.iter().position(|c| *c == b'\n');
        let count = end.map_or(buffer.len(), |n| n + 1);
        if data.len() + count > MAX_FRAME {
            oversized = true;
        }
        if !oversized {
            data.extend_from_slice(&buffer[..count]);
        }
        reader.consume(count);
        if end.is_some() {
            return Ok(Some(if oversized {
                Err(Failure::new("frame_too_large", "Frame exceeds 64 KiB"))
            } else {
                Ok(data)
            }));
        }
    }
}

pub fn text<'a>(args: &'a Value, key: &str) -> Result<&'a str, Failure> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Failure::new("invalid_args", format!("{key} must be a nonempty string")))
}
