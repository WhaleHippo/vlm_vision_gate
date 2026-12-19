use crate::Control;
use base64::{Engine, engine::general_purpose::STANDARD};
use h264r::AvccConfig;
use std::{
    env,
    io::{self, BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpStream},
    sync::Arc,
    time::{Duration, Instant},
};

pub struct Endpoint {
    addr: SocketAddr,
    basic: String,
}

impl Endpoint {
    pub fn load() -> Result<Self, &'static str> {
        let addr: SocketAddr = env::var("GATE_RTSP_ADDR")
            .unwrap_or_else(|_| "127.0.0.1:8554".into())
            .parse()
            .map_err(|_| "invalid_rtsp_addr")?;
        if !addr.ip().is_loopback() || addr.port() == 0 {
            return Err("invalid_rtsp_addr");
        }
        let user = env::var("GATE_PUBLISH_USER").unwrap_or_default();
        let pass = env::var("GATE_PUBLISH_PASSWORD").unwrap_or_default();
        if user.is_empty() || user.contains(':') || pass.is_empty() {
            return Err("invalid_publish_credentials");
        }
        Ok(Self {
            addr,
            basic: STANDARD.encode(format!("{user}:{pass}")),
        })
    }
}

const TIMEOUT: Duration = Duration::from_millis(300);

pub struct Publisher {
    socket: Arc<TcpStream>,
    next_check: Instant,
    sps: Vec<u8>,
    pps: Vec<u8>,
    rtp: Rtp,
}

impl Publisher {
    pub fn open(
        endpoint: &Endpoint,
        source: &str,
        cfg: AvccConfig,
        control: &Control,
    ) -> io::Result<Self> {
        let url = format!("rtsp://{}/{source}", endpoint.addr);
        let sps = cfg
            .sps_nals
            .into_iter()
            .next()
            .ok_or(io::ErrorKind::InvalidData)?;
        let pps = cfg
            .pps_nals
            .into_iter()
            .next()
            .ok_or(io::ErrorKind::InvalidData)?;
        let sdp = format!(
            "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=gate-stream\r\nt=0 0\r\na=control:*\r\n\
             m=video 0 RTP/AVP 96\r\nc=IN IP4 0.0.0.0\r\na=rtpmap:96 H264/90000\r\n\
             a=fmtp:96 packetization-mode=1;profile-level-id={:02x}{:02x}{:02x};sprop-parameter-sets={},{}\r\n\
             a=control:trackID=0\r\n",
            cfg.profile_idc,
            cfg.profile_compatibility,
            cfg.level_idc,
            STANDARD.encode(&sps),
            STANDARD.encode(&pps)
        );
        let socket = Arc::new(TcpStream::connect_timeout(&endpoint.addr, TIMEOUT)?);
        control.watch_publisher(&socket)?;
        socket.set_nodelay(true)?;
        socket.set_read_timeout(Some(TIMEOUT))?;
        socket.set_write_timeout(Some(TIMEOUT))?;
        let mut reader = BufReader::new(&*socket);
        let mut request = |seq: u32, method: &str, target: &str, headers: &str, body: &str| {
            write!(
                &*socket,
                "{method} {target} RTSP/1.0\r\nCSeq: {seq}\r\nUser-Agent: gate-stream\r\nAuthorization: Basic {}\r\n{headers}\r\n{body}",
                endpoint.basic
            )?;
            reply(&mut reader, seq)
        };
        let headers = format!(
            "Content-Type: application/sdp\r\nContent-Length: {}\r\n",
            sdp.len()
        );
        request(1, "ANNOUNCE", &url, &headers, &sdp)?;
        let session = request(
            2,
            "SETUP",
            &format!("{url}/trackID=0"),
            "Transport: RTP/AVP/TCP;unicast;interleaved=0-1;mode=record\r\n",
            "",
        )?
        .ok_or(io::ErrorKind::InvalidData)?;
        request(3, "RECORD", &url, &format!("Session: {session}\r\n"), "")?;
        socket.set_read_timeout(Some(Duration::from_millis(1)))?;
        Ok(Self {
            socket,
            next_check: Instant::now(),
            sps,
            pps,
            rtp: Rtp::new(),
        })
    }

