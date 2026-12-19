use crate::process::{
    Node,
    Node::{Control, Media},
    Pool,
};
use gate_ipc::{matches_response, response};
use serde_json::{Value, json};
use std::{
    collections::{HashSet, VecDeque},
    time::{Duration, Instant},
};

const APPLY_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Default)]
pub struct Clients {
    pub open: HashSet<String>,
    pub epoch: u64,
}

pub struct Request {
    pub msg: Value,
    epoch: u64,
    pub received: Instant,
}

impl Request {
    pub fn new(msg: Value, clients: &Clients) -> Self {
        Self {
            msg,
            epoch: clients.epoch,
            received: Instant::now(),
        }
    }

    pub fn connected(&self, clients: &Clients) -> bool {
        // A restarted control process can legitimately re-use both IDs.
        self.epoch == clients.epoch
            && clients
                .open
                .contains(self.msg["connection_id"].as_str().unwrap())
    }

    pub fn reply(&self, pool: &Pool, clients: &Clients, result: Result<Option<Settings>, &str>) {
        if !self.connected(clients) {
            return;
        }
        let id = &self.msg["source_id"];
        let mut out = response(&self.msg, result.err());
        out["source_id"] = id.clone();
        match result {
            Ok(Some(settings)) => {
                settings.write(&mut out);
                out["state"] = json!("streaming");
                out["path"] = json!(format!("/{}", id.as_str().unwrap()));
            }
            Ok(None) => out["state"] = json!("stopped"),
            Err(_) => (),
        }
        pool.send(&Control, &out);
    }
}

#[derive(Clone, Copy, PartialEq)]
pub struct Settings {
    edge: u32,
    bitrate: u32,
    fps: u32,
}

impl Settings {
    fn read(msg: &Value, base: Option<Self>) -> Option<Self> {
        let number = |key: &str, default: Option<u32>| match msg.get(key) {
            None => default,
            Some(n) => u32::try_from(n.as_u64()?).ok(),
        };
        let edge = number("long_edge_px", base.map(|s| s.edge))?;
        let bitrate = number("bitrate_bps", base.map(|s| s.bitrate))?;
        let fps = number("fps", base.map(|s| s.fps))?;
        (edge >= 2 && bitrate > 0 && (10..=30).contains(&fps)).then_some(Self {
            edge,
            bitrate,
            fps,
        })
    }

    fn write(&self, msg: &mut Value) {
        msg["long_edge_px"] = json!(self.edge);
        msg["bitrate_bps"] = json!(self.bitrate);
        msg["fps"] = json!(self.fps);
    }
}

struct Pending {
    request: Option<Request>, // Recovery has no waiting TCP client.
    config: Value,
    started: Instant,
}

pub struct Channel {
    id: String,
    input: Node,
    publisher: Node,
    socket: String,
    ended: bool,
    disconnected: bool,
    awaiting_audit_route: bool,
    auditing: bool,
    subscribed: bool,
    applied: Option<Settings>,
    generation: u64,
    pending: Option<Pending>,
    stopping: Option<Request>,
    queue: VecDeque<Request>,
}

impl Channel {
    pub fn new(id: &str, index: usize) -> Self {
        Self {
            id: id.into(),
            input: Node::Ingest(id.into()),
            publisher: Node::Stream(id.into()),
            socket: format!("stream-{index}"),
            ended: false,
            disconnected: false,
            awaiting_audit_route: false,
            auditing: false,
            subscribed: false,
            applied: None,
            generation: 0,
            pending: None,
            stopping: None,
            queue: VecDeque::new(),
        }
    }

    pub fn enqueue(&mut self, req: Request, pool: &Pool, clients: &Clients) {
        if self.queue.len() >= 128 {
            req.reply(pool, clients, Err("busy"));
        } else {
            self.queue.push_back(req);
        }
    }

    fn subscribe(&self, pool: &Pool, route: &str, socket: &str) -> bool {
        pool.send(
            &self.input,
            &json!({"type":"subscribe","source_id":self.id,
            "route":route,"socket":pool.config.socket(socket)}),
        )
    }

    fn unsubscribe(&self, pool: &Pool, route: &str) {
        pool.send(
            &self.input,
            &json!({"type":"unsubscribe","source_id":self.id,"route":route}),
        );
    }

    fn input(&mut self, pool: &mut Pool, audit_ready: bool, audit_failed: bool) {
        if self.ended {
            return;
        }
        let selected = pool.config.audit.as_ref() == Some(&self.id);
        if pool.can_start(&self.input) && (!selected || audit_ready || audit_failed) {
            let source = &pool.config.sources[&self.id];
            self.awaiting_audit_route = selected;
            let msg = json!({"type":"configure","source_id":self.id,"kind":source.kind,
                "adapter":source.adapter,"endpoint":source.endpoint,"audit":selected});
            pool.start(self.input.clone(), &msg);
        }

        if !selected || !pool.ready(&self.input) {
            return;
        }
        // The designated input waits for a routing decision before opening.
        // A temporary audit outage must not prevent decoding or streaming.
        let want_audit = audit_ready;
        if want_audit && !self.auditing {
            self.auditing = self.subscribe(pool, "audit", "filter");
        } else if !want_audit && (self.auditing || self.awaiting_audit_route) {
            self.unsubscribe(pool, "audit");
            self.auditing = false;
        }
        self.awaiting_audit_route = false;
    }

    pub fn input_state(&mut self, pool: &mut Pool, clients: &Clients, msg: &Value) {
        if msg["source_id"] != self.id || self.ended {
            return;
        }
        match msg["state"].as_str() {
            Some("ended") => {
                self.ended = true;
                self.cancel(pool, clients, "input_ended");
                if self.auditing {
                    self.unsubscribe(pool, "audit");
                    self.auditing = false;
                }
                pool.stop(&self.input);
            }
            Some("ready") => self.disconnected = false,
            Some("disconnected" | "error") => {
                self.disconnected = true;
                self.interrupt(pool, clients, "input_disconnected");
            }
            _ => (),
        }
    }

