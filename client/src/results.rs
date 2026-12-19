//! The result socket is a one-way feed, independent of control and RTSP.
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    io::Read,
    net::{IpAddr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs},
    sync::{Arc, Mutex, Weak},
    thread,
    time::{Duration, Instant},
};

const MAX_FRAMES: usize = 100;
const MAX_BYTES: usize = 128 * 1024 * 1024;
const MAX_JSON: usize = 3 * 1024 * 1024;
const MAX_PHOTO: usize = MAX_BYTES - MAX_JSON;
const CLOSED: &str = "판정 결과 연결이 끊어졌습니다.";
const INVALID: &str = "판정 결과 또는 WebP 사진 형식이 올바르지 않습니다.";

struct Frame {
    summary: Value,
    record: Vec<u8>,
    photo: Vec<u8>,
}

impl Frame {
    fn len(&self) -> usize {
        self.record.len() + self.photo.len()
    }
}

// gate-storage writes a single lossless VP8L chunk. Check its envelope and
// dimensions against the record before giving the WebView the encoded bytes.
fn valid_photo(bytes: &[u8], image: &Value) -> bool {
    if bytes.len() < 26
        || &bytes[..4] != b"RIFF"
        || &bytes[8..16] != b"WEBPVP8L"
        || bytes[20] != 0x2f
    {
        return false;
    }
    let field = |i| u32::from_le_bytes(bytes[i..i + 4].try_into().unwrap());
    let chunk = field(16);
    let bits = field(21);
    let width = (bits & 16383) + 1;
    let height = ((bits >> 14) & 16383) + 1;
    field(4) == bytes.len() as u32 - 8
        && chunk.checked_add(chunk & 1) == Some(bytes.len() as u32 - 20)
        && bits >> 29 == 0
        && width * height * 3 <= 64 * 1024 * 1024
        && image["width"] == width
        && image["height"] == height
}

fn summary(id: u64, record: &Value) -> Option<Value> {
    let identifier = |v: &Value| {
        v.as_str()
            .is_some_and(|s| s.len() <= 64 && !s.trim().is_empty())
    };
    let results = record["results"].as_array()?;
    if !(1..=32).contains(&results.len())
        || !["source_id", "session_id", "received_at", "saved_at"]
            .iter()
            .all(|&k| identifier(&record[k]))
        || !matches!(
            record["image"]["face_status"].as_str()?,
            "blurred" | "no_face" | "fallback"
        )
    {
        return None;
    }
    let (mut pass, mut fail, mut unknown) = (0, 0, 0);
    for decision in results {
        if !identifier(&decision["audit_id"])
            || !identifier(&decision["request_id"])
            || !decision["revision"].is_u64()
            || decision["status"] != "ok"
            || decision["reason"].as_str()?.trim().is_empty()
        {
            return None;
        }
        match decision["verdict"].as_str()? {
            "pass" => pass += 1,
            "fail" => fail += 1,
            "unknown" => unknown += 1,
            _ => return None,
        }
    }
    Some(json!({
        "id": id, "source_id": record["source_id"], "frame_id": record["frame_id"].as_u64()?,
        "received_at": record["received_at"], "pass": pass, "fail": fail, "unknown": unknown
    }))
}

fn read_frame(stream: &mut TcpStream, id: u64) -> Result<Frame, &'static str> {
    // Silence between frames is normal. Once a header starts, bound the
    // entire transfer, including short reads and stalled partial records.
    let mut header = [0; 8];
    stream
        .set_read_timeout(None)
        .and_then(|_| stream.read_exact(&mut header[..1]))
        .map_err(|_| CLOSED)?;
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut fill = |mut buf: &mut [u8]| {
        while !buf.is_empty() {
            stream
                .set_read_timeout(Some(deadline.saturating_duration_since(Instant::now())))
                .map_err(|_| CLOSED)?;
            let n = stream.read(buf).map_err(|_| CLOSED)?;
            if n == 0 {
                return Err(CLOSED);
            }
            buf = &mut buf[n..];
        }
        Ok(())
    };
    fill(&mut header[1..])?;
    let j = u32::from_be_bytes(header[..4].try_into().unwrap()) as usize;
    let w = u32::from_be_bytes(header[4..].try_into().unwrap()) as usize;
    if !(1..=MAX_JSON).contains(&j) || !(26..=MAX_PHOTO).contains(&w) {
        return Err("판정 결과 또는 사진 크기가 허용 범위를 벗어났습니다.");
    }
    let mut record = vec![0; j];
    fill(&mut record)?;
    let value = serde_json::from_slice(&record).map_err(|_| INVALID)?;
    let summary = summary(id, &value).ok_or(INVALID)?;
    let mut photo = vec![0; w];
    fill(&mut photo)?;
    if !valid_photo(&photo, &value["image"]) {
        return Err(INVALID);
    }
    Ok(Frame {
        summary,
        record,
        photo,
    })
}

