use crate::{
    channel::{Clients, Request},
    process::{Node::*, Pool},
};
use gate_ipc::{AuditCommand, response};
use serde_json::{Value, json};
use std::{collections::VecDeque, time::Duration};

const MAX_COMMANDS: usize = 128;
const MAX_BYTES: usize = 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(5);

struct Sent {
    id: String,
    command: AuditCommand,
    bytes: usize,
    // A commit can outlive its TCP waiter, including across control restarts.
    waiter: Option<Request>,
}

#[derive(Default)]
pub struct AuditManagement {
    sequence: u64,
    list_version: Option<u64>,
    queue: VecDeque<(Request, usize)>,
    sent: Option<Sent>,
    bytes: usize,
}

fn reject(req: &Request, pool: &Pool, clients: &Clients, error: &str) {
    if req.connected(clients) {
        pool.send(&Control, &response(&req.msg, Some(error)));
    }
}

fn waiting(req: &Request, pool: &Pool, clients: &Clients) -> bool {
    if req.received.elapsed() >= TIMEOUT {
        reject(req, pool, clients, "audit_timeout");
        false
    } else {
        req.connected(clients)
    }
}

impl AuditManagement {
    pub fn enqueue(&mut self, req: Request, pool: &Pool, clients: &Clients) {
        if pool.config.audit.is_none() {
            return reject(&req, pool, clients, "audit_disabled");
        }
        if !pool.ready(&Audit) {
            return reject(&req, pool, clients, "audit_unavailable");
        }
        let bytes = req.msg.to_string().len();
        if self.queue.len() + usize::from(self.sent.is_some()) >= MAX_COMMANDS
            || self.bytes + bytes > MAX_BYTES
        {
            return reject(&req, pool, clients, "busy");
        }
        self.bytes += bytes;
        self.queue.push_back((req, bytes));
    }

    pub fn tick(&mut self, pool: &Pool, clients: &Clients) {
        // Expiring a waiter cannot cancel, repeat, or overtake a sent clear.
        if let Some(sent) = &mut self.sent
            && let Some(req) = &sent.waiter
            && !waiting(req, pool, clients)
        {
            sent.waiter = None;
        }
        self.queue.retain(|(req, bytes)| {
            let keep = waiting(req, pool, clients);
            if !keep {
                self.bytes -= bytes;
            }
            keep
        });
        if self.sent.is_some() {
            return;
        }
        let Some((mut req, bytes)) = self.queue.pop_front() else {
            return;
        };
        let Ok(command) = serde_json::from_value::<AuditCommand>(req.msg["audit"].take()) else {
            self.bytes -= bytes;
            return reject(&req, pool, clients, "invalid_request");
        };
        self.sequence += 1;
        let id = self.sequence.to_string();
        let msg = json!({"type":"audit_command","management_id":id,"audit":command});
        if !pool.send(&Audit, &msg) {
            self.bytes -= bytes;
            return reject(&req, pool, clients, "audit_unavailable");
        }
        self.sent = Some(Sent {
            id,
            command,
            bytes,
            waiter: Some(req),
        });
    }

    pub fn restored(&mut self, pool: &mut Pool, version: u64) {
        if self.list_version.is_some_and(|old| version < old) {
            // Only a new audit process can roll back the counter. Restart the
            // filter before resubscribing so no pending ACK or baseline from
            // the old catalog can survive the rollback.
            pool.stop(&Filter);
            self.list_version = Some(version);
        } else {
            self.observe_version(pool, version);
        }
    }

    fn observe_version(&mut self, pool: &Pool, version: u64) {
        if self.list_version.is_some_and(|old| version <= old) {
            return;
        }
        self.list_version = Some(version);
        if pool.ready(&Filter) {
            pool.send(
                &Filter,
                &json!({"type":"audit_changed","list_version":version}),
            );
        }
    }

    pub fn message(&mut self, msg: &Value, pool: &Pool, clients: &Clients) {
        if msg["type"] != "audit_command_result"
            || !self
                .sent
                .as_ref()
                .is_some_and(|s| msg["management_id"] == s.id)
        {
            return;
        }
        let sent = self.sent.take().unwrap();
        self.bytes -= sent.bytes;
        let result = sent.command.public_result(msg);
        if sent.command.changes_list()
            && let Some(version) = result.as_ref().and_then(|r| r["list_version"].as_u64())
        {
            self.observe_version(pool, version);
        }
        if let Some(req) = sent.waiter
            && waiting(&req, pool, clients)
        {
            let Some(Value::Object(fields)) = result else {
                return reject(&req, pool, clients, "invalid_result");
            };
            let mut reply = response(&req.msg, None);
            reply.as_object_mut().unwrap().extend(fields);
            pool.send(&Control, &reply);
        }
    }

    pub fn lost(&mut self, pool: &Pool, clients: &Clients) {
        if let Some(sent) = self.sent.take()
            && let Some(req) = sent.waiter
        {
            reject(&req, pool, clients, "audit_unavailable");
        }
        for (req, _) in self.queue.drain(..) {
            reject(&req, pool, clients, "audit_unavailable");
        }
        self.bytes = 0;
    }
}
