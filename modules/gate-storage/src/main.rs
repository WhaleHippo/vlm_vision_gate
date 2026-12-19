mod archive;
mod delivery;
mod photo;
mod record;
mod retention;

use archive::Archive;
use delivery::Delivery;
use gate_ipc::{Listener, MAX_WEBP_DIMENSION, Packet, Socket, response};
use record::Frame;
use serde_json::Value;
use std::{
    io,
    process::ExitCode,
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};

const MAX_COUNT: usize = 8;
const MAX_BYTES: usize = 128 * 1024 * 1024;

struct Job {
    packet: Packet,
    socket: Socket,
    size: usize,
}

#[derive(Default)]
struct Load {
    count: usize,
    bytes: usize,
}

fn reply(socket: &Socket, request: &Value, error: Option<&str>) {
    if let Some(reason) = error {
        eprintln!(
            "gate-storage request_id={} error={reason}",
            request["request_id"]
        );
    }
    if socket.send_msg(&response(request, error)).is_err() {
        eprintln!(
            "gate-storage request_id={} reply_failed",
            request["request_id"]
        );
    }
}

fn accept(socket: Socket, queue: &SyncSender<Job>, load: &Mutex<Load>) -> io::Result<()> {
    socket.set_read_timeout(Some(Duration::from_millis(100)))?;
    socket.set_write_timeout(Some(Duration::from_millis(100)))?;
    let packet = socket.recv()?;
    if packet.msg["type"] != "store" {
        return Err(io::ErrorKind::InvalidData.into());
    }
    if ["width", "height"]
        .iter()
        .any(|key| packet.msg[*key].as_u64().unwrap() > u64::from(MAX_WEBP_DIMENSION))
    {
        reply(&socket, &packet.msg, Some("webp_dimension_exceeded"));
        return Ok(());
    }
    let size = packet
        .buffers
        .iter()
        .map(|b| b.bytes().len())
        .sum::<usize>();
    let mut load = load.lock().unwrap();
    if load.count >= MAX_COUNT || size > MAX_BYTES - load.bytes {
        drop(load);
        reply(&socket, &packet.msg, Some("storage_queue_full"));
        return Ok(());
    }
    queue
        .try_send(Job {
            packet,
            socket,
            size,
        })
        .map_err(|_| io::ErrorKind::BrokenPipe)?;
    load.count += 1;
    load.bytes += size;
    Ok(())
}

fn writer(
    archive: Arc<Archive>,
    delivery: Delivery,
    detector: String,
    queue: Receiver<Job>,
    load: Arc<Mutex<Load>>,
) {
    for Job {
        packet,
        socket,
        size,
    } in queue
    {
        let started = Instant::now();
        let result = (|| {
            let frame = Frame::from_packet(&packet).ok_or("invalid_result")?;
            let root = archive.root().map_err(|_| "mount_unavailable")?;
            let photo = photo::encode(&packet, &detector)?;
            archive.save(&root, frame, photo, &delivery)
        })();
        drop(packet.buffers);
        {
            let mut load = load.lock().unwrap();
            load.count -= 1;
            load.bytes -= size;
        }
        if result.is_ok() {
            eprintln!(
                "gate-storage source={} session={} frame={} request_id={} saved_ms={}",
                packet.msg["source_id"],
                packet.msg["session_id"],
                packet.msg["frame_id"],
                packet.msg["request_id"],
                started.elapsed().as_millis()
            );
        }
        reply(&socket, &packet.msg, result.err());
    }
}

fn run() -> io::Result<()> {
    let management = Socket::management()?;
    let config = management.recv()?.msg;
    if config["type"] != "configure" {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let (Some(listen), Some(detector)) =
        (config["listen"].as_str(), config["yunet_socket"].as_str())
    else {
        return management.send_msg(&response(&config, Some("invalid_config")));
    };
    let Ok(listener) = Listener::bind(listen) else {
        return management.send_msg(&response(&config, Some("bind_failed")));
    };
    listener.set_nonblocking(true)?;
    let archive = Arc::new(Archive::from_env());
    let delivery = Delivery::start();
    let (queue, incoming) = mpsc::sync_channel(MAX_COUNT);
    let (stop, stopped) = mpsc::channel();
    let load = Arc::new(Mutex::new(Load::default()));
    let cleaner = thread::spawn({
        let archive = Arc::clone(&archive);
        move || retention::run(archive, stopped)
    });
    let worker = thread::spawn({
        let detector = detector.to_owned();
        let load = Arc::clone(&load);
        move || writer(archive, delivery, detector, incoming, load)
    });

    management.set_write_timeout(Some(Duration::from_secs(1)))?;
    management.send_msg(&response(&config, None))?;
    management.set_read_timeout(Some(Duration::from_millis(10)))?;
    let shutdown = loop {
        match management.recv() {
            Ok(packet) if packet.msg["type"] == "shutdown" => break Some(packet.msg),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => (),
            _ => break None,
        }
        if worker.is_finished() || cleaner.is_finished() {
            return Err(io::Error::other("storage worker exited"));
        }
        match listener.accept() {
            Ok(socket) => {
                if let Err(e) = accept(socket, &queue, &load) {
                    eprintln!("gate-storage packet_failed kind={:?}", e.kind());
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => (),
            Err(e) => return Err(e),
        }
    };
    let deadline = Instant::now() + Duration::from_secs(2);
    // A final store sent during audit's grace period may still be in the
    // listen backlog when shutdown arrives on the management socket.
    if shutdown.is_some() {
        for _ in 0..MAX_COUNT {
            let Ok(socket) = listener.accept() else { break };
            if let Err(e) = accept(socket, &queue, &load) {
                eprintln!("gate-storage packet_failed kind={:?}", e.kind());
            }
        }
    }
    drop(listener);
    drop(queue);
    drop(stop);
    while !worker.is_finished() || !cleaner.is_finished() {
        if Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        thread::sleep(Duration::from_millis(5));
    }
    if let Some(shutdown) = shutdown {
        management.send_msg(&response(&shutdown, None))?;
    }
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("gate-storage stopped kind={:?}", e.kind());
            ExitCode::FAILURE
        }
    }
}