#[derive(Default)]
struct History {
    socket: Option<TcpStream>,
    error: Option<&'static str>,
    frames: VecDeque<Arc<Frame>>,
    bytes: usize,
}

impl History {
    fn push(&mut self, frame: Frame) {
        while self.frames.len() >= MAX_FRAMES || self.bytes + frame.len() > MAX_BYTES {
            self.bytes -= self.frames.pop_back().unwrap().len();
        }
        self.bytes += frame.len();
        self.frames.push_front(Arc::new(frame));
    }
}

impl Drop for History {
    fn drop(&mut self) {
        if let Some(socket) = &self.socket {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }
}

// Match the addresses on which gate-storage accepts result connections.
fn internal(addr: &SocketAddr) -> bool {
    match addr.ip().to_canonical() {
        IpAddr::V4(v) => v.is_private() || v.is_link_local() || v.is_loopback(),
        IpAddr::V6(v) => v.is_unique_local() || v.is_unicast_link_local() || v.is_loopback(),
    }
}

fn receive(host: String, port: u16, history: &Weak<Mutex<History>>) -> Result<(), &'static str> {
    let mut addresses = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|_| "결과 서버 주소를 확인할 수 없습니다.")?
        .filter(internal)
        .take(4);
    let mut stream = addresses
        .find_map(|addr| {
            if history.strong_count() == 0 {
                return None;
            }
            TcpStream::connect_timeout(&addr, Duration::from_secs(3)).ok()
        })
        .ok_or(
            "결과 포트에 연결할 수 없습니다. 내부망 주소와 GATE_RESULT_ADDR 설정을 확인하세요.",
        )?;
    // Do not hold a strong reference during DNS, connect or read. Closing the
    // client session must interrupt even an idle socket without blocking UI.
    if let Some(state) = history.upgrade() {
        state.lock().unwrap().socket = Some(stream.try_clone().map_err(|_| CLOSED)?);
    }
    for id in 1.. {
        if history.strong_count() == 0 {
            break;
        }
        let frame = read_frame(&mut stream, id)?;
        if let Some(state) = history.upgrade() {
            state.lock().unwrap().push(frame);
        }
    }
    Ok(())
}

#[derive(Clone)]
pub struct Results(Arc<Mutex<History>>);

impl Results {
    pub fn start(host: String, port: u16) -> Result<Self, String> {
        if host.trim().is_empty() || host.len() > 253 || port == 0 {
            return Err("결과 서버 주소와 포트를 확인하세요.".into());
        }
        let results = Self(Arc::default());
        let history = Arc::downgrade(&results.0);
        thread::Builder::new()
            .name("results".into())
            .spawn(move || {
                if let Err(error) = receive(host, port, &history)
                    && let Some(state) = history.upgrade()
                {
                    let mut guard = state.lock().unwrap();
                    guard.socket = None;
                    guard.error = Some(error);
                }
            })
            .map_err(|_| "판정 결과 수신을 시작할 수 없습니다.")?;
        Ok(results)
    }

    pub fn list(&self) -> Value {
        let history = self.0.lock().unwrap();
        let state = if history.error.is_some() {
            "error"
        } else if history.socket.is_some() {
            "connected"
        } else {
            "connecting"
        };
        let items: Vec<_> = history.frames.iter().map(|item| &item.summary).collect();
        json!({"state": state, "error": history.error, "items": items})
    }

    fn get(&self, id: u64) -> Result<Arc<Frame>, String> {
        self.0
            .lock()
            .unwrap()
            .frames
            .iter()
            .find(|f| f.summary["id"] == id)
            .cloned()
            .ok_or_else(|| "목록에 없는 판정 결과입니다.".into())
    }

    pub fn detail(&self, id: u64) -> Result<Value, String> {
        serde_json::from_slice(&self.get(id)?.record).map_err(|_| INVALID.into())
    }

