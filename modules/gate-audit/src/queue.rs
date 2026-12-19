use crate::{
    config::{Config, Script},
    spool,
};
use gate_ipc::{Buffer, Packet, response};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    io,
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, Sender},
    },
    time::{SystemTime, UNIX_EPOCH},
};

// Keep descriptor headroom for the listener, an active call, restoring a
// spooled job and pending store acknowledgements, even for tiny frames.
const MAX_MEMORY_JOBS: usize = 256;

enum Payload {
    Memory([Buffer; 2]),
    Disk(spool::Pending),
}

#[derive(Default)]
struct Usage {
    memory_jobs: usize,
    count: usize,
    bytes: usize,
    memory: usize,
}

// Count a job once, including while it is being written to the spool.
// Removal from the waiting queue releases capacity even on a restore error.
struct Reservation {
    usage: Arc<Mutex<Usage>>,
    bytes: usize,
    memory: usize,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let mut usage = self.usage.lock().unwrap();
        usage.count -= 1;
        usage.bytes -= self.bytes;
        usage.memory -= self.memory;
        if self.memory > 0 {
            usage.memory_jobs -= 1;
        }
    }
}

struct Waiting {
    slot: Reservation,
    msg: Value,
    payload: Payload,
}

pub struct Job {
    pub msg: Value,
    pub original: Buffer,
    pub inference: Buffer,
}

pub struct Queue {
    send: Sender<Waiting>,
    usage: Arc<Mutex<Usage>>,
    run: u128,
    seq: u64,
}

pub struct Worker(Receiver<Waiting>);

fn header(frame: &Value, audit: &Script) -> io::Result<Vec<u8>> {
    #[derive(Serialize)]
    struct Header<'a> {
        frame: &'a Value,
        audit: &'a Script,
    }
    Ok(serde_json::to_vec(&Header { frame, audit })?)
}

pub fn channel() -> (Queue, Worker) {
    let (send, recv) = mpsc::channel();
    let run = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    (
        Queue {
            send,
            usage: Arc::default(),
            run,
            seq: 0,
        },
        Worker(recv),
    )
}

fn valid_images(m: &Value) -> bool {
    let original = &m["original"];
    let w = original["width"].as_u64().unwrap();
    let h = original["height"].as_u64().unwrap();
    let edge = w.max(h);
    let scale = |n: u64| {
        if edge <= 960 {
            n
        } else {
            ((n * 960 + edge / 2) / edge).max(1)
        }
    };
    m["inference"]["width"] == scale(w) && m["inference"]["height"] == scale(h)
}

impl Queue {
    fn reserve(&self, config: &Config, bytes: usize) -> Result<Reservation, &'static str> {
        let mut usage = self.usage.lock().unwrap();
        if usage.count >= config.max_items || bytes > config.max_bytes - usage.bytes {
            return Err("queue_full");
        }
        let memory =
            if usage.memory_jobs < MAX_MEMORY_JOBS && bytes <= config.memory_bytes - usage.memory {
                usage.memory_jobs += 1;
                bytes
            } else {
                0
            };
        usage.count += 1;
        usage.bytes += bytes;
        usage.memory += memory;
        Ok(Reservation {
            usage: Arc::clone(&self.usage),
            bytes,
            memory,
        })
    }

    fn push(&mut self, p: Packet, config: &Config) -> Result<String, &'static str> {
        let Packet { mut msg, buffers } = p;
        if msg["source_id"] != config.routes.source_id {
            return Err("wrong_source");
        }
        if msg["session_id"].as_str().unwrap().parse::<u64>().is_err() {
            return Err("invalid_session");
        }
        // gate-ipc already authenticated both FD tags, roles and RGB8 layouts.
        if !valid_images(&msg) {
            return Err("invalid_dimensions");
        }
        self.seq += 1;
        let id = format!("req-{}-{}", self.run, self.seq);
        msg["request_id"] = json!(id);
        msg["sequence"] = json!(self.seq);
        let header = header(&msg, &config.script).map_err(|_| "invalid_metadata")?;
        let bytes = header.len() + buffers.iter().map(|b| b.bytes().len()).sum::<usize>();
        let slot = self.reserve(config, bytes)?;
        let payload = if slot.memory > 0 {
            Payload::Memory(buffers.try_into().map_err(|_| "invalid_buffer")?)
        } else {
            Payload::Disk(
                spool::Pending::write(&config.spool, &id, &header, &buffers)
                    .map_err(|_| "spool_write_failed")?,
            )
        };
        self.send
            .send(Waiting { slot, msg, payload })
            .map_err(|_| "worker_stopped")?;
        Ok(id)
    }

    pub fn register(&mut self, p: Packet, config: &Config) -> Value {
        let mut ack = response(&p.msg, None);
        let result = match self.push(p, config) {
            Ok(id) => {
                ack["request_id"] = json!(id);
                "registered"
            }
            Err(reason) => {
                ack["ok"] = json!(false);
                ack["error"] = json!(reason);
                reason
            }
        };
        eprintln!(
            "gate-audit source={} session={} frame={} request={} {result}",
            ack["source_id"], ack["session_id"], ack["frame_id"], ack["request_id"]
        );
        ack
    }
}

impl Worker {
    pub fn next(&self, script: &Script, wait: std::time::Duration) -> Option<Job> {
        let Waiting { slot, msg, payload } = self.0.recv_timeout(wait).ok()?;
        let bytes = slot.bytes;
        drop(slot);
        let [original, inference] = match payload {
            Payload::Memory(buffers) => buffers,
            Payload::Disk(file) => {
                match header(&msg, script).and_then(|h| file.restore(&msg, &h, bytes)) {
                    Ok(buffers) => buffers,
                    Err(e) => {
                        eprintln!(
                            "gate-audit request={} spool_restore_failed {:?}",
                            msg["request_id"],
                            e.kind()
                        );
                        return None;
                    }
                }
            }
        };
        Some(Job {
            msg,
            original,
            inference,
        })
    }
}
