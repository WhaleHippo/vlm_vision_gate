use gate_ipc::{Buffer, Socket, monotonic_ns};
use serde_json::Value;
use std::{
    collections::VecDeque,
    io,
    os::fd::AsRawFd,
    sync::{Arc, Condvar, Mutex},
    time::Duration,
};

const SAMPLE_NS: u64 = 500_000_000;
const MAX_FRAMES: usize = 3;
pub const MAX_BYTES: usize = 64 << 20;

pub struct Frame {
    pub msg: Value,
    pub original: Buffer,
}

#[derive(Default)]
struct Queue {
    path: Option<Arc<str>>,
    socket: Option<Socket>,
    subscribed_ns: u64,
    next_sample: Option<u64>,
    pending: VecDeque<Arc<Frame>>,
    bytes: usize,
    closed: bool,
}

impl Queue {
    fn pop(&mut self) {
        if let Some(frame) = self.pending.pop_front() {
            self.bytes -= frame.original.bytes().len();
        }
    }

    fn reset(&mut self) {
        self.pending.clear();
        self.bytes = 0;
        self.next_sample = None;
    }
}

#[derive(Default)]
pub struct Route {
    queue: Mutex<Queue>,
    wake: Condvar,
}

impl Route {
    fn connect(path: &str) -> io::Result<Socket> {
        let socket = Socket::connect(path)?;
        socket.set_nonblocking(true)?;
        // Bound the number of SCM_RIGHTS messages held by Linux as well.
        // The default send buffer can otherwise hide hundreds of stale frames.
        let bytes = 2048_i32;
        // SAFETY: socket and the integer option stay live through setsockopt.
        let result = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                (&bytes as *const i32).cast(),
                size_of_val(&bytes) as libc::socklen_t,
            )
        };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(socket)
    }

    pub fn subscribe(&self, path: &str) {
        let mut q = self.queue.lock().unwrap();
        q.socket = None;
        q.reset();
        q.path = Some(Arc::from(path));
        q.subscribed_ns = monotonic_ns();
        self.wake.notify_one();
    }

    pub fn unsubscribe(&self) {
        let mut q = self.queue.lock().unwrap();
        q.path = None;
        q.socket = None;
        q.reset();
        self.wake.notify_one();
    }

    pub fn new_session(&self) {
        self.queue.lock().unwrap().reset();
    }

    pub fn close(&self) {
        let mut q = self.queue.lock().unwrap();
        q.closed = true;
        q.path = None;
        q.socket = None;
        q.reset();
        self.wake.notify_one();
    }

    pub fn wants(&self, arrival_ns: u64, sample_time: u64) -> bool {
        let q = self.queue.lock().unwrap();
        q.path.is_some()
            && q.subscribed_ns <= arrival_ns
            && q.next_sample.is_none_or(|due| due <= sample_time)
    }

    pub fn push(&self, frame: &Arc<Frame>, arrival_ns: u64, sample_time: Option<u64>) {
        let mut q = self.queue.lock().unwrap();
        let size = frame.original.bytes().len();
        if q.path.is_none() || q.subscribed_ns > arrival_ns || size > MAX_BYTES {
            return;
        }
        while q.pending.len() >= MAX_FRAMES || q.bytes + size > MAX_BYTES {
            q.pop();
        }
        q.next_sample = sample_time.map(|t| t.saturating_add(SAMPLE_NS));
        q.pending.push_back(Arc::clone(frame));
        q.bytes += size;
        if q.socket.is_some() {
            self.wake.notify_one();
        }
    }

    pub fn send_loop(&self, source: &str, route: &str) {
        let mut q = self.queue.lock().unwrap();
        let mut failed = false;
        while !q.closed {
            if q.socket.is_none()
                && let Some(path) = q.path.clone()
            {
                // Retry in this route's own worker. An unsubscribe, close, or
                // even a new subscription to the same path invalidates this FD.
                drop(q);
                let result = Self::connect(&path);
                q = self.queue.lock().unwrap();
                if !q.path.as_ref().is_some_and(|p| Arc::ptr_eq(&path, p)) {
                    failed = false;
                    continue;
                }
                match result {
                    Ok(socket) => {
                        q.socket = Some(socket);
                        failed = false;
                    }
                    Err(e) => {
                        if !failed {
                            eprintln!(
                                "gate-ingest source={source} route={route} connect_error={:?}",
                                e.kind()
                            );
                            failed = true;
                        }
                        q = self
                            .wake
                            .wait_timeout(q, Duration::from_millis(100))
                            .unwrap()
                            .0;
                        continue;
                    }
                }
            }
            let (Some(frame), Some(socket)) = (q.pending.front(), q.socket.as_ref()) else {
                q = self.wake.wait(q).unwrap();
                continue;
            };
            // Nonblocking send keeps the head counted until the kernel accepts it.
            // On backpressure release the lock, leaving the head evictable.
            match socket.send(&frame.msg, &[&frame.original]) {
                Ok(()) => q.pop(),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    q = self
                        .wake
                        .wait_timeout(q, Duration::from_millis(5))
                        .unwrap()
                        .0;
                }
                Err(e) => {
                    q.socket = None;
                    q.reset();
                    drop(q);
                    eprintln!(
                        "gate-ingest source={source} route={route} send_error={:?}",
                        e.kind()
                    );
                    q = self.queue.lock().unwrap();
                }
            }
        }
    }
}
