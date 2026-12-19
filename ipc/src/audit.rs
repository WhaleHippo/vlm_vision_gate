//! Public audit commands use the same typed payload on both management hops.
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashSet;

/// Includes the final LF. Leave room in MAX_PACKET for the management envelope.
pub const MAX_CONTROL_LINE: usize = 48 * 1024;
pub const MAX_PROMPT_BYTES: usize = 16 * 1024;
pub const MAX_AUDITS: usize = 32;

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", deny_unknown_fields)]
pub enum AuditCommand {
    #[serde(rename = "audit_list")]
    List {},
    #[serde(rename = "audit_add")]
    Add { audit_id: String, prompt: String },
    #[serde(rename = "audit_update")]
    Update {
        audit_id: String,
        revision: u64,
        prompt: String,
    },
    #[serde(rename = "audit_delete")]
    Delete { audit_id: String, revision: u64 },
    #[serde(rename = "audit_reorder")]
    Reorder {
        list_version: u64,
        order: Vec<String>,
    },
    #[serde(rename = "audit_queue_clear")]
    QueueClear {},
    #[serde(rename = "audit_pause")]
    Pause {},
    #[serde(rename = "audit_resume")]
    Resume {},
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AuditInfo {
    pub audit_id: String,
    pub revision: u64,
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AuditList {
    pub list_version: u64,
    pub audits: Vec<AuditInfo>,
}

fn valid_id(id: &str) -> bool {
    !id.trim().is_empty() && id.len() <= 64
}

impl AuditCommand {
    pub fn validate(&self) -> Result<(), &'static str> {
        match self {
            Self::Add { audit_id, .. }
            | Self::Update { audit_id, .. }
            | Self::Delete { audit_id, .. }
                if !valid_id(audit_id) =>
            {
                Err("invalid_audit_id")
            }
            Self::Add { prompt, .. } | Self::Update { prompt, .. } => {
                if prompt.trim().is_empty() {
                    return Err("invalid_prompt");
                }
                if prompt.len() > MAX_PROMPT_BYTES
                    || serde_json::to_vec(prompt)
                        .map_err(|_| "invalid_prompt")?
                        .len()
                        > MAX_PROMPT_BYTES
                {
                    return Err("prompt_too_long");
                }
                Ok(())
            }
            Self::Reorder { order, .. } => {
                let mut ids = HashSet::new();
                if order.len() > MAX_AUDITS || order.iter().any(|s| !valid_id(s) || !ids.insert(s))
                {
                    return Err("invalid_order");
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    pub fn changes_list(&self) -> bool {
        matches!(
            self,
            Self::Add { .. } | Self::Update { .. } | Self::Delete { .. } | Self::Reorder { .. }
        )
    }

    pub fn requested_pause(&self) -> Option<bool> {
        match self {
            Self::Pause {} => Some(true),
            Self::Resume {} => Some(false),
            _ => None,
        }
    }

    /// Rebuild public replies from an allowlist. Never forward IPC metadata or prompts.
    pub fn public_result(&self, msg: &Value) -> Option<Value> {
        let ok = msg["ok"].as_bool()?;
        let mut out = json!({"ok":ok});
        let clear = matches!(self, Self::QueueClear {});
        let cleanup_error = msg["error"] == "spool_cleanup_failed";
        let expect_paused = self.requested_pause().filter(|_| ok);
        let expect_list = ok && !clear && expect_paused.is_none();
        let expect_count = clear && (ok || cleanup_error);
        if (ok && msg.get("error").is_some())
            || (cleanup_error && !clear)
            || msg.get("list_version").is_some() != expect_list
            || msg.get("audits").is_some() != expect_list
            || msg.get("cleared_frames").is_some() != expect_count
            || msg.get("paused").is_some() != expect_paused.is_some()
        {
            return None;
        }
        if !ok {
            let code = msg["error"].as_str()?;
            if !(1..=64).contains(&code.len())
                || !code.bytes().all(|c| c.is_ascii_lowercase() || c == b'_')
            {
                return None;
            }
            out["error"] = json!(code);
        }
        if let Some(paused) = expect_paused {
            if msg["paused"] != paused {
                return None;
            }
            out["paused"] = json!(paused);
        } else if expect_count {
            out["cleared_frames"] = json!(msg["cleared_frames"].as_u64()?);
        } else if expect_list {
            // Serde also accepts positional arrays for structs. The wire
            // format requires objects with explicit audit_id and revision.
            let items = msg["audits"].as_array()?;
            if items.len() > MAX_AUDITS || !items.iter().all(Value::is_object) {
                return None;
            }
            let audits: Vec<AuditInfo> = serde_json::from_value(msg["audits"].clone()).ok()?;
            let mut ids = HashSet::new();
            if audits
                .iter()
                .any(|a| !valid_id(&a.audit_id) || !ids.insert(&a.audit_id))
            {
                return None;
            }
            out["list_version"] = json!(msg["list_version"].as_u64()?);
            out["audits"] = json!(audits);
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Socket, matches_response, response};

    #[test]
    fn strict_commands_and_encoded_limits() {
        for line in [
            r#"{"op":"audit_queue_clear","source_id":"front"}"#,
            r#"{"op":"audit_list","unknown":1}"#,
            r#"{"op":"audit_delete","audit_id":"a","revision":1,"revision":2}"#,
            r#"{"op":"audit_add","audit_id":"a","prompt":"x","op":"audit_delete"}"#,
        ] {
            assert!(serde_json::from_str::<AuditCommand>(line).is_err());
        }
        let add = |prompt| AuditCommand::Add {
            audit_id: "A".into(),
            prompt,
        };
        assert!(
            add("한".repeat((MAX_PROMPT_BYTES - 2) / 3))
                .validate()
                .is_ok()
        );
        assert_eq!(
            add("\"".repeat(MAX_PROMPT_BYTES / 2)).validate(),
            Err("prompt_too_long")
        );
        assert!(
            AuditCommand::Reorder {
                list_version: 1,
                order: vec!["A".into(), "A".into()]
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn management_round_trip_and_safe_projection() {
        let (a, b) = Socket::pair().unwrap();
        let cmd = AuditCommand::List {};
        let request = json!({"type":"audit_command","management_id":"7","audit":cmd});
        a.send_msg(&request).unwrap();
        let mut reply = response(&b.recv().unwrap().msg, None);
        reply["list_version"] = json!(2);
        reply["audits"] = json!([{"audit_id":"door","revision":4}]);
        b.send_msg(&reply).unwrap();
        let mut msg = a.recv().unwrap().msg;
        assert!(matches_response(&request, &msg));
        msg["management_id"] = json!("8");
        assert!(!matches_response(&request, &msg));
        assert_eq!(
            cmd.public_result(&msg).unwrap(),
            json!({"ok":true,"list_version":2,"audits":[{"audit_id":"door","revision":4}]})
        );
        msg["audits"][0]["prompt"] = json!("private");
        assert!(cmd.public_result(&msg).is_none());
        let clear = AuditCommand::QueueClear {};
        assert!(clear.public_result(&msg).is_none());
        let failure = json!({"ok":false,"error":"spool_cleanup_failed","cleared_frames":2});
        let mut private = failure.clone();
        private["management_id"] = json!("12");
        assert_eq!(clear.public_result(&private), Some(failure));
        for invalid in [
            json!({"type":"audit_command","audit":cmd}),
            json!({"type":"audit_command","management_id":"8","audit":{"op":"audit_list","source_id":"side"}}),
            json!({"type":"audit_changed","list_version":"1"}),
        ] {
            assert!(a.send_msg(&invalid).is_err());
        }
        a.send_msg(&json!({"type":"audit_changed","list_version":1}))
            .unwrap();
        assert!(b.recv().unwrap().buffers.is_empty());
    }

    #[test]
    fn management_results_require_the_right_fields_and_object_shape() {
        let list = AuditCommand::List {};
        let clear = AuditCommand::QueueClear {};
        for bad in [
            json!({"ok":true,"list_version":1,"audits":[["door",1]]}),
            json!({"ok":true,"list_version":1,"audits":[],"cleared_frames":1}),
            json!({"ok":true,"list_version":1,"audits":[],"error":"invalid_result"}),
            json!({"ok":false,"error":"spool_cleanup_failed","cleared_frames":1}),
        ] {
            assert!(list.public_result(&bad).is_none());
        }
        for bad in [
            json!({"ok":false,"error":"spool_cleanup_failed"}),
            json!({"ok":false,"error":"spool_cleanup_failed","cleared_frames":-1}),
            json!({"ok":false,"error":"audit_timeout","cleared_frames":1}),
            json!({"ok":true,"cleared_frames":0,"list_version":1}),
        ] {
            assert!(clear.public_result(&bad).is_none());
        }
        let timeout = json!({"ok":false,"error":"audit_timeout"});
        assert_eq!(clear.public_result(&timeout), Some(timeout));
    }

    #[test]
    fn pause_and_resume_require_the_requested_boolean_without_list_or_clear_fields() {
        for (cmd, paused) in [
            (AuditCommand::Pause {}, true),
            (AuditCommand::Resume {}, false),
        ] {
            assert!(!cmd.changes_list());
            let success = json!({"ok":true,"paused":paused});
            assert_eq!(cmd.public_result(&success), Some(success));
            let error = json!({"ok":false,"error":"audit_unavailable"});
            assert_eq!(cmd.public_result(&error), Some(error));
            for bad in [
                json!({"ok":true}),
                json!({"ok":true,"paused":!paused}),
                json!({"ok":true,"paused":paused.to_string()}),
                json!({"ok":true,"paused":paused,"list_version":1,"audits":[]}),
                json!({"ok":true,"paused":paused,"cleared_frames":0}),
                json!({"ok":false,"error":"audit_timeout","paused":paused}),
            ] {
                assert!(cmd.public_result(&bad).is_none());
            }
        }
    }

    #[test]
    fn enqueue_ack_preserves_the_applied_list_version() {
        let (a, b) = Socket::pair().unwrap();
        let req = json!({"type":"enqueue","source_id":"clip","session_id":"1","frame_id":3});
        let mut ack = response(&req, None);
        ack["request_id"] = json!("req-1");
        ack["list_version"] = json!("2");
        assert!(a.send_msg(&ack).is_err());
        ack["list_version"] = json!(2);
        a.send_msg(&ack).unwrap();
        let reply = b.recv().unwrap().msg;
        assert!(matches_response(&req, &reply));
        assert_eq!(reply["list_version"], 2);
    }
}
