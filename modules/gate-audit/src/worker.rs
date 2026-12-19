use crate::{
    config::Config,
    queue::{Job, Worker},
};
use gate_ipc::{Buffer, MAX_RESULTS_BYTES, Role, Socket, matches_response};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    io,
    path::Path,
    sync::Mutex,
    time::{Duration, Instant},
};

// The VLM client enforces the HTTP deadline. A separate watchdog bounds a
// stalled peer before HTTP starts, without charging encoding to that deadline.
const PREPARE_TIMEOUT: Duration = Duration::from_secs(10);
const IPC_GRACE: Duration = Duration::from_millis(500);
const SHUTDOWN_GRACE: Duration = Duration::from_millis(500);
const CANCELLED: &str = "infer_cancelled";
const POLL: Duration = Duration::from_millis(30);
const STORE_ITEMS: usize = 8;
const STORE_BYTES: usize = 128 * 1024 * 1024;
const STORE_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Default)]
pub struct Shutdown {
    deadline: Mutex<Option<Instant>>,
}

impl Shutdown {
    pub fn begin(&self) {
        *self.deadline.lock().unwrap() = Some(Instant::now() + SHUTDOWN_GRACE);
    }

    fn remaining(&self) -> Option<Duration> {
        self.deadline
            .lock()
            .unwrap()
            .map(|at| at.saturating_duration_since(Instant::now()))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Verdict {
    verdict: String,
    reason: String,
}

fn parse_answer(text: &str) -> Result<Verdict, &'static str> {
    // Struct deserialization rejects duplicate fields. Require object syntax
    // as serde structs can also be deserialized from positional arrays.
    if !text.trim_start().starts_with('{') {
        return Err("invalid_answer");
    }
    let answer: Verdict = serde_json::from_str(text).map_err(|_| "invalid_answer")?;
    if !matches!(answer.verdict.as_str(), "pass" | "fail" | "unknown")
        || answer.reason.trim().is_empty()
    {
        return Err("invalid_answer");
    }
    Ok(answer)
}

fn request(m: &Value, kind: &str, image: &str) -> Value {
    let mut out = json!({"type":kind});
    for key in [
        "source_id",
        "session_id",
        "frame_id",
        "pts_ns",
        "request_id",
    ] {
        out[key] = m[key].clone();
    }
    for key in [
        "pixel_format",
        "width",
        "height",
        "stride_bytes",
        "size_bytes",
    ] {
        out[key] = m[image][key].clone();
    }
    out
}

struct Sending {
    query: Value,
    socket: Socket,
    start: Instant,
    bytes: usize,
}

#[derive(Default)]
struct Storage(Vec<Sending>);

impl Storage {
    fn submit(
        &mut self,
        path: &Path,
        frame: &Value,
        original: &Buffer,
        results: &[Value],
    ) -> Result<(), &'static str> {
        if self.0.len() >= STORE_ITEMS {
            return Err("store_queue_full");
        }
        let encoded = serde_json::to_vec(results).map_err(|_| "store_encode_failed")?;
        if encoded.len() > MAX_RESULTS_BYTES {
            return Err("store_results_too_large");
        }
        let bytes = original.bytes().len() + encoded.len();
        if self.0.iter().map(|s| s.bytes).sum::<usize>() + bytes > STORE_BYTES {
            return Err("store_queue_full");
        }
        let mut query = request(frame, "store", "original");
        query["received_at_unix_ms"] = frame["received_at_unix_ms"].clone();
        query["results_bytes"] = json!(encoded.len());
        let results =
            Buffer::new(&query, Role::Results, &encoded).map_err(|_| "store_buffer_failed")?;
        // A fresh, nonblocking socket bounds handoff even if storage is stuck.
        let socket = Socket::connect(path).map_err(|_| "store_unavailable")?;
        socket
            .set_nonblocking(true)
            .and_then(|()| socket.send(&query, &[original, &results]))
            .map_err(|_| "store_send_failed")?;
        self.0.push(Sending {
            query,
            socket,
            start: Instant::now(),
            bytes,
        });
        Ok(())
    }

