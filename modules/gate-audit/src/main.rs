mod catalog;
mod config;
mod queue;
mod spool;
mod worker;

use config::Config;
use gate_ipc::{Listener, Socket, response};
use serde_json::Value;
use std::{
    io,
    sync::OnceLock,
    thread,
    time::{Duration, Instant},
};

fn serve(
    management: &Socket,
    listener: Listener,
    config: &Config,
    queue: &mut queue::Queue,
) -> io::Result<Value> {
    let mut client: Option<Socket> = None;
    loop {
        match management.recv() {
            Ok(p) if p.msg["type"] == "shutdown" => return Ok(response(&p.msg, None)),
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
                    let ack = queue.register(p, config);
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

fn prepare(msg: &Value) -> io::Result<(Config, Listener)> {
    let config = Config::read(serde_json::from_value(msg.clone())?)?;
    let listener = Listener::bind(&config.routes.listen)?;
    listener.set_nonblocking(true)?;
    Ok((config, listener))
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
    let (config, listener) = prepare(&msg).inspect_err(|_| {
        let _ = management.send_msg(&response(&msg, Some("invalid_config")));
    })?;
    let (mut queue, jobs) = queue::channel();
    let stop = OnceLock::new();
    management.set_nonblocking(true)?;
    management.send_msg(&response(&msg, None))?;
    let stopped = thread::scope(|scope| {
        scope.spawn(|| worker::run(&config, jobs, &stop));
        let result = serve(&management, listener, &config, &mut queue);
        let _ = stop.set(Instant::now());
        drop(queue);
        result
    })?;
    management.send_msg(&stopped)
}
