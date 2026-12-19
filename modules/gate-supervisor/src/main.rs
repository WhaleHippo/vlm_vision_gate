mod audit;
mod channel;
mod config;
mod process;
mod tunnel;

use audit::AuditManagement;
use channel::{Channel, Clients, Request};
use config::Config;
use process::{Event, Node::*, Pool};
use serde_json::{Value, json};
use signal_hook::{
    consts::{SIGINT, SIGTERM},
    flag,
};
use std::{
    collections::BTreeMap,
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};
use tunnel::Tunnels;

struct Supervisor<'a> {
    pool: Pool<'a>,
    clients: Clients,
    tunnels: Tunnels,
    audit: AuditManagement,
    spool_cleaned: bool,
    channels: BTreeMap<String, Channel>,
}

impl<'a> Supervisor<'a> {
    fn new(config: &'a Config) -> io::Result<Self> {
        Ok(Self {
            pool: Pool::new(config),
            clients: Clients::default(),
            audit: AuditManagement::default(),
            spool_cleaned: false,
            tunnels: Tunnels::bind(&config.tunnel)?,
            channels: config
                .sources
                .keys()
                .enumerate()
                .map(|(index, id)| (id.clone(), Channel::new(id, index)))
                .collect(),
        })
    }

    fn cancel_all(&mut self, reason: &str) {
        for channel in self.channels.values_mut() {
            channel.cancel(&mut self.pool, &self.clients, reason);
        }
    }

    fn control(&mut self, msg: Value) {
        let Some(id) = msg["connection_id"].as_str() else {
            return;
        };
        match msg["type"].as_str() {
            Some("control_open") => {
                self.clients.open.insert(id.into());
            }
            Some("control_close")
                if self.clients.open.remove(id)
                    && self.clients.open.is_empty()
                    && self.tunnels.empty() =>
            {
                self.cancel_all("control_closed");
            }
            Some("command") if self.clients.open.contains(id) => {
                let req = Request::new(msg, &self.clients);
                if req.msg.get("audit").is_some() {
                    self.audit.enqueue(req, &self.pool, &self.clients);
                    return;
                }
                let channel = req.msg["source_id"]
                    .as_str()
                    .and_then(|id| self.channels.get_mut(id));
                if let Some(ch) = channel {
                    ch.enqueue(req, &self.pool, &self.clients);
                } else {
                    req.reply(&self.pool, &self.clients, Err("unknown_source"));
                }
            }
            _ => (),
        }
    }

    fn event(&mut self, event: Event) {
        let pool = &mut self.pool;
        match event {
            Event::Message(Control, msg) => self.control(msg),
            Event::AuditReady(version) => self.audit.restored(pool, version),
            Event::Message(Audit, msg) => self.audit.message(&msg, pool, &self.clients),
            Event::Exited(Audit, _) => self.audit.lost(pool, &self.clients),
            Event::Message(Ingest(id), msg) if msg["type"] == "input_state" => {
                self.channels
                    .get_mut(&id)
                    .unwrap()
                    .input_state(pool, &self.clients, &msg);
            }
            Event::Message(Stream(id), msg) if msg["type"] == "stream_state" => {
                self.channels
                    .get_mut(&id)
                    .unwrap()
                    .stream_state(pool, &self.clients, &msg);
            }
            Event::Exited(Control, _) => {
                self.clients.epoch += 1;
                self.clients.open.clear();
                if self.tunnels.empty() {
                    self.cancel_all("control_lost");
                }
            }
            Event::Exited(Ingest(id), _) => {
                self.channels
                    .get_mut(&id)
                    .unwrap()
                    .input_lost(pool, &self.clients);
            }
            Event::Exited(Stream(id), false) => {
                self.channels.get_mut(&id).unwrap().interrupt(
                    pool,
                    &self.clients,
                    "publisher_failed",
                );
            }
            Event::Exited(Yunet, _) => {
                for id in self.channels.keys() {
                    pool.send(&Stream(id.clone()), &json!({"type":"detector_reset"}));
                }
            }
            Event::Exited(Media, _) => {
                for channel in self.channels.values_mut() {
                    channel.interrupt(pool, &self.clients, "media_unavailable");
                }
            }
            _ => (),
        }
    }

    fn reconcile(&mut self) {
        let pool = &mut self.pool;
        self.audit.tick(pool, &self.clients);
        let config = pool.config;
        if pool.can_start(&Control) {
            let ids: Vec<_> = config.sources.keys().collect();
            pool.start(Control, &json!({"type":"configure","sources":ids}));
        }
        if pool.can_start(&Media) {
            pool.start(Media, &Value::Null);
        }
        if pool.can_start(&Yunet) {
            pool.start(
                Yunet,
                &json!({"type":"configure","listen":config.socket("yunet")}),
            );
        }
        if pool.can_start(&Storage) {
            pool.start(
                Storage,
                &json!({"type":"configure","listen":config.socket("storage"),
                "yunet_socket":config.socket("yunet")}),
            );
        }
        if let Some(id) = &config.audit {
            if pool.can_start(&Vlm) {
                pool.start(
                    Vlm,
                    &json!({"type":"configure","listen":config.socket("vlm")}),
                );
            }
            if pool.can_start(&Audit) {
                pool.start(
                    Audit,
                    &json!({"type":"configure","source_id":id,"listen":config.socket("audit"),
                    "vlm_socket":config.socket("vlm"),"storage_socket":config.socket("storage")}),
                );
            }
            if pool.ready(&Vlm) && pool.ready(&Audit) && pool.can_start(&Filter) {
                pool.start(
                    Filter,
                    &json!({"type":"configure","source_id":id,"listen":config.socket("filter"),
                    "audit_socket":config.socket("audit")}),
                );
            }
        } else if !self.spool_cleaned && pool.can_start(&Audit) {
            pool.start(Audit, &json!({"type":"configure","cleanup_only":true}));
        }
        // The last run may have left unblurred frames, even without a
        // current selection. Wait for the initial cleanup before decoding,
        // but keep streaming available if audit configuration fails.
        if !self.spool_cleaned {
            if pool.ready(&Audit) {
                self.spool_cleaned = true;
                if config.audit.is_none() {
                    pool.stop(&Audit);
                }
            } else if !pool.failed(&Audit) {
                return;
            }
        }
        let audit = [Vlm, Audit, Filter];
        let ready = audit.iter().all(|role| pool.ready(role));
        let failed = audit.iter().any(|role| pool.failed(role));
        for channel in self.channels.values_mut() {
            channel.tick(pool, &self.clients, ready, failed);
        }
    }

    fn run(&mut self, stop: &AtomicBool) {
        while !stop.load(Ordering::Relaxed) {
            // A new tunnel cannot mask a pending last-control disconnect.
            // Already registered tunnels still protect the stream, and their
            // own last disconnect cancels even a pending start.
            for event in self.pool.poll() {
                self.event(event);
            }
            if self.tunnels.lost_last() {
                self.cancel_all("tunnel_closed");
            }
            if stop.load(Ordering::Relaxed) {
                break;
            }
            self.reconcile();
            thread::sleep(Duration::from_millis(10));
        }
        self.cancel_all("shutdown");
        self.pool.shutdown();
    }
}

fn main() -> io::Result<()> {
    let stop = Arc::new(AtomicBool::new(false));
    for sig in [SIGTERM, SIGINT] {
        flag::register(sig, Arc::clone(&stop))?;
    }
    let config = Config::load()?;
    Supervisor::new(&config)?.run(&stop);
    Ok(())
}