    fn poll(&mut self) {
        self.0.retain(|s| {
            let result = if s.start.elapsed() >= STORE_TIMEOUT {
                "store_timeout"
            } else {
                match s.socket.recv() {
                    Ok(p) if matches_response(&s.query, &p.msg) => {
                        if p.msg["ok"] == true {
                            "stored"
                        } else {
                            "store_failed"
                        }
                    }
                    Ok(p) if p.msg["type"] == "store_result" => return true,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => return true,
                    _ => "store_disconnected",
                }
            };
            eprintln!("gate-audit request={} {result}", s.query["request_id"]);
            false
        });
    }
}

fn infer(
    config: &Config,
    query: &Value,
    image: &Buffer,
    storage: &mut Storage,
    stop: &Shutdown,
) -> Result<Verdict, &'static str> {
    // Serialize dispatch with shutdown, never the wait for the VLM response.
    let socket = {
        let deadline = stop.deadline.lock().unwrap();
        if deadline.is_some() {
            return Err(CANCELLED);
        }
        let socket = Socket::connect(&config.routes.vlm_socket).map_err(|_| "infer_unavailable")?;
        socket
            .set_write_timeout(Some(POLL))
            .and_then(|()| socket.send(query, &[image]))
            .map_err(|_| "infer_send_failed")?;
        socket
    };
    let sent = Instant::now();
    let mut started = None;
    loop {
        storage.poll();
        let wait = stop.remaining().unwrap_or(POLL).min(POLL);
        if wait.is_zero() {
            return Err(CANCELLED);
        }
        let (start, watchdog) = match started {
            Some(at) => (at, config.timeout + IPC_GRACE),
            None => (sent, PREPARE_TIMEOUT),
        };
        let remaining = watchdog.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return Err(if started.is_some() {
                "infer_timeout"
            } else {
                "infer_prepare_timeout"
            });
        }
        socket
            .set_read_timeout(Some(remaining.min(wait)))
            .map_err(|_| "infer_socket_failed")?;
        let packet = socket.recv();
        if stop.remaining() == Some(Duration::ZERO) {
            return Err(CANCELLED);
        }
        match packet {
            Ok(p) if p.msg["type"] == "infer_started" => {
                if p.msg["request_id"] == query["request_id"] && started.is_none() {
                    started = Some(Instant::now());
                }
            }
            Ok(p) if matches_response(query, &p.msg) => {
                if start.elapsed() >= watchdog {
                    return Err("infer_timeout");
                }
                if p.msg["ok"] != true {
                    return Err("infer_failed");
                }
                return parse_answer(p.msg["text"].as_str().unwrap());
            }
            Ok(p) if p.msg["type"] == "infer_result" => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
            _ => return Err("infer_disconnected"),
        }
    }
}

