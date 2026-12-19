use base64::{Engine, engine::general_purpose::STANDARD};
use gate_ipc::{Buffer, MAX_PACKET, Packet, Socket, response};
use image::{
    ExtendedColorType::Rgb8,
    ImageEncoder,
    codecs::{jpeg::JpegEncoder, png::PngEncoder, webp::WebPEncoder},
};
use serde_json::{Value, json};
use std::{
    env,
    net::IpAddr,
    time::{Duration, Instant},
};
use ureq::{
    Agent,
    http::{HeaderValue, Uri},
};

type Result<T> = std::result::Result<T, &'static str>;

#[derive(Clone, Copy)]
enum Mode {
    Chat,
    Responses,
}

#[derive(Clone, Copy)]
enum Format {
    Jpeg,
    Png,
    WebP,
}

#[derive(Clone)]
pub struct Client {
    endpoint: Uri,
    mode: Mode,
    model: String,
    authorization: Option<HeaderValue>,
    format: Format,
}

fn setting(name: &'static str, default: &str) -> Result<String> {
    match env::var(name) {
        Ok(value) => Ok(value),
        Err(env::VarError::NotPresent) => Ok(default.to_owned()),
        Err(_) => Err(name),
    }
}

// Validate syntax only. DNS resolution belongs to the timed HTTP request,
// so a temporary lookup failure does not prevent the node from starting.
fn valid_host(host: &str) -> bool {
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
        return ip.is_ipv6() == host.starts_with('[') && !ip.is_unspecified() && !ip.is_multicast();
    }
    let name = host.strip_suffix('.').unwrap_or(host);
    name.len() <= 253
        && name.bytes().any(|b| b.is_ascii_alphabetic())
        && name.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

fn endpoint(base: &str, mode: Mode) -> Option<Uri> {
    if base.contains('#') {
        return None;
    }
    let base: Uri = base.parse().ok()?;
    let authority = base.authority()?;
    if base.scheme_str() != Some("http")
        || !matches!(base.path().trim_end_matches('/'), "" | "/v1")
        || base.query().is_some()
        || authority.as_str().contains('@')
        || !valid_host(authority.host())
    {
        return None;
    }
    let suffix = authority.as_str().strip_prefix(authority.host())?;
    if !suffix.is_empty() {
        let port = suffix.strip_prefix(':')?;
        if !port.bytes().all(|b| b.is_ascii_digit()) || port.parse::<u16>().ok()? == 0 {
            return None;
        }
    }
    let path = match mode {
        Mode::Chat => "/v1/chat/completions",
        Mode::Responses => "/v1/responses",
    };
    Uri::builder()
        .scheme("http")
        .authority(authority.clone())
        .path_and_query(path)
        .build()
        .ok()
}

impl Client {
    pub fn from_env() -> Result<Self> {
        let mode = match setting("VLM_API_MODE", "chat_completions")?.as_str() {
            "chat_completions" => Mode::Chat,
            "responses" => Mode::Responses,
            _ => return Err("VLM_API_MODE"),
        };
        let endpoint = endpoint(&setting("VLM_BASE_URL", "")?, mode).ok_or("VLM_BASE_URL")?;
        let model = setting("VLM_MODEL_ID", "")?;
        if model.trim().is_empty() {
            return Err("VLM_MODEL_ID");
        }
        let format = match setting("VLM_IMAGE_FORMAT", "jpeg")?.as_str() {
            "jpeg" => Format::Jpeg,
            "png" => Format::Png,
            "webp" => Format::WebP,
            _ => return Err("VLM_IMAGE_FORMAT"),
        };
        let key = setting("VLM_API_KEY", "")?;
        let authorization = if key.is_empty() {
            None
        } else {
            if !key.bytes().all(|c| c.is_ascii_graphic()) {
                return Err("VLM_API_KEY");
            }
            let mut header =
                HeaderValue::from_str(&format!("Bearer {key}")).map_err(|_| "VLM_API_KEY")?;
            header.set_sensitive(true);
            Some(header)
        };
        Ok(Self {
            endpoint,
            mode,
            model,
            authorization,
            format,
        })
    }