    pub fn photo(&self, id: u64) -> Result<Vec<u8>, String> {
        Ok(self.get(id)?.photo.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write, net::TcpListener};

    // A single black pixel encoded as a lossless WebP.
    const PHOTO: &[u8] = b"RIFF\x1a\0\0\0WEBPVP8L\x0e\0\0\0/\0\0\0\0\x07\x10\x11\xfd\x0fDD\xff\x03";

    fn record(number: u64) -> Value {
        json!({
            "source_id": "clip", "session_id": "7350123456789", "frame_id": number,
            "received_at": "2026-12-19T09:15:32.123+09:00", "saved_at": "2026-12-19T00:16:05Z",
            "image": {"width": 1, "height": 1, "face_status": "no_face"},
            "results": [
                {"request_id":"r1", "audit_id":"door", "revision":1, "status":"ok", "verdict":"pass", "reason":"닫힘"},
                {"request_id":"r1-2", "audit_id":"light", "revision":2, "status":"ok", "verdict":"unknown", "reason":"가려짐"}
            ]
        })
    }

    fn connect() -> (Results, TcpStream) {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let results =
            Results::start("127.0.0.1".into(), server.local_addr().unwrap().port()).unwrap();
        let (stream, _) = server.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        (results, stream)
    }

    fn wait_for(results: &Results, state: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let list = results.list();
            if list["state"] == state {
                return list["items"].clone();
            }
            assert!(Instant::now() < deadline, "waiting for {state}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn fragmented_frames_and_partial_disconnect() {
        let (results, mut server) = connect();
        assert_eq!(wait_for(&results, "connected"), json!([]));
        for n in 1..=3 {
            let json = serde_json::to_vec(&record(n)).unwrap();
            server
                .write_all(&(json.len() as u32).to_be_bytes())
                .unwrap();
            server
                .write_all(&(PHOTO.len() as u32).to_be_bytes())
                .unwrap();
            server.write_all(&json).unwrap();
            if n < 3 {
                server.write_all(PHOTO).unwrap();
            }
        }
        drop(server);
        let items = wait_for(&results, "error");
        assert_eq!(items.as_array().unwrap().len(), 2);
        assert_eq!(items[0]["frame_id"], 2);
        assert_eq!(items[0]["pass"], 1);
        assert_eq!(items[0]["fail"], 0);
        assert_eq!(items[0]["unknown"], 1);
        assert_eq!(results.detail(1).unwrap(), record(1));
        assert_eq!(results.photo(2).unwrap(), PHOTO);
        assert!(results.detail(3).is_err());
    }

    #[test]
    fn rejects_invalid_wire_data() {
        for (j, w) in [(0, 1024), (MAX_JSON + 1, 1024), (42, MAX_PHOTO + 1)] {
            let (results, mut server) = connect();
            server.write_all(&(j as u32).to_be_bytes()).unwrap();
            server.write_all(&(w as u32).to_be_bytes()).unwrap();
            assert_eq!(wait_for(&results, "error"), json!([]));
        }
        let mut value = record(1);
        value["results"][0]["verdict"] = json!("invalid");
        assert!(summary(1, &value).is_none());
        assert!(!valid_photo(PHOTO, &json!({"width":2,"height":1})));
        let mut corrupted = PHOTO.to_vec();
        corrupted[16..20].fill(255);
        assert!(!valid_photo(&corrupted, &value["image"]));
    }

    #[test]
    fn idle_read_is_cancelled_on_drop() {
        let (results, mut server) = connect();
        wait_for(&results, "connected");
        drop(results);
        assert_eq!(server.read(&mut [0]).unwrap(), 0);
    }

    #[test]
    fn evicts_oldest_frames_by_count_and_bytes() {
        let mut history = History::default();
        let frame = |n| Frame {
            summary: json!({"id": n}),
            record: vec![0],
            photo: vec![0; 12],
        };
        for n in 0..=MAX_FRAMES {
            history.push(frame(n));
        }
        assert_eq!(history.frames.len(), MAX_FRAMES);
        assert_eq!(history.frames.back().unwrap().summary["id"], 1);
        assert_eq!(history.bytes, MAX_FRAMES * 13);

        // Simulate a full byte budget below the count limit without a 128 MiB fixture.
        history.frames.pop_front();
        history.bytes = MAX_BYTES;
        history.push(frame(200));
        assert_eq!(history.bytes, MAX_BYTES);
        assert_eq!(history.frames.back().unwrap().summary["id"], 2);
    }
}