pub fn run(config: &Config, jobs: Worker, stop: &Shutdown) {
    let mut storage = Storage::default();
    'frames: while stop.remaining().is_none() {
        storage.poll();
        let Some(Job {
            msg,
            scripts,
            original,
            inference,
        }) = jobs.next(POLL)
        else {
            continue;
        };
        // Keep the registration ID for store, even if its first call fails.
        let first_id = msg["request_id"].as_str().unwrap();
        let mut query = request(&msg, "infer", "inference");
        query["timeout_seconds"] = json!(config.timeout.as_secs());
        query["notify_start"] = json!(true);
        let mut results = Vec::with_capacity(scripts.len());
        for (index, script) in scripts.iter().enumerate() {
            if index != 0 {
                query["request_id"] = json!(format!("{first_id}-{}", index + 1));
            }
            query["prompt"] = json!(script.prompt);
            let start = Instant::now();
            let answer = infer(config, &query, &inference, &mut storage, stop);
            eprintln!(
                "gate-audit source={} session={} frame={} request={} elapsed_ms={} {}",
                msg["source_id"],
                msg["session_id"],
                msg["frame_id"],
                query["request_id"],
                start.elapsed().as_millis(),
                answer.as_ref().err().copied().unwrap_or("validated")
            );
            let answer = match answer {
                Ok(answer) => answer,
                Err(CANCELLED) => break 'frames,
                Err(_) => continue,
            };
            results.push(json!({
                "request_id": query["request_id"],
                "audit_id": script.id,
                "revision": script.revision,
                "status": "ok",
                "verdict": answer.verdict,
                "reason": answer.reason,
            }));
        }
        // All calls finished, including errors. A shutdown during the last
        // call must not discard the frame's valid results.
        if !results.is_empty()
            && let Err(reason) =
                storage.submit(&config.routes.storage_socket, &msg, &original, &results)
        {
            eprintln!("gate-audit request={} {reason}", msg["request_id"]);
        }
    }
    drop(jobs);
    while !storage.0.is_empty()
        && let Some(remaining) = stop.remaining().filter(|d| !d.is_zero())
    {
        storage.poll();
        if !storage.0.is_empty() {
            std::thread::sleep(POLL.min(remaining));
        }
    }
    for pending in storage.0 {
        eprintln!(
            "gate-audit request={} store_cancelled",
            pending.query["request_id"]
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_queue_charges_both_buffers_until_disconnect() {
        let path = std::env::temp_dir().join(format!(
            "audit-store-{}-{}",
            std::process::id(),
            gate_ipc::monotonic_ns()
        ));
        let listener = gate_ipc::Listener::bind(&path).unwrap();
        let frame = json!({
            "type":"enqueue", "source_id":"front", "session_id":"7", "frame_id":1,
            "request_id":"req-1", "pts_ns":null, "received_at_unix_ms":1_797_605_999_999u64,
            "original":gate_ipc::image(1,1,3)
        });
        let original = Buffer::new(&frame, Role::Original, &[1, 2, 3]).unwrap();
        let rows = [json!({
            "request_id":"req-1", "audit_id":"A", "revision":1, "status":"ok",
            "verdict":"unknown", "reason":"가려짐"
        })];
        let mut storage = Storage::default();
        storage.submit(&path, &frame, &original, &rows).unwrap();
        let socket = listener.accept().unwrap();
        let packet = socket.recv().unwrap();
        let bytes = original.bytes().len() + packet.buffers[1].bytes().len();
        assert_eq!(storage.0[0].bytes, bytes);
        // Simulate a busy writer with room for the image but one byte too little for both FDs.
        storage.0[0].bytes = STORE_BYTES - bytes + 1;
        assert_eq!(
            storage.submit(&path, &frame, &original, &rows),
            Err("store_queue_full")
        );
        drop(socket);
        storage.poll();
        assert!(storage.0.is_empty());
    }

    #[test]
    fn accepts_only_a_single_two_field_json_object() {
        for invalid in [
            r#"["pass","closed"]"#,
            r#"{"reason":"x"}"#,
            r#"{"verdict":"pass","verdict":"fail","reason":"x"}"#,
            r#"{"verdict":"pass","reason":"x","reason":"y"}"#,
            r#"{"verdict":"unknown","reason":"  \n"}"#,
            r#"{"verdict":"fail","reason":42}"#,
            r#"{"verdict":"pass","reason":"x","request_id":"spoof"}"#,
            r#"{"verdict":"ok","reason":"x"}"#,
            r#"{"verdict":"pass","reason":"x"}{}"#,
            r#"text {"verdict":"pass","reason":"x"}"#,
        ] {
            assert!(parse_answer(invalid).is_err(), "{invalid}");
        }
        for verdict in ["pass", "fail", "unknown"] {
            let text = json!({"verdict":verdict,"reason":"door"}).to_string();
            assert_eq!(parse_answer(&text).unwrap().verdict, verdict);
        }
    }
}
