use gate_ipc::{AuditCommand, matches_response};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use std::collections::HashSet;

// Only absent settings get defaults. Explicit null, duplicate and unknown fields are errors.
fn setting<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u32>, D::Error> {
    u32::deserialize(d).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StreamRequest {
    op: String,
    source_id: String,
    #[serde(default, deserialize_with = "setting")]
    long_edge_px: Option<u32>,
    #[serde(default, deserialize_with = "setting")]
    bitrate_bps: Option<u32>,
    #[serde(default, deserialize_with = "setting")]
    fps: Option<u32>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Request {
    Stream(StreamRequest),
    Audit(AuditCommand),
}

pub fn parse(
    line: &[u8],
    sources: &HashSet<String>,
    connection: &str,
    command: u64,
) -> Result<Value, Value> {
    // Serde structs may also deserialize from a positional array.
    if line.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
        return Err(json!({"ok":false,"error":"invalid_request"}));
    }
    // Deserialize directly from the line so duplicate keys cannot be overwritten.
    let mut msg =
        json!({"type":"command","connection_id":connection,"command_id":command.to_string()});
    let request = match serde_json::from_slice(line) {
        Ok(Request::Stream(request)) if !request.op.starts_with("audit_") => request,
        Ok(Request::Audit(audit)) => {
            audit
                .validate()
                .map_err(|code| json!({"ok":false,"error":code}))?;
            msg["audit"] = json!(audit);
            return Ok(msg);
        }
        _ => return Err(json!({"ok":false,"error":"invalid_request"})),
    };
    let id = request.source_id;
    let invalid = |code: &str| json!({"ok":false,"error":code,"source_id":id});
    if !sources.contains(&id) {
        return Err(json!({"ok":false,"error":"unknown_source"}));
    }
    msg["op"] = json!(request.op);
    msg["source_id"] = json!(id);
    let settings = [
        ("long_edge_px", request.long_edge_px, 640),
        ("bitrate_bps", request.bitrate_bps, 1_000_000),
        ("fps", request.fps, 30),
    ];
    let has_settings = settings.iter().any(|(_, v, _)| v.is_some());
    match request.op.as_str() {
        "stop" if !has_settings => return Ok(msg),
        "start" => (),
        "update" if has_settings => (),
        _ => return Err(invalid("invalid_command")),
    }
    for (name, value, default) in settings {
        if let Some(n) = value.or_else(|| (request.op == "start").then_some(default)) {
            if name == "fps" && !(10..=30).contains(&n) {
                return Err(invalid("invalid_fps"));
            }
            if n == 0 || (name == "long_edge_px" && n < 2) {
                return Err(invalid("invalid_setting"));
            }
            msg[name] = json!(n);
        }
    }
    Ok(msg)
}

pub fn public_result(request: &Value, result: &Value) -> Option<Value> {
    if !matches_response(request, result) {
        return None;
    }
    if let Some(audit) = request.get("audit") {
        let public = AuditCommand::deserialize(audit)
            .ok()
            .and_then(|cmd| cmd.public_result(result));
        return Some(public.unwrap_or_else(|| json!({"ok":false,"error":"invalid_result"})));
    }
    let id = &request["source_id"];
    if result["ok"] == false {
        return Some(json!({"ok":false,"source_id":id,"error":result["error"]}));
    }
    let mut out = json!({"ok":true, "source_id":id, "state":result["state"]});
    let valid = if request["op"] == "stop" {
        result["state"] == "stopped"
    } else {
        for key in ["path", "long_edge_px", "bitrate_bps", "fps"] {
            out[key] = result[key].clone();
        }
        result["state"] == "streaming"
            && result["path"] == format!("/{}", id.as_str()?)
            && ["long_edge_px", "bitrate_bps", "fps"].iter().all(|&key| {
                result[key]
                    .as_u64()
                    .is_some_and(|n| (1..=u32::MAX as u64).contains(&n))
                    && request
                        .get(key)
                        .is_none_or(|setting| *setting == result[key])
            })
            && result["long_edge_px"].as_u64().is_some_and(|n| n >= 2)
            && (10..=30).contains(&result["fps"].as_u64().unwrap_or_default())
    };
    Some(if valid && result["source_id"] == *id {
        out
    } else {
        json!({"ok":false,"source_id":id,"error":"invalid_result"})
    })
}