    // Drain receiver reports and notice a closed publisher even during an input pause.
    pub fn check(&mut self) -> io::Result<()> {
        if Instant::now() >= self.next_check {
            self.next_check = Instant::now() + Duration::from_millis(200);
            match (&*self.socket).read(&mut [0; 4096]) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Err(e)
                    if !matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    return Err(e);
                }
                _ => {}
            }
        }
        Ok(())
    }

    pub fn send(&mut self, packet: h264r::Packet) -> io::Result<()> {
        let timestamp = self.rtp.origin.wrapping_add(packet.pts as u32);
        let mut bytes = Vec::with_capacity(packet.data.len() + 512);
        if packet.is_keyframe {
            self.rtp.nal(&mut bytes, timestamp, &self.sps, false);
            self.rtp.nal(&mut bytes, timestamp, &self.pps, false);
        }
        // h264r's AVCC packets have four-byte big endian NAL lengths.
        let mut data = packet.data.as_slice();
        while !data.is_empty() {
            let (size, remaining) = data
                .split_first_chunk::<4>()
                .ok_or(io::ErrorKind::InvalidData)?;
            let (nal, rest) = remaining
                .split_at_checked(u32::from_be_bytes(*size) as usize)
                .filter(|(nal, _)| !nal.is_empty())
                .ok_or(io::ErrorKind::InvalidData)?;
            self.rtp.nal(&mut bytes, timestamp, nal, rest.is_empty());
            data = rest;
        }
        (&*self.socket).write_all(&bytes)
    }
}

// ANNOUNCE, SETUP and RECORD have no response body on MediaMTX.
fn reply(reader: &mut impl BufRead, seq: u32) -> io::Result<Option<String>> {
    let mut data = reader.take(8192);
    let mut line = String::new();
    data.read_line(&mut line)?;
    if line
        .split_ascii_whitespace()
        .take(2)
        .ne(["RTSP/1.0", "200"])
    {
        return Err(io::ErrorKind::ConnectionRefused.into());
    }
    let mut session = None;
    let mut cseq = None;
    let mut interleaved = false;
    loop {
        line.clear();
        data.read_line(&mut line)?;
        if line == "\r\n" {
            break;
        }
        let (name, value) = line.split_once(':').ok_or(io::ErrorKind::InvalidData)?;
        let value = value.trim();
        match name.to_ascii_lowercase().as_str() {
            "cseq" => cseq = value.parse::<u32>().ok(),
            "session" => {
                let id = value.split(';').next().unwrap_or_default();
                if id.is_empty() || id.bytes().any(|b| !b.is_ascii_graphic()) {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                session = Some(id.to_owned());
            }
            "transport" => {
                let lower = value.to_ascii_lowercase();
                interleaved = lower.starts_with("rtp/avp/tcp;")
                    && lower.split(';').any(|s| s.trim() == "interleaved=0-1");
            }
            "content-length" if value != "0" => return Err(io::ErrorKind::InvalidData.into()),
            _ => {}
        }
    }
    if cseq != Some(seq) || (seq == 2 && !interleaved) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(session)
}

struct Rtp {
    seq: u16,
    origin: u32,
    ssrc: u32,
}

impl Rtp {
    fn new() -> Self {
        let seed = gate_ipc::monotonic_ns().wrapping_mul(0x9e3779b97f4a7c15);
        Self {
            seq: (seed >> 16) as u16,
            origin: (seed >> 32) as u32,
            ssrc: seed as u32,
        }
    }

    // RFC 6184 non-interleaved mode. Marker is set only at the end of the access unit.
    fn nal(&mut self, out: &mut Vec<u8>, ts: u32, nal: &[u8], marker: bool) {
        const PAYLOAD: usize = 1200;
        let fragmented = nal.len() > PAYLOAD;
        let mut data = if fragmented { &nal[1..] } else { nal };
        let mut first = true;
        while !data.is_empty() {
            let header = if fragmented { 2 } else { 0 };
            let n = data.len().min(PAYLOAD - header);
            let last = n == data.len();
            out.extend_from_slice(&[b'$', 0]);
            out.extend_from_slice(&((12 + header + n) as u16).to_be_bytes());
            out.extend_from_slice(&[0x80, 96 | if marker && last { 0x80 } else { 0 }]);
            out.extend_from_slice(&self.seq.to_be_bytes());
            out.extend_from_slice(&ts.to_be_bytes());
            out.extend_from_slice(&self.ssrc.to_be_bytes());
            if fragmented {
                let flags = (u8::from(first) << 7) | (u8::from(last) << 6);
                out.extend_from_slice(&[(nal[0] & 0xe0) | 28, (nal[0] & 31) | flags]);
            }
            out.extend_from_slice(&data[..n]);
            data = &data[n..];
            first = false;
            self.seq = self.seq.wrapping_add(1);
        }
    }
}
