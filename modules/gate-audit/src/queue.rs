use crate::{
    config::{Config, Script},
    spool,
};
use gate_ipc::{Buffer, Packet, monotonic_ns, response};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    io,
    sync::{Arc, Condvar, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

// Keep descriptor headroom for the listener, an active call, restoring a
// spooled job and pending store acknowledgements, even for tiny frames.
const MAX_MEMORY_JOBS: usize = 256;

struct Frame {
    scripts: Arc<[Script]>,
    buffers: [Buffer; 2],
}

enum Payload {
    Memory(Frame),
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
    pub scripts: Arc<[Script]>,
    pub original: Buffer,
    pub inference: Buffer,
}

#[derive(Default)]
struct Fifo {
    waiting: Mutex<VecDeque<Waiting>>,
    ready: Condvar,
}

pub struct Queue {
    fifo: Arc<Fifo>,
    usage: Arc<Mutex<Usage>>,
    paused: bool,
    resumed_ns: Option<u64>,
    run: u128,
    seq: u64,
}

pub struct Worker(Arc<Fifo>);

// Serialize borrowed fields when reserving capacity. Disk entries keep no
// prompt text in RAM and restore the owned snapshot after integrity checks.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header<F, A> {
    frame: F,
    audits: A,
}

fn restore(file: spool::Pending, msg: &Value, bytes: usize) -> io::Result<Frame> {
    let (header, buffers) = file.restore(msg, bytes)?;
    let saved: Header<Value, Vec<Script>> = serde_json::from_slice(&header)?;
    if saved.frame != *msg || saved.audits.is_empty() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(Frame {
        scripts: saved.audits.into(),
        buffers,
    })
}

pub fn channel() -> (Queue, Worker) {
    let fifo = Arc::new(Fifo::default());
    let run = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    (
        Queue {
            fifo: Arc::clone(&fifo),
            usage: Arc::default(),
            paused: false,
            resumed_ns: None,
            run,
            seq: 0,
        },
        Worker(fifo),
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
    // The dispatcher serializes this with register(). The worker drains the
    // FIFO independently and never consults the admission flag.
    pub fn set_paused(&mut self, paused: bool) {
        if self.paused && !paused {
            self.resumed_ns = Some(monotonic_ns());
        }
        self.paused = paused;
    }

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

    fn push(
        &mut self,
        p: Packet,
        config: &Config,
        scripts: Arc<[Script]>,
    ) -> Result<String, &'static str> {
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
        // A selection made before resume can arrive on the data socket
        // after the management socket has already acknowledged resume.
        let selected_ns = msg["selected_ns"].as_u64().unwrap();
        if self.paused || self.resumed_ns.is_some_and(|cutoff| selected_ns <= cutoff) {
            return Err("audit_paused");
        }
        if scripts.is_empty() {
            return Err("no_prompts");
        }
        self.seq += 1;
        let id = format!("req-{}-{}", self.run, self.seq);
        msg["request_id"] = json!(id);
        msg["sequence"] = json!(self.seq);
        let header = serde_json::to_vec(&Header {
            frame: &msg,
            audits: &*scripts,
        })
        .map_err(|_| "invalid_metadata")?;
        let bytes = header.len() + buffers.iter().map(|b| b.bytes().len()).sum::<usize>();
        let slot = self.reserve(config, bytes)?;
        let payload = if slot.memory > 0 {
            Payload::Memory(Frame {
                scripts,
                buffers: buffers.try_into().map_err(|_| "invalid_buffer")?,
            })
        } else {
            Payload::Disk(
                spool::Pending::write(&config.spool, &id, &header, &buffers)
                    .map_err(|_| "spool_write_failed")?,
            )
        };
        self.fifo
            .waiting
            .lock()
            .unwrap()
            .push_back(Waiting { slot, msg, payload });
        self.fifo.ready.notify_one();
        Ok(id)
    }

    pub fn register(
        &mut self,
        p: Packet,
        config: &Config,
        scripts: Arc<[Script]>,
        list_version: u64,
    ) -> Value {
        let mut ack = response(&p.msg, None);
        let result = match self.push(p, config, scripts) {
            Ok(id) => {
                ack["request_id"] = json!(id);
                ack["list_version"] = json!(list_version);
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

    pub fn clear(&mut self) -> (usize, Option<&'static str>) {
        // The dispatcher is the only producer. Detach exactly the entries
        // still waiting at this point; never touch the worker's active job.
        let pending = std::mem::take(&mut *self.fifo.waiting.lock().unwrap());
        let count = pending.len();
        let mut error = None;
        for item in pending {
            if let Payload::Disk(file) = item.payload
                && let Err(e) = file.discard()
            {
                eprintln!(
                    "gate-audit request={} spool_cleanup_failed {:?}",
                    item.msg["request_id"],
                    e.kind()
                );
                error = Some("spool_cleanup_failed");
            }
        }
        (count, error)
    }
}

impl Worker {
    pub fn next(&self, wait: std::time::Duration) -> Option<Job> {
        let (mut pending, _) = self
            .0
            .ready
            .wait_timeout_while(self.0.waiting.lock().unwrap(), wait, |items| {
                items.is_empty()
            })
            .unwrap();
        let Waiting { slot, msg, payload } = pending.pop_front()?;
        let bytes = slot.bytes;
        drop(slot);
        drop(pending);
        let Frame {
            scripts,
            buffers: [original, inference],
        } = match payload {
            Payload::Memory(frame) => frame,
            Payload::Disk(file) => match restore(file, &msg, bytes) {
                Ok(frame) => frame,
                Err(e) => {
                    eprintln!(
                        "gate-audit request={} spool_restore_failed {:?}",
                        msg["request_id"],
                        e.kind()
                    );
                    return None;
                }
            },
        };
        Some(Job {
            msg,
            scripts,
            original,
            inference,
        })
    }
}
