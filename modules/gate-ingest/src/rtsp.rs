use crate::{
    Input, InputResult,
    h264::{MAX_UNIT, Video},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpStream, ToSocketAddrs},
    time::{Duration, Instant},
};

const MAX_TEXT: u64 = 64 << 10;

struct Client {
    io: BufReader<TcpStream>,
    uri: String,
    headers: String,
    cseq: u32,
}

fn header<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    text.lines()
        .filter_map(|line| line.split_once(':'))
        .find_map(|(key, value)| key.eq_ignore_ascii_case(name).then_some(value.trim()))
}

impl Client {
    fn connect(endpoint: &str) -> InputResult<Self> {
        let url = endpoint.strip_prefix("rtsp://").ok_or("rtsp_url")?;
        let (net, path) = url.split_once('/').unwrap_or((url, ""));
        let (auth, authority) = net.rsplit_once('@').unwrap_or(("", net));
        if authority.is_empty() || endpoint.contains(char::is_whitespace) {
            return Err("rtsp_url");
        }
        let mut host = authority.to_string();
        if !host.contains(':') || host.ends_with(']') {
            host.push_str(":554");
        }
        let timeout = Duration::from_secs(5);
        let tcp = host
            .to_socket_addrs()
            .map_err(|_| "rtsp_address")?
            .find_map(|addr| TcpStream::connect_timeout(&addr, timeout).ok())
            .ok_or("rtsp_connect")?;
        tcp.set_read_timeout(Some(timeout))
            .map_err(|_| "rtsp_timeout")?;
        tcp.set_write_timeout(Some(timeout))
            .map_err(|_| "rtsp_timeout")?;
        let mut headers = String::new();
        if !auth.is_empty() {
            headers = format!("Authorization: Basic {}\r\n", STANDARD.encode(auth));
        }
        Ok(Self {
            io: BufReader::new(tcp),
            uri: format!("rtsp://{authority}/{path}"),
            headers,
            cseq: 0,
        })
    }

    fn request(&mut self, method: &str, target: Option<&str>, extra: &str) -> InputResult {
        self.cseq += 1;
        let uri = target.unwrap_or(&self.uri);
        if uri.contains(char::is_whitespace) {
            return Err("rtsp_url");
        }
        let text = format!(
            "{method} {uri} RTSP/1.0\r\nCSeq: {}\r\n{}{}\r\n",
            self.cseq, self.headers, extra
        );
        self.io
            .get_mut()
            .write_all(text.as_bytes())
            .map_err(|_| "rtsp_write")
    }

    fn reply(&mut self) -> InputResult<(String, String)> {
        let mut headers = String::new();
        loop {
            let left = MAX_TEXT - headers.len() as u64;
            let n = (&mut self.io)
                .take(left)
                .read_line(&mut headers)
                .map_err(|_| "rtsp_read")?;
            if n == 0 {
                return Err("rtsp_headers");
            }
            if headers.ends_with("\r\n\r\n") {
                break;
            }
        }
        if headers.split_whitespace().nth(1) != Some("200")
            || header(&headers, "CSeq").and_then(|v| v.parse::<u32>().ok()) != Some(self.cseq)
        {
            return Err("rtsp_reply");
        }
        let size = header(&headers, "Content-Length")
            .unwrap_or("0")
            .parse::<usize>()
            .ok()
            .filter(|&n| n <= MAX_TEXT as usize)
            .ok_or("rtsp_size")?;
        let mut body = vec![0; size];
        self.io.read_exact(&mut body).map_err(|_| "rtsp_body")?;
        Ok((headers, String::from_utf8(body).map_err(|_| "rtsp_body")?))
    }
}