    pub fn infer(&self, agent: Agent, packet: Packet, notify: Option<Socket>) -> Value {
        let start = Instant::now();
        let Packet { msg, buffers } = packet;
        let result = self.call(agent, &msg, buffers, notify);
        let mut reply = response(&msg, result.as_ref().err().copied());
        if let Ok(text) = result {
            reply["text"] = Value::String(text);
            if serde_json::to_vec(&reply).map_or(true, |bytes| bytes.len() > MAX_PACKET) {
                reply = response(&msg, Some("response_too_large"));
            }
        }
        eprintln!(
            "gate-vlm-client source_id={} session_id={} frame_id={} request_id={} elapsed_ms={} result={}",
            msg["source_id"],
            msg["session_id"],
            msg["frame_id"],
            msg["request_id"],
            start.elapsed().as_millis(),
            reply["error"].as_str().unwrap_or("ok")
        );
        reply
    }

    fn call(
        &self,
        agent: Agent,
        msg: &Value,
        buffers: Vec<Buffer>,
        notify: Option<Socket>,
    ) -> Result<String> {
        // The IPC contract verifies the inference FD, RGB8 layout, bounds,
        // non-empty prompt and timeout_seconds supplied by gate-audit.
        let url = self.format.data_url(msg, &buffers[0])?;
        drop(buffers);
        let prompt = &msg["prompt"];
        // Request the exact shape at generation time. The audit node still
        // validates the original answer, including nonblank reasons.
        let format = json!({
            "name": "audit_verdict",
            "strict": true,
            "schema": {
                "type": "object",
                "properties": {
                    "verdict": {"type": "string", "enum": ["pass", "fail", "unknown"]},
                    "reason": {"type": "string"}
                },
                "required": ["verdict", "reason"],
                "additionalProperties": false
            }
        });
        let body = match self.mode {
            Mode::Chat => json!({
                "model": self.model, "stream": false,
                "response_format": {"type": "json_schema", "json_schema": format},
                "messages": [{"role": "user", "content": [
                    {"type": "text", "text": prompt},
                    {"type": "image_url", "image_url": {"url": url}}
                ]}]
            }),
            Mode::Responses => {
                let mut format = format;
                format["type"] = json!("json_schema");
                json!({
                    "model": self.model, "stream": false,
                    "text": {"format": format},
                    "input": [{"role": "user", "content": [
                        {"type": "input_text", "text": prompt},
                        {"type": "input_image", "image_url": url}
                    ]}]
                })
            }
        };
        drop(url);
        let mut request = agent.post(self.endpoint.clone());
        if let Some(auth) = &self.authorization {
            request = request.header("Authorization", auth);
        }
        let timeout =
            Duration::from_secs(msg["timeout_seconds"].as_u64().ok_or("invalid_timeout")?);
        // Notify after encoding. If the caller already cancelled during
        // preparation, do not start an orphaned HTTP request.
        if let Some(peer) = notify {
            peer.send_msg(&json!({"type":"infer_started","request_id":msg["request_id"]}))
                .map_err(|_| "start_notify_failed")?;
        }
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or("invalid_timeout")?;
        let mut reply = request
            .config()
            .timeout_global(Some(timeout))
            .build()
            .send_json(body)
            .map_err(http_error)?;
        if !reply.status().is_success() {
            return Err("http_status");
        }
        let envelope = reply
            .body_mut()
            .with_config()
            .limit(1024 * 1024)
            .read_to_vec()
            .map_err(http_error)?;
        self.mode.decode(&envelope, deadline, Instant::now())
    }
}

fn http_error(err: ureq::Error) -> &'static str {
    match err {
        ureq::Error::Timeout(_) => "timeout",
        ureq::Error::StatusCode(401 | 403) => "authentication",
        ureq::Error::StatusCode(_) => "http_status",
        ureq::Error::BodyExceedsLimit(_) => "response_too_large",
        _ => "http_error",
    }
}

