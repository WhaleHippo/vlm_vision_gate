use crate::config::Config;
use gate_ipc::Socket;
use serde_json::{Value, json};
use signal_hook::consts::{SIGKILL, SIGTERM};
use std::{
    collections::{BTreeMap, HashMap},
    env,
    io::{self, ErrorKind},
    os::unix::process::CommandExt,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, PartialEq, Eq, Debug, PartialOrd, Ord)]
pub enum Node {
    Control,
    Media,
    Yunet,
    Storage,
    Vlm,
    Audit,
    Filter,
    Ingest(String),
    Stream(String),
}
use Node::*;

impl Node {
    fn binary(&self) -> &'static str {
        match self {
            Control => "gate-control",
            Media => "mediamtx",
            Yunet => "gate-yunet",
            Storage => "gate-storage",
            Vlm => "gate-vlm-client",
            Audit => "gate-audit",
            Filter => "gate-filter",
            Ingest(_) => "gate-ingest",
            Stream(_) => "gate-stream",
        }
    }
}

fn media_command(config: &Config) -> Command {
    let mut cmd = Command::new(Media.binary());
    cmd.arg(&config.media_config)
        .stdin(Stdio::null())
        .env("MTX_RTSPADDRESS", config.rtsp.to_string());
    if let (Ok(user), Ok(pass)) = (
        env::var("GATE_PUBLISH_USER"),
        env::var("GATE_PUBLISH_PASSWORD"),
    ) && !user.trim().is_empty()
        && user.trim() != "any"
        && !pass.trim().is_empty()
    {
        cmd.env("MTX_AUTHINTERNALUSERS_1_USER", user)
            .env("MTX_AUTHINTERNALUSERS_1_PASS", pass)
            .env("MTX_AUTHINTERNALUSERS_1_PERMISSIONS_0_ACTION", "publish");
    }
    cmd
}

// Linux PID 1 also inherits orphaned grandchildren. Reap all exits at one
// place and associate terminal statuses with managed leaders by PID.
unsafe extern "C" {
    fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
    fn kill(pid: i32, sig: i32) -> i32;
}

fn reap() -> HashMap<i32, i32> {
    const WNOHANG: i32 = 1;
    let mut exits = HashMap::new();
    loop {
        let mut status = 0;
        // SAFETY: the status buffer is valid and all child waits are owned here.
        let pid = unsafe { waitpid(-1, &mut status, WNOHANG) };
        if pid <= 0 {
            break;
        }
        exits.insert(pid, status);
    }
    exits
}

struct Worker {
    pid: i32,
    socket: Option<Socket>,
    started: Instant,
    ready: bool,
    stop_by: Option<Instant>,
}

impl Worker {
    fn launch(config: &Config, node: &Node, msg: &Value) -> io::Result<Self> {
        let (mut cmd, socket) = if *node == Media {
            (media_command(config), None)
        } else {
            let (parent, child) = Socket::pair()?;
            parent.set_nonblocking(true)?;
            parent.send_msg(msg)?;
            let mut command = Command::new(config.bin.join(node.binary()));
            command.stdin(child.into_stdio());
            (command, Some(parent))
        };
        if *node != Vlm {
            cmd.env_remove("VLM_API_KEY");
        }
        if env::var_os("GATE_CONTAINER").is_some() {
            // The host test fixture must never bypass the image's mount check.
            cmd.env_remove("GATE_TEST_STORAGE_DIR");
            if *node != Audit {
                // Only the audit worker may acquire the spool group on exec.
                // SAFETY: the hook only makes a prctl syscall and reads errno.
                unsafe {
                    cmd.pre_exec(|| {
                        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                            return Err(io::Error::last_os_error());
                        }
                        Ok(())
                    });
                }
            }
        }
        if !matches!(node, Stream(_)) {
            cmd.env_remove("GATE_PUBLISH_PASSWORD");
        }
        let pid = cmd.process_group(0).spawn()?.id() as i32;
        eprintln!("gate-supervisor started {node:?} pid={pid}");
        Ok(Self {
            pid,
            socket,
            started: Instant::now(),
            ready: *node == Media,
            stop_by: None,
        })
    }

    fn signal(&self, sig: i32) {
        // SAFETY: -pid selects only the private group created by process_group(0).
        unsafe {
            kill(-self.pid, sig);
        }
    }

    fn terminate(&mut self) {
        if self.stop_by.is_none() {
            self.stop_by = Some(Instant::now() + Duration::from_secs(2));
            match &self.socket {
                Some(sock) => {
                    if sock.send_msg(&json!({"type":"shutdown"})).is_err() {
                        self.signal(SIGKILL);
                    }
                }
                None => self.signal(SIGTERM),
            }
        }
    }

    fn read(&mut self, node: &Node, events: &mut Vec<Event>) {
        if let Some(deadline) = self.stop_by {
            if Instant::now() >= deadline {
                self.signal(SIGKILL);
            }
            return;
        }
        let Some(sock) = &self.socket else { return };
        if !self.ready && self.started.elapsed() > Duration::from_secs(10) {
            eprintln!("gate-supervisor {node:?} startup timeout");
            self.signal(SIGKILL);
            return;
        }
        // Bound work per child so an active control socket cannot starve other events.
        for _ in 0..64 {
            match sock.recv() {
                Ok(packet) if !self.ready => {
                    if packet.msg["type"] != "ready" || packet.msg["ok"] != true {
                        eprintln!("gate-supervisor {node:?} configuration failed");
                        self.signal(SIGKILL);
                        return;
                    }
                    self.ready = true;
                    if *node == Audit
                        && let Some(version) = packet.msg["list_version"].as_u64()
                    {
                        // A process may have saved a new list just before losing the reply.
                        events.push(Event::AuditReady(version));
                    }
                }
                Ok(packet) if packet.buffers.is_empty() => {
                    events.push(Event::Message(node.clone(), packet.msg))
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {
                    break;
                }
                _ => {
                    self.signal(SIGKILL);
                    break;
                }
            }
        }
    }
}

