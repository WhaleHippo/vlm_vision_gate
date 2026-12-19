mod catalog;
mod config;
mod queue;
mod spool;
mod worker;

use catalog::Catalog;
use config::Config;
use gate_ipc::{AuditCommand, Listener, Socket, response};
use serde_json::{Value, json};
use std::{
    io,
    sync::OnceLock,
    thread,
    time::{Duration, Instant},
};

fn manage(msg: &Value, catalog: &mut Catalog, queue: &mut queue::Queue) -> io::Result<Value> {
    let command: AuditCommand = serde_json::from_value(msg["audit"].clone())?;
    if let Some(paused) = command.requested_pause() {
        queue.set_paused(paused);
        let mut reply = response(msg, None);
        reply["paused"] = json!(paused);
        return Ok(reply);
    }
    if let AuditCommand::QueueClear {} = command {
        let (count, error) = queue.clear();
        let mut reply = response(msg, error);
        reply["cleared_frames"] = json!(count);
        return Ok(reply);
    }
    Ok(match catalog.execute(command) {
        Ok(list) => {
            let mut reply = response(msg, None);
            reply["list_version"] = json!(list.list_version);
            reply["audits"] = json!(list.audits);
            reply
        }
        Err(code) => response(msg, Some(code)),
    })
}

fn serve(
    management: &Socket,
    listener: Listener,
    config: &Config,
    catalog: &mut Catalog,
    queue: &mut queue::Queue,
    worker: &thread::ScopedJoinHandle<'_, ()>,
) -> io::Result<Value> {
    let mut client: Option<Socket> = None;
    loop {
        if worker.is_finished() {
            return Err(io::Error::other("audit worker exited"));
        }
        match management.recv() {
            Ok(p) if p.msg["type"] == "shutdown" => return Ok(response(&p.msg, None)),
            Ok(p) if p.msg["type"] == "audit_command" => {
                management.send_msg(&manage(&p.msg, catalog, queue)?)?;
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            _ => return Err(io::ErrorKind::UnexpectedEof.into()),
        }
        if client.is_none() {
            match listener.accept() {
                Ok(socket) => {
                    socket.set_nonblocking(true)?;
                    client = Some(socket);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e),
            }
        }
        if let Some(socket) = &client {
            match socket.recv() {
                Ok(p) if p.msg["type"] == "enqueue" => {
                    let ack = queue.register(p, config, catalog.snapshot(), catalog.version());
                    // Loss of the acknowledgement does not undo registration.
                    if socket.send_msg(&ack).is_err() {
                        eprintln!("gate-audit request={} ack_failed", ack["request_id"]);
                        client = None;
                    }
                    continue;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                    client = None;
                    continue;
                }
                _ => {
                    eprintln!("gate-audit invalid_input");
                    client = None;
                    continue;
                }
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn prepare(msg: &Value) -> io::Result<(Config, Catalog, Listener)> {
    let (config, catalog) = Config::read(serde_json::from_value(msg.clone())?)?;
    let listener = Listener::bind(&config.routes.listen)?;
    listener.set_nonblocking(true)?;
    Ok((config, catalog, listener))
}

fn main() -> io::Result<()> {
    let management = Socket::management()?;
    let msg = management.recv()?.msg;
    if msg["type"] != "configure" {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    if msg["cleanup_only"] == true {
        config::prepare_spool().inspect_err(|_| {
            let _ = management.send_msg(&response(&msg, Some("spool_cleanup_failed")));
        })?;
        management.send_msg(&response(&msg, None))?;
        let stop = management.recv()?.msg;
        if stop["type"] != "shutdown" {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        return management.send_msg(&response(&stop, None));
    }
    let (config, mut catalog, listener) = prepare(&msg).inspect_err(|_| {
        let _ = management.send_msg(&response(&msg, Some("invalid_config")));
    })?;
    let (mut queue, jobs) = queue::channel();
    let stop = OnceLock::new();
    management.set_nonblocking(true)?;
    let mut ready = response(&msg, None);
    ready["list_version"] = json!(catalog.version());
    management.send_msg(&ready)?;
    let stopped = thread::scope(|scope| {
        let worker = scope.spawn(|| worker::run(&config, jobs, &stop));
        let result = serve(
            &management,
            listener,
            &config,
            &mut catalog,
            &mut queue,
            &worker,
        );
        let _ = stop.set(Instant::now());
        drop(queue);
        result
    })?;
    management.send_msg(&stopped)
}
