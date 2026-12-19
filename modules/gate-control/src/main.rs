mod command;

use gate_ipc::{MAX_CONTROL_LINE, Socket, response};
use libc::{POLLERR, POLLHUP, POLLIN, POLLNVAL, POLLOUT, POLLRDHUP, pollfd};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    env,
    io::{self, ErrorKind, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    os::fd::AsRawFd,
    time::Duration,
};

struct Client {
    tcp: TcpStream,
    id: String,
    input: Vec<u8>,
    output: Vec<u8>,
    pending: Option<Value>,
}

impl Client {
    fn notify(&self, supervisor: &Socket, event: &str) -> io::Result<()> {
        supervisor.send_msg(&json!({"type":event,"connection_id":self.id}))
    }

    fn events(&self) -> i16 {
        POLLRDHUP
            | if !self.output.is_empty() {
                POLLOUT
            } else if self.pending.is_some() {
                0
            } else {
                POLLIN
            }
    }

    fn answer(&mut self, msg: &Value) {
        self.output = msg.to_string().into_bytes();
        self.output.push(b'\n');
    }

    fn result(&mut self, msg: &Value) {
        if let Some(result) = self
            .pending
            .as_ref()
            .and_then(|req| command::public_result(req, msg))
        {
            self.pending = None;
            self.answer(&result);
        }
    }

    fn transfer(&mut self, events: i16) -> io::Result<bool> {
        if events & (POLLERR | POLLHUP | POLLNVAL) != 0
            || (events & POLLRDHUP != 0 && events & POLLIN == 0)
        {
            return Ok(false);
        }
        if events & POLLOUT != 0 {
            let n = self.tcp.write(&self.output)?;
            self.output.drain(..n);
            return Ok(n > 0);
        }
        if events & POLLIN != 0 {
            let mut buf = [0; 4096];
            let limit = (MAX_CONTROL_LINE - self.input.len()).min(buf.len());
            let n = self.tcp.read(&mut buf[..limit])?;
            self.input.extend_from_slice(&buf[..n]);
            return Ok(n > 0);
        }
        Ok(true)
    }

    fn dispatch(
        &mut self,
        sources: &HashSet<String>,
        counter: &mut u64,
        supervisor: &Socket,
    ) -> io::Result<()> {
        if self.pending.is_some() || !self.output.is_empty() {
            return Ok(());
        }
        if let Some(end) = self.input.iter().position(|&b| b == b'\n') {
            *counter += 1;
            let req = command::parse(&self.input[..end], sources, &self.id, *counter);
            self.input.drain(..=end);
            match req {
                Ok(msg) => {
                    supervisor.send_msg(&msg)?;
                    self.pending = Some(msg);
                }
                Err(msg) => self.answer(&msg),
            }
        } else if self.input.len() == MAX_CONTROL_LINE {
            // Never parse the tail of an overlong command as another request.
            let _ = self
                .tcp
                .write_all(b"{\"ok\":false,\"error\":\"request_too_long\"}\n");
            let _ = self.tcp.shutdown(std::net::Shutdown::Both);
        }
        Ok(())
    }
}

fn watch(socket: &impl AsRawFd, events: i16) -> pollfd {
    pollfd {
        fd: socket.as_raw_fd(),
        events,
        revents: 0,
    }
}

fn main() -> io::Result<()> {
    let supervisor = Socket::management()?;
    supervisor.set_write_timeout(Some(Duration::from_secs(1)))?;
    let config = supervisor.recv()?.msg;
    if config["type"] != "configure" {
        return Err(ErrorKind::InvalidData.into());
    }
    let sources: HashSet<String> = serde_json::from_value(config["sources"].clone())?;
    let addr: SocketAddr = env::var("GATE_CONTROL_ADDR")
        .unwrap_or_else(|_| "127.0.0.1:8555".into())
        .parse()
        .map_err(|_| ErrorKind::InvalidInput)?;
    if !addr.ip().is_loopback() {
        return Err(ErrorKind::InvalidInput.into());
    }
    let listener = TcpListener::bind(addr)?;
    listener.set_nonblocking(true)?;
    supervisor.send_msg(&response(&config, None))?;

    // One event loop observes half-closes even while publication or a TCP write is pending.
    let mut clients: Vec<Client> = Vec::new();
    let mut counter = 0;
    loop {
        let mut fds = vec![watch(&listener, POLLIN), watch(&supervisor, POLLIN)];
        fds.extend(clients.iter().map(|c| watch(&c.tcp, c.events())));
        // SAFETY: fds contains exactly len initialized pollfd records and is not moved during poll.
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, -1) } < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if fds[1].revents != 0 {
            let msg = supervisor.recv()?.msg;
            match msg["type"].as_str() {
                Some("shutdown") => {
                    for client in clients {
                        client.notify(&supervisor, "control_close")?;
                    }
                    return supervisor.send_msg(&response(&msg, None));
                }
                Some("command_result") => {
                    if let Some(client) = clients.iter_mut().find(|c| msg["connection_id"] == c.id)
                    {
                        client.result(&msg);
                    }
                }
                _ => return Err(ErrorKind::InvalidData.into()),
            }
        }
        // Report disconnects before accepting a replacement in the same poll.
        // A FIN may follow unread command bytes. Finish reading that client
        // before counting the new one, even if the line spans several reads.
        let mut closing = false;
        for (i, fd) in fds[2..].iter().enumerate().rev() {
            let client = &mut clients[i];
            match client.transfer(fd.revents) {
                Ok(true) => client.dispatch(&sources, &mut counter, &supervisor)?,
                Err(err)
                    if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
                _ => {
                    clients
                        .swap_remove(i)
                        .notify(&supervisor, "control_close")?;
                    continue;
                }
            }
            closing |= fd.revents & POLLRDHUP != 0;
        }
        if fds[0].revents != 0 && !closing {
            match listener.accept() {
                Ok((tcp, _)) => {
                    tcp.set_nonblocking(true)?;
                    counter += 1;
                    let client = Client {
                        tcp,
                        id: counter.to_string(),
                        input: Vec::new(),
                        output: Vec::new(),
                        pending: None,
                    };
                    client.notify(&supervisor, "control_open")?;
                    clients.push(client);
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        ErrorKind::WouldBlock | ErrorKind::ConnectionAborted
                    ) => {}
                Err(err) => return Err(err),
            }
        }
    }
}
