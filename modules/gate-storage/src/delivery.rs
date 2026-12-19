use std::{
    collections::VecDeque,
    env,
    io::{self, Write},
    net::{IpAddr, SocketAddr, TcpListener, TcpStream},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

const CLIENT_LIMIT: usize = 64;
const ITEM_LIMIT: usize = 4;
const BYTE_LIMIT: usize = 256 * 1024 * 1024;
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

pub struct Pair {
    header: [u8; 8],
    json: Vec<u8>,
    webp: Vec<u8>,
}

impl Pair {
    pub fn new(json: Vec<u8>, webp: Vec<u8>) -> Self {
        let mut header = [0; 8];
        header[..4].copy_from_slice(&(json.len() as u32).to_be_bytes());
        header[4..].copy_from_slice(&(webp.len() as u32).to_be_bytes());
        Self { header, json, webp }
    }

    fn len(&self) -> usize {
        self.header.len() + self.json.len() + self.webp.len()
    }

    fn chunk(&self, mut offset: usize) -> &[u8] {
        for bytes in [&self.header[..], &self.json, &self.webp] {
            if offset < bytes.len() {
                return &bytes[offset..];
            }
            offset -= bytes.len();
        }
        &[]
    }
}

struct Client {
    socket: TcpStream,
    pending: VecDeque<(Arc<Pair>, Instant)>,
    offset: usize,
    bytes: usize,
}

impl Client {
    fn enqueue(&mut self, pair: &Arc<Pair>, deadline: Instant) -> bool {
        if self.pending.len() == ITEM_LIMIT || self.bytes + pair.len() > BYTE_LIMIT {
            return false;
        }
        self.bytes += pair.len();
        self.pending.push_back((Arc::clone(pair), deadline));
        true
    }

    fn flush_chunk(&mut self) -> bool {
        let Some((pair, deadline)) = self.pending.front() else {
            return matches!(self.socket.peek(&mut [0]), Err(e) if e.kind() == io::ErrorKind::WouldBlock);
        };
        if Instant::now() >= *deadline {
            return false;
        }
        let chunk = pair.chunk(self.offset);
        match self.socket.write(&chunk[..chunk.len().min(128 * 1024)]) {
            Ok(0) => false,
            Ok(n) => {
                self.offset += n;
                if self.offset == pair.len() {
                    self.bytes -= pair.len();
                    self.pending.pop_front();
                    self.offset = 0;
                }
                true
            }
            Err(e) => e.kind() == io::ErrorKind::WouldBlock,
        }
    }
}

struct Hub {
    address: SocketAddr,
    retry: Instant,
    listener: Option<TcpListener>,
    clients: Vec<Client>,
}

impl Hub {
    fn accept(&mut self) {
        if self.listener.is_none() && Instant::now() >= self.retry {
            self.retry = Instant::now() + Duration::from_secs(1);
            match TcpListener::bind(self.address).and_then(|l| {
                l.set_nonblocking(true)?;
                Ok(l)
            }) {
                Ok(listener) => self.listener = Some(listener),
                Err(e) => eprintln!("gate-storage result_bind_failed kind={:?}", e.kind()),
            }
        }
        if let Some(listener) = &self.listener {
            for _ in 0..CLIENT_LIMIT {
                let (socket, _) = match listener.accept() {
                    Ok(client) => client,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => {
                        eprintln!("gate-storage result_accept_failed kind={:?}", e.kind());
                        self.listener = None;
                        break;
                    }
                };
                if self.clients.len() < CLIENT_LIMIT && socket.set_nonblocking(true).is_ok() {
                    self.clients.push(Client {
                        socket,
                        pending: VecDeque::new(),
                        offset: 0,
                        bytes: 0,
                    });
                }
            }
        }
    }
}

fn internal(addr: SocketAddr) -> bool {
    match addr.ip().to_canonical() {
        IpAddr::V4(v) => v.is_private() || v.is_link_local() || v.is_loopback(),
        IpAddr::V6(v) => v.is_unique_local() || v.is_unicast_link_local() || v.is_loopback(),
    }
}

#[derive(Default)]
pub struct Delivery {
    hub: Option<Arc<Mutex<Hub>>>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Delivery {
    pub fn start() -> Self {
        let Some(value) = env::var_os("GATE_RESULT_ADDR") else {
            return Self::default();
        };
        let Some(address) = value
            .to_str()
            .and_then(|v| v.parse().ok())
            .filter(|v| internal(*v))
        else {
            eprintln!("gate-storage invalid_result_address");
            return Self::default();
        };
        let mut hub = Hub {
            address,
            retry: Instant::now(),
            listener: None,
            clients: Vec::new(),
        };
        hub.accept();
        let hub = Arc::new(Mutex::new(hub));
        let state = Arc::clone(&hub);
        let worker = thread::spawn(move || {
            let mut closing = None;
            loop {
                let mut guard = state.lock().unwrap();
                if Arc::strong_count(&state) == 1 {
                    guard.listener = None;
                    closing.get_or_insert_with(|| Instant::now() + Duration::from_millis(500));
                } else {
                    guard.accept();
                }
                guard.clients.retain_mut(Client::flush_chunk);
                let busy = guard.clients.iter().any(|c| !c.pending.is_empty());
                if closing.is_some_and(|until| !busy || Instant::now() >= until) {
                    break;
                }
                drop(guard);
                thread::park_timeout(Duration::from_millis(if busy { 2 } else { 50 }));
            }
        });
        Self {
            hub: Some(hub),
            worker: Some(worker),
        }
    }

    // Serialize the visibility boundary with accepting clients. Only the delivery
    // thread writes sockets. No storage path or original FD enters its queue.
    pub fn commit(&self, pair: Pair, rename: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        let Some(hub) = &self.hub else {
            return rename();
        };
        let mut state = hub.lock().unwrap();
        state.accept();
        rename()?;
        let pair = Arc::new(pair);
        let deadline = Instant::now() + WRITE_TIMEOUT;
        state
            .clients
            .retain_mut(|client| client.enqueue(&pair, deadline));
        if let Some(worker) = &self.worker {
            worker.thread().unpark();
        }
        Ok(())
    }
}

impl Drop for Delivery {
    fn drop(&mut self) {
        self.hub = None;
        if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn accepts_only_explicit_internal_addresses() {
        for address in ["127.0.0.1:8000", "192.168.10.20:8556", "[fd01::1]:8556"] {
            assert!(internal(address.parse().unwrap()));
        }
        for address in ["0.0.0.0:8556", "[::]:8556", "8.8.8.8:8556"] {
            assert!(!internal(address.parse().unwrap()));
        }
    }
}