fn describe(sdp: &str, base: &str, video: &mut Video) -> InputResult<(String, u8)> {
    for section in sdp
        .split("\nm=")
        .skip(1)
        .filter(|s| s.starts_with("video "))
    {
        let Some(payload) = section.lines().find_map(|line| {
            let (pt, fmt) = line.strip_prefix("a=rtpmap:")?.split_once(' ')?;
            fmt.trim()
                .eq_ignore_ascii_case("H264/90000")
                .then(|| pt.parse::<u8>().ok())?
        }) else {
            continue;
        };
        let control = section
            .lines()
            .find_map(|l| l.strip_prefix("a=control:"))
            .ok_or("rtsp_control")?;
        let target = if control.starts_with("rtsp://") {
            control.to_string()
        } else if control.starts_with('/') {
            let authority = base
                .strip_prefix("rtsp://")
                .ok_or("rtsp_base")?
                .split('/')
                .next()
                .ok_or("rtsp_base")?;
            format!("rtsp://{authority}{control}")
        } else {
            format!("{}/{control}", base.trim_end_matches('/'))
        };
        let fmtp = format!("a=fmtp:{payload} ");
        if let Some(params) = section.lines().find_map(|l| l.strip_prefix(&fmtp)) {
            for param in params.split(';').map(str::trim) {
                if let Some(sets) = param.strip_prefix("sprop-parameter-sets=") {
                    for part in sets.split(',') {
                        video.parameter(&STANDARD.decode(part).map_err(|_| "rtsp_parameter")?)?;
                    }
                }
            }
        }
        return Ok((target, payload));
    }
    Err("rtsp_missing_avc")
}

#[derive(Default)]
struct Rtp {
    seq: Option<u16>,
    ssrc: Option<[u8; 4]>,
    previous: Option<u32>,
    ticks: i64,
    fragment: Option<usize>,
    unit: Vec<u8>,
}

impl Rtp {
    fn append(&mut self, nal: &[u8]) -> InputResult {
        if nal.is_empty() || self.unit.len() + 4 + nal.len() > MAX_UNIT {
            return Err("rtp_nal");
        }
        self.unit.extend((nal.len() as u32).to_be_bytes());
        self.unit.extend_from_slice(nal);
        Ok(())
    }

    // RFC 6184 non-interleaved packetization (single NAL, STAP-A, FU-A).
    fn packet(&mut self, packet: &[u8], payload: u8) -> InputResult<Option<i64>> {
        if packet.len() < 12 || packet[0] >> 6 != 2 || packet[1] & 127 != payload {
            return Err("rtp_header");
        }
        let seq = u16::from_be_bytes([packet[2], packet[3]]);
        if self
            .seq
            .replace(seq)
            .is_some_and(|prev| prev.wrapping_add(1) != seq)
        {
            return Err("rtp_loss");
        }
        self.ssrc = Some(packet[8..12].try_into().unwrap());
        let timestamp = u32::from_be_bytes(packet[4..8].try_into().unwrap());
        if let Some(prev) = self.previous.replace(timestamp) {
            if prev != timestamp && !self.unit.is_empty() {
                return Err("rtp_missing_marker");
            }
            self.ticks += i64::from(timestamp.wrapping_sub(prev) as i32);
        }
        let mut offset = 12 + 4 * (packet[0] & 15) as usize;
        if packet[0] & 16 != 0 {
            let len = packet.get(offset + 2..offset + 4).ok_or("rtp_extension")?;
            offset += 4 + 4 * u16::from_be_bytes([len[0], len[1]]) as usize;
        }
        let padding = if packet[0] & 32 != 0 {
            packet[packet.len() - 1] as usize
        } else {
            0
        };
        let end = packet.len().checked_sub(padding).ok_or("rtp_padding")?;
        let data = packet
            .get(offset..end)
            .filter(|d| !d.is_empty())
            .ok_or("rtp_short")?;
        if self.fragment.is_some() && data[0] & 31 != 28 {
            return Err("rtp_fragment");
        }
        match data[0] & 31 {
            1..=23 => self.append(data)?,
            24 => {
                let mut rest = &data[1..];
                while !rest.is_empty() {
                    if rest.len() < 2 {
                        return Err("rtp_aggregate");
                    }
                    let len = u16::from_be_bytes([rest[0], rest[1]]) as usize;
                    self.append(rest.get(2..len + 2).ok_or("rtp_aggregate")?)?;
                    rest = &rest[len + 2..];
                }
            }
            28 if data.len() >= 3 => {
                if data[1] & 128 != 0 {
                    if self.fragment.is_some() {
                        return Err("rtp_fragment");
                    }
                    self.fragment = Some(self.unit.len());
                    self.append(&[(data[0] & 224) | (data[1] & 31)])?;
                }
                let start = self.fragment.ok_or("rtp_fragment")?;
                if self.unit.len() + data.len() - 2 > MAX_UNIT {
                    return Err("rtp_unit_size");
                }
                self.unit.extend_from_slice(&data[2..]);
                if data[1] & 64 != 0 {
                    let n = (self.unit.len() - start - 4) as u32;
                    self.unit[start..start + 4].copy_from_slice(&n.to_be_bytes());
                    self.fragment = None;
                }
            }
            _ => return Err("rtp_mode"),
        }
        if packet[1] & 128 == 0 {
            return Ok(None);
        }
        if self.fragment.is_some() {
            return Err("rtp_fragment");
        }
        Ok(Some(
            (i128::from(self.ticks) * 1_000_000_000 / 90_000) as i64,
        ))
    }
}

