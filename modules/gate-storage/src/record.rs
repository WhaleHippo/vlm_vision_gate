use crate::photo::ImageInfo;
use gate_ipc::{MAX_AUDITS, MAX_RESULTS_BYTES, Packet, valid_session_id};
use serde::{Deserialize, Serialize};
use time::{OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Decision {
    request_id: String,
    audit_id: String,
    revision: u64,
    #[serde(flatten)]
    answer: Answer,
}

#[derive(Deserialize, Serialize)]
struct Answer {
    status: String,
    verdict: String,
    reason: String,
}

fn id(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

impl Decision {
    fn valid(&self) -> bool {
        id(&self.request_id)
            && self.audit_id.len() <= 64
            && !self.audit_id.trim().is_empty()
            && self.answer.status == "ok"
            && matches!(self.answer.verdict.as_str(), "pass" | "fail" | "unknown")
            && !self.answer.reason.trim().is_empty()
    }

    // Missing positions are failed calls. A later result must keep its own ID.
    fn position(&self, base: &str) -> Option<usize> {
        if self.request_id == base {
            return Some(1);
        }
        let suffix = self.request_id.strip_prefix(base)?.strip_prefix('-')?;
        let index = suffix.parse().ok()?;
        ((2..=MAX_AUDITS).contains(&index) && suffix == index.to_string()).then_some(index)
    }
}

#[derive(Serialize, Deserialize)]
pub struct Frame {
    source_id: String,
    session_id: String,
    frame_id: u64,
    received_at: String,
    results: Vec<Decision>,
}

#[derive(Serialize, Deserialize)]
pub struct Record {
    #[serde(flatten)]
    frame: Frame,
    pub saved_at: String,
    image: ImageInfo,
}

impl Frame {
    pub fn from_packet(packet: &Packet) -> Option<Self> {
        let msg = &packet.msg;
        let base = msg["request_id"].as_str()?;
        if !id(base) {
            return None;
        }
        let ms = msg["received_at_unix_ms"].as_u64()?;
        let received = OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
            .ok()?
            .checked_to_offset(UtcOffset::from_hms(9, 0, 0).ok()?)?;
        let frame = Self {
            source_id: msg["source_id"].as_str()?.into(),
            session_id: msg["session_id"].as_str()?.into(),
            frame_id: msg["frame_id"].as_u64()?,
            received_at: format!(
                "{}T{:02}:{:02}:{:02}.{:03}+09:00",
                received.date(),
                received.hour(),
                received.minute(),
                received.second(),
                received.millisecond()
            ),
            results: serde_json::from_slice(packet.buffers[1].bytes()).ok()?,
        };
        if !frame.valid() {
            return None;
        }
        let mut last = 0;
        for item in &frame.results {
            let index = item.position(base)?;
            if index <= last {
                return None;
            }
            last = index;
        }
        Some(frame)
    }

    fn valid(&self) -> bool {
        id(&self.source_id)
            && valid_session_id(&self.session_id)
            && (1..=MAX_AUDITS).contains(&self.results.len())
            && self.results.iter().enumerate().all(|(i, r)| {
                r.valid()
                    && !self.results[..i]
                        .iter()
                        .any(|p| p.request_id == r.request_id || p.audit_id == r.audit_id)
            })
    }

    pub fn path(&self) -> Option<(String, String)> {
        let t = OffsetDateTime::parse(&self.received_at, &Rfc3339).ok()?;
        if t.offset().whole_seconds() != 9 * 3600 {
            return None;
        }
        let stem = format!(
            "{:02}-{:02}-{:02}.{:03}_{}_{}",
            t.hour(),
            t.minute(),
            t.second(),
            t.millisecond(),
            self.source_id,
            self.frame_id
        );
        Some((t.date().to_string(), stem))
    }

    pub fn encode(
        self,
        image: ImageInfo,
        saved_at: OffsetDateTime,
    ) -> Result<Vec<u8>, &'static str> {
        let record = Record {
            frame: self,
            saved_at: saved_at.format(&Rfc3339).map_err(|_| "time_failed")?,
            image,
        };
        let json = serde_json::to_vec(&record).map_err(|_| "json_failed")?;
        if json.len() > MAX_RESULTS_BYTES {
            return Err("result_too_large");
        }
        Ok(json)
    }
}

impl Record {
    pub fn matches(&self, day: &str, stem: &str) -> bool {
        self.frame.valid()
            && self
                .frame
                .path()
                .is_some_and(|(date, name)| day == date && stem.split('~').next() == Some(&name))
    }
}