    pub fn input_lost(&mut self, pool: &mut Pool, clients: &Clients) {
        self.auditing = false;
        self.disconnected = false;
        self.interrupt(pool, clients, "input_unavailable");
    }

    fn detach(&mut self, pool: &mut Pool) {
        if self.subscribed {
            self.unsubscribe(pool, "stream");
            self.subscribed = false;
        }
        pool.stop(&self.publisher);
    }

    // Recoverable faults leave only the last confirmed settings intact.
    pub fn interrupt(&mut self, pool: &mut Pool, clients: &Clients, reason: &str) {
        if let Some(job) = self.pending.take()
            && let Some(request) = job.request
        {
            request.reply(pool, clients, Err(reason));
        }
        self.detach(pool);
    }

    pub fn cancel(&mut self, pool: &mut Pool, clients: &Clients, reason: &str) {
        self.applied = None;
        self.interrupt(pool, clients, reason);
        for request in self.queue.drain(..) {
            request.reply(pool, clients, Err(reason));
        }
    }

    fn configure(
        &mut self,
        pool: &mut Pool,
        clients: &Clients,
        settings: Settings,
        request: Option<Request>,
    ) {
        self.generation += 1;
        let mut config = json!({"type":"configure","source_id":self.id,"generation":self.generation,
            "listen":pool.config.socket(&self.socket),"yunet_socket":pool.config.socket("yunet")});
        settings.write(&mut config);
        let sent = if self.subscribed {
            pool.send(&self.publisher, &config)
        } else {
            pool.start(self.publisher.clone(), &config)
        };
        if sent {
            self.pending = Some(Pending {
                request,
                config,
                started: Instant::now(),
            });
        } else if let Some(req) = request {
            req.reply(pool, clients, Err("publisher_unavailable"));
        }
    }

    pub fn stream_state(&mut self, pool: &mut Pool, clients: &Clients, msg: &Value) {
        if !self.subscribed
            || !self
                .pending
                .as_ref()
                .is_some_and(|p| matches_response(&p.config, msg))
        {
            return;
        }
        let job = self.pending.take().unwrap();
        let settings = Settings::read(msg, None);
        if msg["ok"] == true
            && msg["path"] == format!("/{}", self.id)
            && settings.is_some()
            && settings == Settings::read(&job.config, None)
        {
            self.applied = settings;
            if let Some(req) = job.request {
                req.reply(pool, clients, Ok(settings));
            }
            return;
        }
        if let Some(req) = job.request {
            req.reply(
                pool,
                clients,
                Err(msg["error"].as_str().unwrap_or("invalid_stream_state")),
            );
            if msg["ok"] == false && msg["restored"] == true && self.applied.is_some() {
                return;
            }
            self.applied = None;
        } else {
            pool.retry(&self.publisher);
        }
        self.detach(pool);
    }

    fn execute(&mut self, pool: &mut Pool, clients: &Clients, req: Request) {
        let reject = |why| req.reply(pool, clients, Err(why));
        let op = &req.msg["op"];
        if op == "stop" {
            self.applied = None;
            self.detach(pool);
            self.stopping = Some(req);
            return;
        }
        if self.ended {
            return reject("input_ended");
        }
        if op == "start" && self.applied.is_some() {
            return reject("already_started");
        }
        if op == "update" && !self.subscribed {
            return reject("not_streaming");
        }
        if op != "start" && op != "update" {
            return reject("invalid_command");
        }
        let Some(settings) = Settings::read(&req.msg, self.applied) else {
            return reject("invalid_settings");
        };
        if !pool.ready(&self.input) || self.disconnected || !pool.ready(&Media) {
            return reject("unavailable");
        }
        self.configure(pool, clients, settings, Some(req));
    }

    pub fn tick(
        &mut self,
        pool: &mut Pool,
        clients: &Clients,
        audit_ready: bool,
        audit_failed: bool,
    ) {
        self.input(pool, audit_ready, audit_failed);
        if let Some(job) = &self.pending {
            if job.request.is_none() && self.queue.front().is_some_and(|r| r.msg["op"] == "stop") {
                self.applied = None;
                self.interrupt(pool, clients, "cancelled");
                self.stopping = self.queue.pop_front();
            } else if job.started.elapsed() > APPLY_TIMEOUT {
                pool.retry(&self.publisher);
                self.interrupt(pool, clients, "publish_timeout");
            } else if !self.subscribed && pool.ready(&self.publisher) {
                self.subscribed = self.subscribe(pool, "stream", &self.socket);
                if !self.subscribed {
                    self.interrupt(pool, clients, "subscribe_failed");
                }
            }
            return;
        }
        // Do not reuse a path or acknowledge stop until the old producer exits.
        if !self.subscribed && pool.exists(&self.publisher) {
            return;
        }
        if let Some(req) = self.stopping.take() {
            req.reply(pool, clients, Ok(None));
        }
        if let Some(req) = self.queue.front() {
            if req.msg["op"] == "start"
                && !self.ended
                && !pool.ready(&self.input)
                && !pool.failed(&self.input)
                && req.received.elapsed() < APPLY_TIMEOUT
            {
                return;
            }
            let req = self.queue.pop_front().unwrap();
            self.execute(pool, clients, req);
        } else if let Some(settings) = self.applied
            && !self.subscribed
            && pool.can_start(&self.publisher)
            && pool.ready(&Media)
            && pool.ready(&self.input)
            && !self.disconnected
        {
            self.configure(pool, clients, settings, None);
        }
    }
}