pub enum Event {
    AuditReady(u64),
    Message(Node, Value),
    Exited(Node, bool),
}

pub struct Pool<'a> {
    pub config: &'a Config,
    workers: BTreeMap<Node, Worker>,
    retries: BTreeMap<Node, (u32, Instant)>,
}

impl<'a> Pool<'a> {
    pub fn new(config: &'a Config) -> Self {
        Self {
            config,
            workers: BTreeMap::new(),
            retries: BTreeMap::new(),
        }
    }

    pub fn ready(&self, node: &Node) -> bool {
        self.workers
            .get(node)
            .is_some_and(|w| w.ready && w.stop_by.is_none())
    }
    pub fn exists(&self, node: &Node) -> bool {
        self.workers.contains_key(node)
    }
    pub fn failed(&self, node: &Node) -> bool {
        self.retries.contains_key(node)
    }
    pub fn can_start(&self, node: &Node) -> bool {
        !self.exists(node)
            && self
                .retries
                .get(node)
                .is_none_or(|(_, t)| Instant::now() >= *t)
    }
    pub fn retry(&mut self, node: &Node) {
        let attempt = self
            .retries
            .entry(node.clone())
            .or_insert((0, Instant::now()));
        attempt.0 = (attempt.0 + 1).min(7);
        attempt.1 = Instant::now() + Duration::from_millis(100 << (attempt.0 - 1));
    }

    pub fn start(&mut self, node: Node, msg: &Value) -> bool {
        if !self.can_start(&node) {
            return false;
        }
        match Worker::launch(self.config, &node, msg) {
            Ok(worker) => {
                self.workers.insert(node, worker);
                true
            }
            Err(err) => {
                eprintln!("gate-supervisor {node:?} spawn failed {:?}", err.kind());
                self.retry(&node);
                false
            }
        }
    }

    pub fn send(&self, node: &Node, msg: &Value) -> bool {
        if let Some(w) = self.workers.get(node)
            && let Some(sock) = &w.socket
            && w.stop_by.is_none()
        {
            if sock.send_msg(msg).is_ok() {
                return true;
            }
            // A lost management command would desynchronize the route state.
            eprintln!("gate-supervisor {node:?} management send failed");
            w.signal(SIGKILL);
        }
        false
    }

    pub fn stop(&mut self, node: &Node) {
        if let Some(w) = self.workers.get_mut(node) {
            w.terminate();
        }
    }

    pub fn poll(&mut self) -> Vec<Event> {
        let exits = reap();
        let mut events = Vec::new();
        let mut failures = Vec::new();
        self.workers.retain(|node, w| {
            // Drain final input_state(ended) even if the process has already exited.
            w.read(node, &mut events);
            if w.ready && w.started.elapsed() >= Duration::from_secs(30) {
                self.retries.remove(node);
            }
            if let Some(status) = exits.get(&w.pid) {
                w.signal(SIGKILL);
                eprintln!(
                    "gate-supervisor exited {node:?} pid={} status={status}",
                    w.pid
                );
                if w.stop_by.is_none() {
                    failures.push(node.clone());
                }
                events.push(Event::Exited(node.clone(), w.stop_by.is_some()));
                false
            } else {
                true
            }
        });
        for node in failures {
            self.retry(&node);
        }
        events
    }

    pub fn shutdown(&mut self) {
        // Upstream first. Allow audit and storage a bounded drain while their
        // respective VLM and detection services are still available.
        for rank in 0..=4 {
            for (node, w) in &mut self.workers {
                let stage = match node {
                    Control | Ingest(_) | Filter | Stream(_) => 0,
                    Audit => 1,
                    Storage | Vlm => 2,
                    Yunet => 3,
                    Media => 4,
                };
                if rank == stage {
                    w.terminate();
                }
            }
            while self.workers.values().any(|w| w.stop_by.is_some()) {
                self.poll();
                thread::sleep(Duration::from_millis(10));
            }
        }
        reap();
    }
}
