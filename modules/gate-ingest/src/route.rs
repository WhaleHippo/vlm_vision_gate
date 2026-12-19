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

struct Connection {
    socket: Socket,
    in_flight: usize,
}

impl Connection {
    fn connect(path: &str) -> io::Result<Self> {
        let socket = Socket::connect(path)?;
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket,
            in_flight: 0,
        })
    }

    // Linux charges the sending Unix socket until the peer dequeues the
    // packet. The charge only measures packet overhead, so keep at most one
    // packet in flight and account for its entire memfd until the queue drains.
    fn refresh(&mut self) -> io::Result<()> {
        if self.in_flight != 0 {
            let mut queued: libc::c_int = 0;
            // SAFETY: TIOCOUTQ writes one int and the socket stays open.
            if unsafe { libc::ioctl(self.socket.as_raw_fd(), libc::TIOCOUTQ, &mut queued) } < 0 {
                return Err(io::Error::last_os_error());
            }
            if queued == 0 {
                self.in_flight = 0;
            }
        }
        Ok(())
    }

    fn send(&mut self, frame: &Frame) -> io::Result<()> {
        self.refresh()?;
        if self.in_flight != 0 {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        self.socket.send(&frame.msg, &[&frame.original])?;
        self.in_flight = frame.original.bytes().len();
        Ok(())
    }
}

#[derive(Default)]
struct Queue {
    path: Option<Arc<str>>,
    connection: Option<Connection>,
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
    pub fn subscribe(&self, path: &str) {
        let mut q = self.queue.lock().unwrap();
        q.connection = None;
        q.reset();
        q.path = Some(Arc::from(path));
        q.subscribed_ns = monotonic_ns();
        self.wake.notify_one();
    }

    pub fn unsubscribe(&self) {
        let mut q = self.queue.lock().unwrap();
        q.path = None;
        q.connection = None;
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
        q.connection = None;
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
        let in_flight = q.connection.as_mut().map_or(0, |conn| {
            // A slow receiver never blocks the decoder. Keep the charge on
            // error and leave socket recovery to the route worker.
            let _ = conn.refresh();
            conn.in_flight
        });
        let limit = MAX_FRAMES - usize::from(in_flight != 0);
        while q.pending.len() >= limit || q.bytes + in_flight + size > MAX_BYTES {
            if q.pending.is_empty() {
                return;
            }
            q.pop();
        }
        q.next_sample = sample_time.map(|t| t.saturating_add(SAMPLE_NS));
        q.pending.push_back(Arc::clone(frame));
        q.bytes += size;
        if q.connection.is_some() {
            self.wake.notify_one();
        }
    }

    pub fn send_loop(&self, source: &str, route: &str) {
        let mut q = self.queue.lock().unwrap();
        let mut failed = false;
        while !q.closed {
            if q.connection.is_none()
                && let Some(path) = q.path.clone()
            {
                // Retry in this route's own worker. An unsubscribe, close, or
                // even a new subscription to the same path invalidates this FD.
                drop(q);
                let result = Connection::connect(&path);
                q = self.queue.lock().unwrap();
                if !q.path.as_ref().is_some_and(|p| Arc::ptr_eq(&path, p)) {
                    failed = false;
                    continue;
                }
                match result {
                    Ok(connection) => {
                        q.connection = Some(connection);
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
            let Queue {
                pending,
                connection,
                ..
            } = &mut *q;
            let (Some(frame), Some(conn)) = (pending.front(), connection.as_mut()) else {
                q = self.wake.wait(q).unwrap();
                continue;
            };
            // On backpressure release the lock, leaving the head evictable.
            match conn.send(frame) {
                Ok(()) => q.pop(),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    q = self
                        .wake
                        .wait_timeout(q, Duration::from_millis(5))
                        .unwrap()
                        .0;
                }
                Err(e) => {
                    q.connection = None;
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

// The camera backpressure test measures the process-wide FD count.
#[cfg(test)]
pub(crate) static FD_TEST_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;
    use gate_ipc::{Role, image};
    use serde_json::json;

    #[test]
    fn unread_fd_counts_against_byte_limit_even_across_session_changes() -> io::Result<()> {
        let _guard = FD_TEST_LOCK.lock().unwrap();
        let (tx, rx) = Socket::pair()?;
        tx.set_nonblocking(true)?;
        let mut connection = Connection {
            socket: tx,
            in_flight: 0,
        };
        // Two 36 MiB frames exceed the route's byte budget, even though
        // their JSON packets would fit in a small kernel send buffer.
        let mut msg = image(4096, 3072, 4096 * 3);
        msg["type"] = json!("frame");
        msg["source_id"] = json!("clip");
        msg["session_id"] = json!("1");
        msg["frame_id"] = json!(1);
        msg["pts_ns"] = Value::Null;
        msg["received_at_unix_ms"] = json!(1_797_639_332_123u64);
        let size = 36 << 20;
        let original = Buffer::new(&msg, Role::Original, &vec![0; size])?;
        let frame = Arc::new(Frame { msg, original });
        connection.send(&frame)?;
        assert_eq!(
            connection.send(&frame).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        let route = Route::default();
        route.subscribe("test");
        route.queue.lock().unwrap().connection = Some(connection);
        route.new_session();
        route.push(&frame, monotonic_ns(), Some(0));
        {
            let q = route.queue.lock().unwrap();
            assert!(q.pending.is_empty());
            assert_eq!(q.bytes, 0);
            assert_eq!(q.next_sample, None);
        }
        drop(rx.recv()?);
        route.push(&frame, monotonic_ns(), Some(1));
        let q = route.queue.lock().unwrap();
        assert_eq!(q.bytes, size);
        assert_eq!(q.pending.len(), 1);
        assert_eq!(q.next_sample, Some(1 + SAMPLE_NS));
        Ok(())
    }
}