// RFC 3550 §6.6. Only a BYE listing the video SSRC ends playback. Check
// the complete compound packet before accepting a match.
fn bye(mut data: &[u8], ssrc: [u8; 4]) -> bool {
    let mut matched = false;
    while !data.is_empty() {
        if data.len() < 4 || data[0] >> 6 != 2 {
            return false;
        }
        let size = 4 * (1 + u16::from_be_bytes([data[2], data[3]]) as usize);
        if size > data.len() {
            return false;
        }
        let mut body = &data[4..size];
        if data[0] & 32 != 0 {
            let pad = data[size - 1] as usize;
            if size != data.len() || pad == 0 || !pad.is_multiple_of(4) || pad > body.len() {
                return false;
            }
            body = &body[..body.len() - pad];
        }
        if data[1] == 203 {
            let count = (data[0] & 31) as usize;
            let Some((sources, reason)) = body.split_at_checked(4 * count) else {
                return false;
            };
            if let Some(&length) = reason.first() {
                let end = 1 + length as usize;
                if end.next_multiple_of(4) != reason.len() || reason[end..].iter().any(|&b| b != 0)
                {
                    return false;
                }
            }
            matched |= sources.chunks_exact(4).any(|id| id == ssrc);
        }
        data = &data[size..];
    }
    matched
}

