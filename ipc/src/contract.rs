use super::{AuditCommand, Role, invalid};
use serde_json::{Value, json};
use std::io;

const KEY: &[&str] = &["source_id", "session_id", "frame_id"];
const COMMAND: &[&str] = &["connection_id", "command_id"];
const DETECT: &[&str] = &[
    "source_id",
    "session_id",
    "frame_id",
    "purpose",
    "detection_id",
];
const STORE: &[&str] = &["source_id", "session_id", "frame_id", "request_id"];

fn contract(kind: &str) -> Option<(&'static str, &'static [&'static str])> {
    Some(match kind {
        "configure" => ("ready", &[]),
        "shutdown" => ("stopped", &[]),
        "command" => ("command_result", COMMAND),
        "audit_command" => ("audit_command_result", &["management_id"]),
        "detect" => ("detect_result", DETECT),
        "enqueue" => ("enqueue_result", KEY),
        "infer" => ("infer_result", &["request_id"]),
        "store" => ("store_result", STORE),
        _ => return None,
    })
}

/// Create the response envelope. Add the success payload before sending.
pub fn response(request: &Value, error: Option<&str>) -> Value {
    let (kind, keys) =
        contract(request["type"].as_str().unwrap_or_default()).expect("request with a response");
    let mut reply = json!({"version":1,"type":kind,"ok":error.is_none()});
    for &key in keys {
        reply[key] = request[key].clone();
    }
    if let Some(err) = error {
        reply["error"] = json!(err);
    }
    reply
}

pub fn matches_response(request: &Value, reply: &Value) -> bool {
    let kind = request["type"].as_str().unwrap_or_default();
    if kind == "configure" && reply["type"] == "stream_state" {
        return ["generation", "source_id"]
            .iter()
            .all(|&k| !request[k].is_null() && request[k] == reply[k]);
    }
    contract(kind).is_some_and(|(expected, keys)| {
        reply["type"] == expected
            && keys
                .iter()
                .all(|&k| !request[k].is_null() && request[k] == reply[k])
    })
}

fn text(msg: &Value, key: &str) -> bool {
    msg[key].as_str().is_some_and(|s| !s.trim().is_empty())
}

/// Session IDs are decimal CLOCK_MONOTONIC nanoseconds. Parsing alone accepts '+'.
pub fn valid_session_id(id: &str) -> bool {
    id.len() <= 64 && id.bytes().all(|b| b.is_ascii_digit()) && id.parse::<u64>().is_ok()
}

pub(crate) fn validate(msg: &Value) -> io::Result<&'static [Role]> {
    let ty = msg["type"]
        .as_str()
        .ok_or_else(|| invalid("missing type"))?;
    if msg["version"].as_u64() != Some(1) {
        return Err(invalid("unsupported version"));
    }
    // input_state can precede the first decoded frame, before a session exists.
    if let Some(id) = msg.get("session_id")
        && !id.as_str().is_some_and(valid_session_id)
    {
        return Err(invalid("invalid session_id"));
    }
    let ids: &[&str] = match ty {
        "configure" | "ready" | "shutdown" | "stopped" | "detector_reset" => &[],
        "control_open" | "control_close" => &["connection_id"],
        "command" | "command_result" => COMMAND,
        "audit_command" | "audit_command_result" => &["management_id"],
        "audit_changed" => &["list_version"],
        "subscribe" | "unsubscribe"
            if matches!(msg["route"].as_str(), Some("stream" | "audit")) =>
        {
            &["source_id"]
        }
        "input_state"
            if matches!(
                msg["state"].as_str(),
                Some("ready" | "disconnected" | "ended" | "error")
            ) =>
        {
            &["source_id"]
        }
        "stream_state" => &["source_id", "generation"],
        "frame" | "enqueue" | "enqueue_result" => KEY,
        "detect" | "detect_result"
            if matches!(msg["purpose"].as_str(), Some("stream" | "storage")) =>
        {
            DETECT
        }
        "store" | "store_result" | "infer" => STORE,
        "infer_started" | "infer_result" => &["request_id"],
        _ => return Err(invalid("unsupported packet type or route")),
    };
    for &k in ids {
        if match k {
            "generation" | "frame_id" | "list_version" => !msg[k].is_u64(),
            _ => !text(msg, k),
        } {
            return Err(invalid("missing identifier"));
        }
    }
    // Older v1 nodes may omit the applied list version. When present it must
    // be a counter, just like the audit_changed notification.
    if matches!(ty, "ready" | "enqueue_result")
        && msg.get("list_version").is_some_and(|v| !v.is_u64())
    {
        return Err(invalid("invalid list_version"));
    }
    if ty == "audit_command" || (ty == "command" && msg.get("audit").is_some()) {
        if msg.get("source_id").is_some() || msg.get("op").is_some() {
            return Err(invalid("ambiguous management command"));
        }
        let command: AuditCommand = serde_json::from_value(msg["audit"].clone())
            .map_err(|_| invalid("invalid audit command"))?;
        command.validate().map_err(invalid)?;
    }
    if ty.ends_with("_result") || matches!(ty, "ready" | "stopped" | "stream_state") {
        match msg["ok"].as_bool() {
            Some(false) if text(msg, "error") => {}
            Some(true) => match ty {
                "enqueue_result" if !text(msg, "request_id") => {
                    return Err(invalid("missing request_id"));
                }
                "infer_result" if !msg["text"].is_string() => return Err(invalid("missing text")),
                "detect_result" if !msg["faces"].is_array() => {
                    return Err(invalid("missing faces"));
                }
                _ => {}
            },
            _ => return Err(invalid("invalid response")),
        }
    }
    let roles: &[Role] = match ty {
        "frame" | "detect" => &[Role::Original],
        "infer" => &[Role::Inference],
        "enqueue" => &[Role::Original, Role::Inference],
        "store" => &[Role::Original, Role::Results],
        _ => &[],
    };
    if !roles.is_empty()
        && !msg
            .get("pts_ns")
            .is_some_and(|v| v.is_null() || v.is_i64() || v.is_u64())
    {
        return Err(invalid("missing or invalid pts_ns"));
    }
    if matches!(ty, "frame" | "enqueue" | "store") && !msg["received_at_unix_ms"].is_u64() {
        return Err(invalid("missing or invalid received_at_unix_ms"));
    }
    if ty == "enqueue" && !msg["selected_ns"].is_u64()
        || ty == "detect" && !msg["deadline_ns"].is_u64()
        || ty == "infer"
            && (!text(msg, "prompt")
                || msg["timeout_seconds"].as_u64().unwrap_or(0) == 0
                || msg.get("notify_start").is_some_and(|v| !v.is_boolean()))
    {
        return Err(invalid("invalid task parameters"));
    }
    Ok(roles)
}