impl Format {
    fn data_url(self, msg: &Value, buffer: &Buffer) -> Result<String> {
        let width = msg["width"].as_u64().unwrap() as u32;
        let height = msg["height"].as_u64().unwrap() as u32;
        let stride = msg["stride_bytes"].as_u64().unwrap() as usize;
        let row_len = width as usize * 3;
        let mut packed;
        let pixels = if stride == row_len {
            buffer.bytes()
        } else {
            packed = Vec::with_capacity(row_len * height as usize);
            for row in buffer.bytes().chunks_exact(stride) {
                packed.extend_from_slice(&row[..row_len]);
            }
            &packed
        };
        let mut bytes = Vec::new();
        let (mime, result) = match self {
            Self::Jpeg => (
                "jpeg",
                JpegEncoder::new_with_quality(&mut bytes, 90)
                    .write_image(pixels, width, height, Rgb8),
            ),
            Self::Png => (
                "png",
                PngEncoder::new(&mut bytes).write_image(pixels, width, height, Rgb8),
            ),
            Self::WebP => (
                "webp",
                WebPEncoder::new_lossless(&mut bytes).write_image(pixels, width, height, Rgb8),
            ),
        };
        result.map_err(|_| "encode")?;
        let mut url = format!("data:image/{mime};base64,");
        STANDARD.encode_string(bytes, &mut url);
        Ok(url)
    }
}

impl Mode {
    fn decode(self, envelope: &[u8], deadline: Instant, received: Instant) -> Result<String> {
        if received >= deadline {
            return Err("timeout");
        }
        let value = serde_json::from_slice(envelope).map_err(|_| "invalid_response")?;
        self.answer(&value).map(str::to_owned)
    }

    fn answer(self, body: &Value) -> Result<&str> {
        if !body["error"].is_null()
            || !body["incomplete_details"].is_null()
            || body.get("status").is_some_and(|s| s != "completed")
        {
            return Err("incomplete");
        }
        let text = match self {
            Self::Chat => {
                let choice = &body["choices"][0];
                let message = &choice["message"];
                if !message["refusal"].is_null() {
                    return Err("refused");
                }
                if choice["finish_reason"] != "stop"
                    || message.get("role").is_some_and(|role| role != "assistant")
                {
                    return Err("incomplete");
                }
                message["content"].as_str()
            }
            Self::Responses => {
                let output = body["output"].as_array().ok_or("invalid_response")?;
                let mut answer = None;
                for message in output
                    .iter()
                    .filter(|item| item["type"] == "message" && item["role"] == "assistant")
                {
                    if message["status"] != "completed" {
                        return Err("incomplete");
                    }
                    for part in message["content"].as_array().ok_or("invalid_response")? {
                        match part["type"].as_str() {
                            Some("refusal") => return Err("refused"),
                            Some("output_text") if answer.is_none() => {
                                answer = Some(part["text"].as_str().ok_or("missing_text")?);
                            }
                            Some("output_text") => return Err("ambiguous_text"),
                            _ => {}
                        }
                    }
                }
                answer
            }
        };
        text.filter(|s| !s.trim().is_empty()).ok_or("missing_text")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deadline_is_relative_to_each_call_and_never_changes_the_answer() {
        let body = br#"{"choices":[{"message":{"content":" json? "},"finish_reason":"stop"}]}"#;
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let decode = |sent: u64, limit: u64, received| {
            Mode::Chat.decode(body, at(sent + limit), at(received))
        };
        assert_eq!(decode(0, 30, 30), Err("timeout"));
        assert_eq!(decode(0, 30, 31), Err("timeout"));
        assert_eq!(decode(30, 30, 35).unwrap(), " json? ");
        assert_eq!(decode(0, 45, 31).unwrap(), " json? ");
    }

    #[test]
    fn incomplete_or_conflicting_responses_do_not_yield_partial_text() {
        let msg = json!({"type":"message", "role":"assistant", "status":"completed",
            "content":[{"type":"output_text","text":"first"}]});
        let mut value = json!({"status":"incomplete","output":[msg]});
        assert_eq!(Mode::Responses.answer(&value), Err("incomplete"));
        value["status"] = json!("completed");
        value["output"] = json!([msg, msg]);
        assert_eq!(Mode::Responses.answer(&value), Err("ambiguous_text"));
        value["output"][1]["content"][0]["type"] = json!("refusal");
        assert_eq!(Mode::Responses.answer(&value), Err("refused"));
    }
}
