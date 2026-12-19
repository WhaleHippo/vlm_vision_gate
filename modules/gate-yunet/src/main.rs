mod detector;

use detector::{Detection, Detector};
use gate_ipc::{Listener, Packet, Socket, monotonic_ns, response};
use serde_json::{Value, json};
use std::{
    env, io,
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{
        Arc, Weak,
        mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError},
    },
    thread,
    time::Duration,
};

// Limits include executing jobs and unsent replies. Each request retains one
// sealed FD. A single purpose can hold two padded 8K RGB8 frames.
const MAX_BYTES: usize = 256 * 1024 * 1024;
const MAX_JOBS: usize = 5;
const MAX_CLIENTS: usize = 64;

struct Job {
    packet: Weak<Packet>,
    deadline: u64,
    result: SyncSender<Detection>,
}

fn worker(path: &Path, jobs: Receiver<Job>) {
    let mut detector = catch_unwind(|| Detector::load(path))
        .ok()
        .and_then(Result::ok);
    for job in jobs {
        // Disconnect, shutdown and expiry drop the only strong reference
        // to a queued packet, releasing its mapping even before dequeue.
        let Some(packet) = job.packet.upgrade() else {
            continue;
        };
        let answer = catch_unwind(AssertUnwindSafe(|| {
            if monotonic_ns() >= job.deadline {
                return Err("deadline_exceeded");
            }
            if detector.is_none() {
                detector = Some(Detector::load(path)?);
            }
            detector.as_ref().unwrap().detect(packet, job.deadline)
        }))
        .unwrap_or(Err("inference_failed"));
        if matches!(answer, Err("inference_failed" | "invalid_output")) {
            detector = None;
        }
        let _ = job.result.try_send(answer);
    }
}

struct Pending {
    client: Weak<Socket>,
    packet: Arc<Packet>,
    started: u64,
    deadline: u64,
    result: Receiver<Detection>,
}

struct Queue {
    jobs: SyncSender<Job>,
    pending: Vec<Pending>,
}

fn reply(socket: &Socket, request: &Value, started: u64, answer: Detection) -> io::Result<()> {
    let mut msg = response(request, answer.as_ref().err().copied());
    if let Ok(faces) = answer {
        msg["faces"] = json!(faces);
    }
    if msg["ok"] == true && monotonic_ns() >= request["deadline_ns"].as_u64().unwrap() {
        msg = response(request, Some("deadline_exceeded"));
    }
    let sent = socket.send_msg(&msg);
    if msg["ok"] == false || sent.is_err() {
        eprintln!(
            "gate-yunet source={} session={} frame={} purpose={} detection={} elapsed_us={} error={}",
            request["source_id"],
            request["session_id"],
            request["frame_id"],
            request["purpose"],
            request["detection_id"],
            (monotonic_ns() - started) / 1000,
            msg["error"].as_str().unwrap_or("send_failed"),
        );
    }
    sent
}

impl Queue {
    fn new() -> (Self, Receiver<Job>) {
        let (jobs, rx) = mpsc::sync_channel(MAX_JOBS);
        (
            Self {
                jobs,
                pending: Vec::new(),
            },
            rx,
        )
    }

    fn submit(&mut self, client: &Arc<Socket>, packet: Packet) -> io::Result<()> {
        let started = monotonic_ns();
        let deadline = packet.msg["deadline_ns"].as_u64().unwrap();
        let reject = |reason| reply(client, &packet.msg, started, Err(reason));
        if started >= deadline {
            return reject("deadline_exceeded");
        }
        let size = packet.buffers[0].bytes().len();
        if size > MAX_BYTES {
            return reject("frame_too_large");
        }
        let used: usize = self
            .pending
            .iter()
            .map(|p| p.packet.buffers[0].bytes().len())
            .sum();
        if self.pending.len() == MAX_JOBS || used + size > MAX_BYTES {
            return reject("queue_full");
        }

        let packet = Arc::new(packet);
        let (tx, result) = mpsc::sync_channel(1);
        let job = Job {
            packet: Arc::downgrade(&packet),
            deadline,
            result: tx,
        };
        match self.jobs.try_send(job) {
            Ok(()) => self.pending.push(Pending {
                client: Arc::downgrade(client),
                packet,
                started,
                deadline,
                result,
            }),
            Err(err) => {
                let error = match err {
                    TrySendError::Full(_) => "queue_full",
                    TrySendError::Disconnected(_) => "worker_unavailable",
                };
                reply(client, &packet.msg, started, Err(error))?;
            }
        }
        Ok(())
    }