pub fn play(endpoint: &str, input: &mut Input) -> InputResult {
    let mut client = Client::connect(endpoint)?;
    let mut video = Video::new(false);
    client.request("DESCRIBE", None, "Accept: application/sdp\r\n")?;
    let (headers, sdp) = client.reply()?;
    let base = header(&headers, "Content-Base").unwrap_or(&client.uri);
    let (track, payload) = describe(&sdp, base, &mut video)?;
    client.request(
        "SETUP",
        Some(&track),
        "Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n",
    )?;
    let (headers, _) = client.reply()?;
    let transport = header(&headers, "Transport").ok_or("rtsp_transport")?;
    if !transport.contains("RTP/AVP/TCP") || !transport.contains("interleaved=0-1") {
        return Err("rtsp_transport");
    }
    let session = header(&headers, "Session").ok_or("rtsp_session")?;
    let mut params = session.split(';');
    let id = params
        .next()
        .filter(|v| !v.is_empty() && !v.contains(char::is_whitespace))
        .ok_or("rtsp_session")?;
    let timeout = params
        .find_map(|v| v.trim().strip_prefix("timeout=")?.parse::<u64>().ok())
        .unwrap_or(60);
    client.headers.push_str(&format!("Session: {id}\r\n"));
    client.request("PLAY", None, "")?;
    client.reply()?;
    let mut keepalive = Instant::now();
    let mut rtp = Rtp::default();
    loop {
        input.routes.running()?;
        if keepalive.elapsed() >= Duration::from_secs((timeout / 2).clamp(1, 30)) {
            client.request("OPTIONS", None, "")?;
            keepalive = Instant::now();
        }
        let first = client
            .io
            .fill_buf()
            .map_err(|_| "rtsp_read")?
            .first()
            .ok_or("rtsp_disconnect")?;
        if *first != b'$' {
            client.reply()?;
            continue;
        }
        let mut prefix = [0u8; 4];
        client
            .io
            .read_exact(&mut prefix)
            .map_err(|_| "rtsp_prefix")?;
        let mut data = vec![0; u16::from_be_bytes([prefix[2], prefix[3]]) as usize];
        client.io.read_exact(&mut data).map_err(|_| "rtsp_data")?;
        match prefix[1] {
            0 => {
                if let Some(pts) = rtp.packet(&data, payload)? {
                    video.picture(input, &rtp.unit, 4, pts)?;
                    rtp.unit.clear();
                }
            }
            1 if rtp.ssrc.is_some_and(|ssrc| bye(&data, ssrc)) => return video.drain(input, 0),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bye_matches_only_declared_sources_in_well_formed_rtcp() {
        let ssrc = [0, 0, 0, 1];
        let compound = [
            128, 201, 0, 1, 0, 0, 0, 2, // receiver report
            162, 203, 0, 4, 0, 0, 0, 2, 0, 0, 0, 1, // BYE for sources 2 and 1
            2, b'o', b'k', 0, 0, 0, 0, 4, // reason and RTCP padding
        ];
        assert!(bye(&compound, ssrc));
        assert!(!bye(&compound, [0, 0, 0, 3]));
        for invalid in [
            &[128, 203, 0, 0][..],                     // no source
            &[129, 203, 0, 2, 0, 0, 0, 1],             // truncated packet
            &[130, 203, 0, 1, 0, 0, 0, 1],             // missing second source
            &[161, 203, 0, 1, 0, 0, 0, 1],             // bad padding
            &[129, 203, 0, 2, 0, 0, 0, 1, 4, 1, 2, 3], // truncated reason
            &[129, 203, 0, 1, 0, 0, 0, 1, 0],          // trailing fragment
        ] {
            assert!(!bye(invalid, ssrc));
        }
    }

    #[test]
    fn rtp_wrap_extension_padding_and_aggregation() {
        let mut rtp = Rtp::default();
        let mut packet = vec![0xb1, 0xe0, 0xff, 0xff];
        packet.extend((u32::MAX - 44999).to_be_bytes());
        packet.extend([0; 8]); // SSRC and CSRC
        packet.extend([0, 1, 0, 1, 2, 3, 4, 5]); // header extension
        packet.extend([24, 0, 2, 0x67, 1, 0, 2, 0x68, 2, 0, 2]);
        assert_eq!(rtp.packet(&packet, 96).unwrap(), Some(0));
        assert_eq!(rtp.unit, [0, 0, 0, 2, 0x67, 1, 0, 0, 0, 2, 0x68, 2]);
        rtp.unit.clear();
        let mut next = vec![0x80, 0xe0, 0, 0];
        next.extend(45000u32.to_be_bytes());
        next.extend([0, 0, 0, 0, 0x65, 3]);
        assert_eq!(rtp.packet(&next, 96).unwrap(), Some(1_000_000_000));
        assert_eq!(rtp.unit, [0, 0, 0, 2, 0x65, 3]);
        assert_eq!(rtp.packet(&next, 96), Err("rtp_loss"));
    }
    #[test]
    fn malformed_rtp_never_becomes_a_picture() {
        for part in [&[24, 0, 3, 0][..], &[28, 0x41, 1], &[28, 0x81, 1], &[0xff]] {
            let mut pkt = vec![0x80, 0xe0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0];
            pkt.extend_from_slice(part);
            assert!(Rtp::default().packet(&pkt, 96).is_err());
        }
    }
}
