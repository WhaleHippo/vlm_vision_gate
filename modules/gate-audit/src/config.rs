use crate::catalog::Catalog;
use gate_ipc::MAX_PACKET;
use serde::{Deserialize, Serialize};
use serde_yaml::Value;
use std::{
    env, io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

#[derive(Deserialize)]
pub struct Routes {
    pub source_id: String,
    pub listen: PathBuf,
    pub storage_socket: PathBuf,
    pub vlm_socket: PathBuf,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Script {
    pub id: String,
    pub revision: u64,
    pub prompt: String,
}

pub struct Config {
    pub routes: Routes,
    pub max_items: usize,
    pub max_bytes: usize,
    pub memory_bytes: usize,
    pub timeout: Duration,
    pub spool: PathBuf,
}

fn invalid_at(place: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, place.into())
}

fn number(key: &'static str, default: usize) -> io::Result<usize> {
    match env::var(key) {
        Err(env::VarError::NotPresent) => Ok(default),
        Ok(raw) if raw.bytes().all(|b| b.is_ascii_digit()) => raw
            .parse()
            .ok()
            .filter(|&n| n > 0)
            .ok_or_else(|| invalid_at(key)),
        _ => Err(invalid_at(key)),
    }
}

pub(crate) fn parse_yaml(bytes: &[u8]) -> io::Result<Script> {
    // Parse scalars before extracting strings so YAML integers and booleans
    // cannot be silently coerced. Never log a parser diagnostic with input text.
    let doc: Value = serde_yaml::from_slice(bytes).map_err(|e| {
        let pos = e
            .location()
            .map_or_else(String::new, |l| format!(":{}:{}", l.line(), l.column()));
        invalid_at(format!("audit.yaml{pos} invalid document or duplicate key"))
    })?;
    if doc.as_mapping().is_none_or(|m| m.len() != 2) || doc["version"].as_u64() != Some(1) {
        return Err(invalid_at("audit.yaml version or root fields"));
    }
    let fields = &doc["audit"];
    if fields.as_mapping().is_none_or(|m| m.len() != 3) {
        return Err(invalid_at("audit.yaml audit fields"));
    }
    let text = |key: &str| {
        fields[key]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
            .ok_or_else(|| invalid_at(format!("audit.yaml audit.{key} expected nonempty text")))
    };
    let id = text("id")?;
    let prompt = text("prompt")?;
    let revision = fields["revision"]
        .as_u64()
        .ok_or_else(|| invalid_at("audit.yaml audit.revision expected unsigned integer"))?;
    // Leave room for the v1 header, bounded frame IDs and layout.
    if serde_json::to_vec(&prompt)?.len() > MAX_PACKET - 1024 || id.len() > 64 {
        return Err(invalid_at("audit.yaml oversized audit.prompt or audit.id"));
    }
    Ok(Script {
        id,
        revision,
        prompt,
    })
}

pub fn prepare_spool() -> io::Result<PathBuf> {
    let spool = PathBuf::from(
        env::var_os("AUDIT_SPOOL_DIR").unwrap_or_else(|| "/var/spool/vision-gate/audit".into()),
    );
    crate::spool::prepare(&spool)
        .map_err(|e| io::Error::new(e.kind(), "AUDIT_SPOOL_DIR preparation failed"))?;
    Ok(spool)
}

// The state directory may be created on the first successful mutation.
// Resolve existing ancestors too, so a symlink cannot hide the spool.
fn resolved(path: &Path) -> io::Result<PathBuf> {
    let absolute = std::path::absolute(path)?;
    for parent in absolute.ancestors() {
        match parent.canonicalize() {
            Ok(dir) => {
                let rest = absolute.strip_prefix(parent).unwrap();
                if rest
                    .components()
                    .any(|part| part == std::path::Component::ParentDir)
                {
                    break;
                }
                return Ok(dir.join(rest));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Err(invalid_at("AUDIT_STATE_DIR unresolved path"))
}

fn state_dir(spool: &Path) -> io::Result<PathBuf> {
    let state = PathBuf::from(
        env::var_os("AUDIT_STATE_DIR").unwrap_or_else(|| "/var/lib/vision-gate/config".into()),
    );
    if state.as_os_str().is_empty() {
        return Err(invalid_at("AUDIT_STATE_DIR empty"));
    }
    let state = resolved(&state)?;
    let storage =
        env::var_os("AUDIT_STORAGE_DIR").unwrap_or_else(|| "/var/lib/vision-gate/audit".into());
    for path in [
        Some(spool.as_os_str().to_owned()),
        Some(storage),
        env::var_os("GATE_TEST_STORAGE_DIR"),
    ]
    .into_iter()
    .flatten()
    {
        // An unavailable archive must not prevent independent inference.
        // The spool has already been prepared and checked at this point.
        let Ok(path) = resolved(Path::new(&path)) else {
            continue;
        };
        if path.starts_with(&state) || state.starts_with(&path) {
            return Err(invalid_at("AUDIT_STATE_DIR overlaps queue or storage"));
        }
    }
    Ok(state)
}

impl Config {
    pub fn read(routes: Routes) -> io::Result<(Self, Catalog)> {
        if routes.source_id.trim().is_empty()
            || routes.source_id.len() > 64
            || routes.vlm_socket.as_os_str().is_empty()
            || routes.storage_socket.as_os_str().is_empty()
        {
            return Err(invalid_at("configure missing route"));
        }
        let spool = prepare_spool()?;
        let config_dir = PathBuf::from(
            env::var_os("GATE_CONFIG_DIR").unwrap_or_else(|| "/etc/vision-gate".into()),
        );
        let catalog = Catalog::load(&config_dir, state_dir(&spool)?)?;
        let max_items = number("AUDIT_QUEUE_MAX_ITEMS", 1024)?;
        let max_bytes = number("AUDIT_QUEUE_MAX_BYTES", 8 << 30)?;
        let memory_bytes = number("AUDIT_QUEUE_MEMORY_BYTES", max_bytes.min(1 << 30))?;
        if memory_bytes > max_bytes {
            return Err(invalid_at(
                "AUDIT_QUEUE_MEMORY_BYTES exceeds AUDIT_QUEUE_MAX_BYTES",
            ));
        }
        let timeout = Duration::from_secs(number("VLM_TIMEOUT_SECONDS", 30)? as u64);
        if Instant::now().checked_add(timeout).is_none() {
            return Err(invalid_at("VLM_TIMEOUT_SECONDS overflows deadline"));
        }
        Ok((
            Self {
                routes,
                max_items,
                max_bytes,
                memory_bytes,
                timeout,
                spool,
            },
            catalog,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn yaml_is_a_single_strict_typed_mapping() {
        let ok = "version: 1\naudit:\n  id: door\n  revision: 2\n  prompt: 'check'";
        assert_eq!(parse_yaml(ok.as_bytes()).unwrap().revision, 2);
        for invalid in [
            ok.replace("version: 1", "version: 2"),
            ok.replace("version: 1", "version: '1'"),
            ok.replace("door", "false"),
            ok.replace("revision: 2", "revision: '2'"),
            ok.replace("'check'", "null"),
            ok.replace("'check'", "123"),
            ok.replace("'check'", "'  '"),
            format!("{ok}\n  prompt: failure"),
            format!("{ok}\nversion: 1"),
            format!("{ok}\n  extra: true"),
            format!("{ok}\nextra: true"),
            format!("{ok}\n---\n{ok}"),
        ] {
            assert!(parse_yaml(invalid.as_bytes()).is_err(), "{invalid}");
        }
    }
}
