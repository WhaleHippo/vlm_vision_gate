mod scene;

use gate_ipc::{Listener, Packet, Socket, matches_response, response};
use scene::Scene;
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::VecDeque,
    io, thread,
    time::{Duration, Instant},
};

const MAX_ITEMS: usize = 8;
const MAX_BYTES: usize = 128 * 1024 * 1024;
const ACK_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Deserialize)]
struct Config {
    listen: String,
    source_id: String,
    audit_socket: String,
}

struct Pending {
    audit: Socket,
    request: Value,
    scene: Scene,
    submitted_version: u64,
    sent: Instant,
}

#[derive(Default)]
struct Filter {
    list_version: u64,
    latest: Option<(u64, u64)>,
    dimensions: Option<(u64, u64)>,
    waiting: VecDeque<Packet>,
    pending: Option<Pending>,
    last: Option<Scene>,
}

fn log(m: &Value, reason: &str) {
    eprintln!(
        "gate-filter source={} session={} frame={} {reason}",
        m["source_id"], m["session_id"], m["frame_id"]
    );
}

impl Filter {
    fn audit_changed(&mut self, version: u64) {
        if version > self.list_version {
            self.list_version = version;
            self.last = None;
        }
    }

    fn receive(&mut self, p: Packet, source: &str) {
        let m = &p.msg;
        if m["source_id"] != source {
            return log(m, "wrong_source");
        }
        let Some(session) = m["session_id"].as_str().and_then(|s| s.parse::<u64>().ok()) else {
            return log(m, "invalid_session");
        };
        let key = (session, m["frame_id"].as_u64().unwrap());
        if self.latest.is_some_and(|k| k >= key) {
            return log(m, "stale_frame");
        }
        let dimensions = (m["width"].as_u64().unwrap(), m["height"].as_u64().unwrap());
        if self.latest.is_some_and(|k| k.0 != session) || self.dimensions != Some(dimensions) {
            for stale in self.waiting.drain(..) {
                log(&stale.msg, "stale_session");
            }
            self.last = None;
            // An old registration can still finish in audit. It cannot become
            // the baseline for the new session.
            self.pending = None;
        }
        self.dimensions = Some(dimensions);
        self.latest = Some(key);
        let bytes = p.buffers[0].bytes().len();
        if bytes > MAX_BYTES {
            return log(m, "frame_too_large");
        }
        let mut total = bytes
            + self
                .waiting
                .iter()
                .map(|p| p.buffers[0].bytes().len())
                .sum::<usize>();
        while self.waiting.len() >= MAX_ITEMS || total > MAX_BYTES {
            let old = self.waiting.pop_front().unwrap();
            total -= old.buffers[0].bytes().len();
            log(&old.msg, "candidate_queue_full");
        }
        self.waiting.push_back(p);
    }

    fn submit(&mut self, frame: &Packet, path: &str) -> io::Result<()> {
        let Some(scene) = Scene::inspect(frame)? else {
            log(&frame.msg, "low_quality");
            return Ok(());
        };
        if self.last.as_ref().is_some_and(|last| scene.similar(last)) {
            log(&frame.msg, "similar");
            return Ok(());
        }
        let (request, inference) = scene::enqueue(frame)?;
        let audit = Socket::connect(path)?;
        audit.set_nonblocking(true)?;
        audit.send(&request, &[&frame.buffers[0], &inference])?;
        self.pending = Some(Pending {
            audit,
            request,
            scene,
            submitted_version: self.list_version,
            sent: Instant::now(),
        });
        Ok(())
    }

    fn progress(&mut self, path: &str) -> bool {
        if let Some(p) = self.pending.take() {
            if p.sent.elapsed() >= ACK_TIMEOUT {
                log(&p.request, "enqueue_timeout");
            } else {
                match p.audit.recv() {
                    Ok(r) if matches_response(&p.request, &r.msg) => {
                        if r.msg["ok"] == true {
                            log(
                                &p.request,
                                &format!(
                                    "enqueued request={} elapsed_ms={}",
                                    r.msg["request_id"],
                                    p.sent.elapsed().as_millis()
                                ),
                            );
                            // Registration and the supervisor's change notice
                            // travel over different sockets. Trust the actual
                            // registered version, even when the notice is late.
                            let version = r.msg["list_version"]
                                .as_u64()
                                .unwrap_or(p.submitted_version);
                            if version >= self.list_version {
                                self.list_version = version;
                                self.last = Some(p.scene);
                            }
                        } else {
                            log(&p.request, "enqueue_rejected");
                        }
                    }
                    Ok(r) if r.msg["type"] == "enqueue_result" => self.pending = Some(p),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => self.pending = Some(p),
                    _ => log(&p.request, "enqueue_disconnected"),
                }
            }
        }
        if self.pending.is_none()
            && let Some(frame) = self.waiting.pop_front()
        {
            if let Err(e) = self.submit(&frame, path) {
                log(&frame.msg, &format!("enqueue_failed {:?}", e.kind()));
            }
            return true;
        }
        false
    }
}

fn run(management: &Socket, configure: &Value) -> io::Result<()> {
    let c: Config = serde_json::from_value(configure.clone())?;
    if c.source_id.trim().is_empty() || c.audit_socket.is_empty() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let listener = Listener::bind(&c.listen)?;
    listener.set_nonblocking(true)?;
    management.set_nonblocking(true)?;
    management.send_msg(&response(configure, None))?;
    let mut filter = Filter::default();
    let mut input: Option<Socket> = None;
    loop {
        match management.recv() {
            Ok(p) if p.msg["type"] == "shutdown" => return Ok(()),
            Ok(p) if p.msg["type"] == "audit_changed" => {
                filter.audit_changed(p.msg["list_version"].as_u64().unwrap());
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            _ => return Err(io::ErrorKind::UnexpectedEof.into()),
        }
        if input.is_none() {
            match listener.accept() {
                Ok(s) => {
                    s.set_nonblocking(true)?;
                    input = Some(s);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e),
            }
        }
        let mut received = false;
        if let Some(s) = &input {
            match s.recv() {
                Ok(p) if p.msg["type"] == "frame" => {
                    filter.receive(p, &c.source_id);
                    received = true;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => input = None,
                _ => {
                    eprintln!("gate-filter invalid_input");
                    input = None;
                }
            }
        }
        if !filter.progress(&c.audit_socket) && !received {
            thread::sleep(Duration::from_millis(10));
        }
    }
}

fn main() -> io::Result<()> {
    let management = Socket::management()?;
    let config = management.recv()?.msg;
    if config["type"] != "configure" {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    run(&management, &config)?;
    management.send_msg(&serde_json::json!({"type":"stopped","ok":true}))
}
