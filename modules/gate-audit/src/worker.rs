use crate::{
    config::Config,
    queue::{Job, Worker},
};
use gate_ipc::{Buffer, Socket, matches_response};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    io,
    path::Path,
    sync::OnceLock,
    time::{Duration, Instant},
};

// The VLM client enforces the HTTP deadline. A separate watchdog bounds a
// stalled peer before HTTP starts, without charging encoding to that deadline.
const PREPARE_TIMEOUT: Duration = Duration::from_secs(10);
const IPC_GRACE: Duration = Duration::from_millis(500);
const SHUTDOWN_GRACE: Duration = Duration::from_millis(500);
const POLL: Duration = Duration::from_millis(30);
const STORE_ITEMS: usize = 8;
const STORE_BYTES: usize = 128 * 1024 * 1024;
const STORE_TIMEOUT: Duration = Duration::from_secs(30);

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
    fn submit(&mut self, path: &Path, query: Value, original: &Buffer) -> Result<(), &'static str> {
        let bytes = original.bytes().len();
        if self.0.len() >= STORE_ITEMS
            || self.0.iter().map(|s| s.bytes).sum::<usize>() + bytes > STORE_BYTES
        {
            return Err("store_queue_full");
        }
        // A fresh, nonblocking socket bounds handoff even if storage is stuck.
        let socket = Socket::connect(path).map_err(|_| "store_unavailable")?;
        socket
            .set_nonblocking(true)
            .and_then(|()| socket.send(&query, &[original]))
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
    m: &Value,
    image: &Buffer,
    prompt: &str,
    storage: &mut Storage,
    stop: &OnceLock<Instant>,
) -> Result<Verdict, &'static str> {
    let mut query = request(m, "infer", "inference");
    query["prompt"] = json!(prompt);
    query["timeout_seconds"] = json!(config.timeout.as_secs());
    query["notify_start"] = json!(true);
    let socket = Socket::connect(&config.routes.vlm_socket).map_err(|_| "infer_unavailable")?;
    socket
        .set_write_timeout(Some(POLL))
        .and_then(|()| socket.send(&query, &[image]))
        .map_err(|_| "infer_send_failed")?;
    let sent = Instant::now();
    let mut started = None;
    loop {
        if stop.get().is_some_and(|s| s.elapsed() >= SHUTDOWN_GRACE) {
            return Err("infer_cancelled");
        }
        storage.poll();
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
            .set_read_timeout(Some(remaining.min(POLL)))
            .map_err(|_| "infer_socket_failed")?;
        match socket.recv() {
            Ok(p) if p.msg["type"] == "infer_started" => {
                if p.msg["request_id"] == query["request_id"] && started.is_none() {
                    started = Some(Instant::now());
                }
            }
            Ok(p) if matches_response(&query, &p.msg) => {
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

pub fn run(config: &Config, jobs: Worker, stop: &OnceLock<Instant>) {
    let mut storage = Storage::default();
    'frames: while stop.get().is_none() {
        storage.poll();
        let Some(Job {
            mut msg,
            scripts,
            original,
            inference,
        }) = jobs.next(POLL)
        else {
            continue;
        };
        // FD identity is tied to the frame, role and layout. Reuse this one
        // immutable pair for all calls and let SCM_RIGHTS transfer each copy.
        let first_id = msg["request_id"].as_str().unwrap().to_owned();
        for (index, script) in scripts.iter().enumerate() {
            if stop.get().is_some() {
                break 'frames;
            }
            if index != 0 {
                msg["request_id"] = json!(format!("{first_id}-{}", index + 1));
            }
            let start = Instant::now();
            let answer = infer(config, &msg, &inference, &script.prompt, &mut storage, stop);
            eprintln!(
                "gate-audit source={} session={} frame={} request={} elapsed_ms={} {}",
                msg["source_id"],
                msg["session_id"],
                msg["frame_id"],
                msg["request_id"],
                start.elapsed().as_millis(),
                answer.as_ref().err().copied().unwrap_or("validated")
            );
            let Ok(answer) = answer else { continue };
            let mut query = request(&msg, "store", "original");
            query["audit_id"] = json!(script.id);
            query["revision"] = json!(script.revision);
            query["status"] = json!("ok");
            query["verdict"] = json!(answer.verdict);
            query["reason"] = json!(answer.reason);
            if let Err(reason) = storage.submit(&config.routes.storage_socket, query, &original) {
                eprintln!("gate-audit request={} {reason}", msg["request_id"]);
            }
        }
    }
    drop(jobs);
    while !storage.0.is_empty() && stop.get().is_some_and(|s| s.elapsed() < SHUTDOWN_GRACE) {
        storage.poll();
        if !storage.0.is_empty() {
            std::thread::sleep(POLL);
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