    fn flush(&mut self) {
        self.pending.retain(|pending| {
            let Some(client) = pending.client.upgrade() else {
                return false;
            };
            let answer = if monotonic_ns() >= pending.deadline {
                Err("deadline_exceeded")
            } else {
                match pending.result.try_recv() {
                    Ok(answer) => answer,
                    Err(TryRecvError::Disconnected) => Err("worker_unavailable"),
                    Err(TryRecvError::Empty) => return true,
                }
            };
            if reply(&client, &pending.packet.msg, pending.started, answer).is_err() {
                let _ = client.shutdown();
            }
            false
        });
    }
}

fn serve(
    management: &Socket,
    listener: Listener,
    mut stream: Queue,
    mut storage: Queue,
) -> io::Result<Option<Value>> {
    let mut clients: Vec<Arc<Socket>> = Vec::new();
    loop {
        match management.recv() {
            Ok(packet) if packet.msg["type"] == "shutdown" => return Ok(Some(packet.msg)),
            Ok(_) => return Err(io::ErrorKind::InvalidData.into()),
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
            Err(err) => return Err(err),
        }
        // Limit each peer to one receive per pass. A stalled reader cannot
        // block another request or keep a completed frame mapped.
        clients.retain(|client| match client.recv() {
            Ok(packet) if packet.msg["type"] == "detect" => {
                let queue = if packet.msg["purpose"] == "stream" {
                    &mut stream
                } else {
                    &mut storage
                };
                queue.submit(client, packet).is_ok()
            }
            Ok(_) => false,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => true,
            Err(err) => {
                if err.kind() == io::ErrorKind::InvalidData {
                    eprintln!("gate-yunet error=invalid_packet detail={err}");
                }
                false
            }
        });
        stream.flush();
        storage.flush();
        for _ in 0..MAX_CLIENTS {
            match listener.accept() {
                Ok(socket) if clients.len() < MAX_CLIENTS => {
                    socket.set_nonblocking(true)?;
                    clients.push(Arc::new(socket));
                }
                Ok(_) => eprintln!("gate-yunet error=connection_limit"),
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) => return Err(err),
            }
        }
        thread::sleep(Duration::from_millis(1));
    }
}

fn run() -> io::Result<()> {
    let management = Socket::management()?;
    let config = management.recv()?.msg;
    if config["type"] != "configure" {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let listener = config["listen"]
        .as_str()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))
        .and_then(Listener::bind);
    let listener = match listener {
        Ok(listener) => listener,
        Err(err) => {
            management.send_msg(&response(&config, Some("listen_failed")))?;
            return Err(err);
        }
    };
    let path =
        PathBuf::from(env::var_os("GATE_CONFIG_DIR").unwrap_or_else(|| "/etc/vision-gate".into()))
            .join("yunet.onnx");
    listener.set_nonblocking(true)?;
    management.set_nonblocking(true)?;
    let shutdown = thread::scope(|scope| {
        let (stream, stream_jobs) = Queue::new();
        let (storage, storage_jobs) = Queue::new();
        scope.spawn(|| worker(&path, stream_jobs));
        scope.spawn(|| worker(&path, storage_jobs));
        management.send_msg(&response(&config, None))?;
        serve(&management, listener, stream, storage)
    })?;
    if let Some(shutdown) = shutdown {
        management.send_msg(&response(&shutdown, None))?;
    }
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("gate-yunet error={:?}", err.kind());
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gate_ipc::{Buffer, Role};

    fn packet(id: usize) -> Packet {
        let msg = json!({
            "type":"detect", "source_id":"cam", "session_id":"2", "frame_id":7,
            "purpose":"stream", "detection_id":id.to_string(), "deadline_ns":u64::MAX,
            "width":1, "height":1, "pixel_format":"RGB8", "stride_bytes":3, "size_bytes":3,
        });
        let buffer = Buffer::new(&msg, Role::Original, &[1, 2, 3]).unwrap();
        Packet {
            msg,
            buffers: vec![buffer],
        }
    }

    #[test]
    fn blocked_worker_is_bounded_and_cancellation_releases_queued_buffers() {
        let (mut queue, jobs) = Queue::new();
        let (client, server) = Socket::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        let server = Arc::new(server);
        for n in 0..=MAX_JOBS {
            queue.submit(&server, packet(n)).unwrap();
        }
        let rejected = client.recv().unwrap().msg;
        assert_eq!(rejected["detection_id"], MAX_JOBS.to_string());
        assert_eq!(rejected["error"], "queue_full");
        assert_eq!(queue.pending.len(), MAX_JOBS);

        let job = jobs.try_recv().unwrap();
        job.result.send(Ok(vec![[0, 0, 1, 1]])).unwrap();
        queue.pending[0].deadline = 0;
        queue.flush();
        assert_eq!(client.recv().unwrap().msg["error"], "deadline_exceeded");
        assert!(job.packet.upgrade().is_none());
        drop(server);
        queue.flush();
        assert!(queue.pending.is_empty());
        assert!(jobs.try_iter().all(|j| j.packet.upgrade().is_none()));
    }
}
