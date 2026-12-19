use gate_ipc::matches_response;
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use std::collections::HashSet;

// Only absent settings get defaults. Explicit null, duplicate and unknown fields are errors.
fn setting<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u32>, D::Error> {
    u32::deserialize(d).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    op: String,
    source_id: String,
    #[serde(default, deserialize_with = "setting")]
    long_edge_px: Option<u32>,
    #[serde(default, deserialize_with = "setting")]
    bitrate_bps: Option<u32>,
    #[serde(default, deserialize_with = "setting")]
    fps: Option<u32>,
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
    let request: Request = serde_json::from_slice(line)
        .map_err(|_| json!({"ok": false, "error": "invalid_request"}))?;
    let id = request.source_id;
    let invalid = |code: &str| json!({"ok":false,"error":code,"source_id":id});
    if !sources.contains(&id) {
        return Err(json!({"ok":false,"error":"unknown_source"}));
    }
    let mut msg = json!({"type":"command","op":request.op, "source_id":id,
                          "connection_id":connection,"command_id":command.to_string()});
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
            if n == 0 {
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
            && result["long_edge_px"].as_u64().unwrap_or_default() > 0
            && result["bitrate_bps"].as_u64().unwrap_or_default() > 0
            && (10..=30).contains(&result["fps"].as_u64().unwrap_or_default())
    };
    Some(if valid && result["source_id"] == *id {
        out
    } else {
        json!({"ok":false,"source_id":id,"error":"invalid_result"})
    })
}
