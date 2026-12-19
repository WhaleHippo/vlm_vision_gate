mod api;

use api::Client;
use gate_ipc::{Listener, Packet, Socket, response};
use serde_json::Value;
use std::{io, process::ExitCode, thread, time::Duration};
use ureq::Agent;

// There is one audit FIFO and at most one HTTP call in flight. Keep the
// management socket and audit EOF observable even when the model stalls.
struct Session {
    peer: Socket,
    running: Option<(Agent, thread::JoinHandle<Value>)>,
}

impl Session {
    fn step(&mut self, client: &Client) -> io::Result<()> {
        if let Some((_, task)) = self.running.take_if(|(_, task)| task.is_finished()) {
            let reply = task.join().map_err(|_| io::Error::other("worker"))?;
            self.peer.send_msg(&reply)?;
        }
        let Some(packet) = receive(&self.peer)? else {
            return Ok(());
        };
        if packet.msg["type"] != "infer" {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if self.running.is_some() {
            return self.peer.send_msg(&response(&packet.msg, Some("busy")));
        }

        // A fresh agent prevents any connection reuse across requests or
        // sessions. No proxy, redirects, alternate endpoint or retries.
        let agent = Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .timeout_resolve(Some(Duration::from_secs(1)))
            .timeout_connect(Some(Duration::from_secs(1)))
            .build()
            .new_agent();
        let http = agent.clone();
        let client = client.clone();
        let notify = (packet.msg["notify_start"] == true)
            .then(|| self.peer.try_clone())
            .transpose()?;
        let task = thread::Builder::new().spawn(move || client.infer(http, packet, notify))?;
        self.running = Some((agent, task));
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some((agent, task)) = self.running.take() {
            agent.shutdown();
            let _ = task.join();
        }
    }
}

fn receive(socket: &Socket) -> io::Result<Option<Packet>> {
    match socket.recv() {
        Ok(packet) => Ok(Some(packet)),
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) =>
        {
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

fn serve(management: &Socket, listener: Listener, client: Client) -> io::Result<Value> {
    management.set_read_timeout(Some(Duration::from_millis(10)))?;
    let mut session = None;
    loop {
        if let Some(command) = receive(management)? {
            if command.msg["type"] != "shutdown" {
                return Err(io::ErrorKind::InvalidData.into());
            }
            return Ok(response(&command.msg, None));
        }
        if session.is_none() {
            match listener.accept() {
                Ok(peer) => {
                    peer.set_nonblocking(true)?;
                    session = Some(Session {
                        peer,
                        running: None,
                    });
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
                Err(err) => return Err(err),
            }
        }
        if let Err(err) = session.as_mut().unwrap().step(&client) {
            if err.kind() != io::ErrorKind::UnexpectedEof {
                eprintln!("gate-vlm-client ipc={:?}", err.kind());
            }
            session = None;
        }
    }
}

fn configure(msg: &Value) -> Result<(Listener, Client), &'static str> {
    let client = Client::from_env()?;
    let listen = msg["listen"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("listen")?;
    let listener = Listener::bind(listen).map_err(|_| "bind")?;
    listener.set_nonblocking(true).map_err(|_| "listen")?;
    Ok((listener, client))
}

fn run() -> io::Result<ExitCode> {
    let management = Socket::management()?;
    management.set_write_timeout(Some(Duration::from_secs(1)))?;
    let msg = management.recv()?.msg;
    if msg["type"] != "configure" {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let (listener, client) = match configure(&msg) {
        Ok(config) => config,
        Err(field) => {
            eprintln!("gate-vlm-client configuration={field}");
            management.send_msg(&response(&msg, Some("invalid_configuration")))?;
            return Ok(ExitCode::FAILURE);
        }
    };
    management.send_msg(&response(&msg, None))?;
    let stopped = serve(&management, listener, client)?;
    management.send_msg(&stopped)?;
    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    match run() {
        Ok(status) => status,
        Err(error) => {
            eprintln!("gate-vlm-client management={:?}", error.kind());
            ExitCode::FAILURE
        }
    }
}
