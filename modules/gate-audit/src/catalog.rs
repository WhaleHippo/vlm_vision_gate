use crate::config::{Script, parse_yaml};
use gate_ipc::{AuditCommand, AuditInfo, AuditList, MAX_AUDITS, MAX_PACKET};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::Arc,
};

const MAX_IDS: usize = 4096;
const MAX_STATE_BYTES: usize = 8 << 20;
const STATE_NAME: &str = "audits.yaml";

/// Mutable only on the registration thread. Each queued frame shares the
/// immutable slice that was current when it was accepted.
pub struct Catalog {
    dir: PathBuf,
    list_version: u64,
    audits: Arc<[Script]>,
    deleted: BTreeMap<String, u64>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    version: u8,
    list_version: u64,
    audits: Vec<Script>,
    deleted: BTreeMap<String, u64>,
}

fn read_optional(path: &Path, limit: usize) -> io::Result<Option<Vec<u8>>> {
    match path.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
        Ok(_) if !path.is_file() => return Err(io::ErrorKind::InvalidData.into()),
        Ok(_) => {}
    }
    let mut bytes = Vec::new();
    File::open(path)?
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(Some(bytes))
}

impl Catalog {
    pub fn load(config_dir: &Path, dir: PathBuf) -> io::Result<Self> {
        let state = match read_optional(&dir.join(STATE_NAME), MAX_STATE_BYTES)? {
            Some(bytes) => State::parse(&bytes)?,
            None => {
                let seed = read_optional(&config_dir.join("audit.yaml"), MAX_PACKET)?
                    .as_deref()
                    .map(parse_yaml)
                    .transpose()?;
                State {
                    version: 1,
                    list_version: u64::from(seed.is_some()),
                    audits: seed.into_iter().collect(),
                    deleted: BTreeMap::new(),
                }
            }
        };
        Ok(Self {
            dir,
            list_version: state.list_version,
            audits: state.audits.into(),
            deleted: state.deleted,
        })
    }

    pub fn version(&self) -> u64 {
        self.list_version
    }

    pub fn snapshot(&self) -> Arc<[Script]> {
        Arc::clone(&self.audits)
    }

    pub fn execute(&mut self, command: AuditCommand) -> Result<AuditList, &'static str> {
        command.validate()?;
        if !matches!(command, AuditCommand::List {}) {
            let mut next = State {
                version: 1,
                list_version: self.list_version,
                audits: self.audits.to_vec(),
                deleted: self.deleted.clone(),
            };
            next.apply(command)?;
            next.list_version = next.list_version.checked_add(1).ok_or("audit_limit")?;
            next.persist(&self.dir).map_err(|e| {
                eprintln!("gate-audit state_write_failed {:?}", e.kind());
                "state_write_failed"
            })?;
            self.list_version = next.list_version;
            self.audits = next.audits.into();
            self.deleted = next.deleted;
        }
        Ok(AuditList {
            list_version: self.version(),
            audits: self
                .audits
                .iter()
                .map(|a| AuditInfo {
                    audit_id: a.id.clone(),
                    revision: a.revision,
                })
                .collect(),
        })
    }
}

impl State {
    fn parse(bytes: &[u8]) -> io::Result<Self> {
        let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid audits.yaml");
        // Reject duplicate keys and scalar coercions. YAML diagnostics can
        // contain raw prompt text, so keep parser details out of errors.
        let doc: serde_yaml::Value = serde_yaml::from_slice(bytes).map_err(|_| invalid())?;
        if !doc["audits"].is_sequence() || !doc["deleted"].is_mapping() {
            return Err(invalid());
        }
        let state: Self = serde_yaml::from_value(doc).map_err(|_| invalid())?;
        let bad_id = |id: &String| id.trim().is_empty() || id.len() > 64;
        if state.version != 1
            || state.audits.len() > MAX_AUDITS
            || state.audits.len() + state.deleted.len() > MAX_IDS
            || state.deleted.keys().any(bad_id)
        {
            return Err(invalid());
        }
        let mut seen = HashSet::new();
        for audit in &state.audits {
            if bad_id(&audit.id)
                || !seen.insert(&audit.id)
                || state.deleted.contains_key(&audit.id)
                || audit.prompt.trim().is_empty()
                || serde_json::to_vec(&audit.prompt)?.len() > MAX_PACKET - 1024
            {
                return Err(invalid());
            }
        }
        Ok(state)
    }

    fn current(&self, id: &str, revision: u64) -> Result<usize, &'static str> {
        let index = self
            .audits
            .iter()
            .position(|a| a.id == id)
            .ok_or("audit_not_found")?;
        if self.audits[index].revision != revision {
            return Err("revision_conflict");
        }
        Ok(index)
    }

    fn apply(&mut self, command: AuditCommand) -> Result<(), &'static str> {
        match command {
            AuditCommand::Add { audit_id, prompt } => {
                if self.audits.iter().any(|a| a.id == audit_id) {
                    return Err("audit_exists");
                }
                let last = self.deleted.remove(&audit_id).unwrap_or(0);
                if self.audits.len() >= MAX_AUDITS
                    || self.audits.len() + self.deleted.len() >= MAX_IDS
                {
                    return Err("audit_limit");
                }
                self.audits.push(Script {
                    id: audit_id,
                    revision: last.checked_add(1).ok_or("audit_limit")?,
                    prompt,
                });
            }
            AuditCommand::Update {
                audit_id,
                revision,
                prompt,
            } => {
                let index = self.current(&audit_id, revision)?;
                self.audits[index].revision = revision.checked_add(1).ok_or("audit_limit")?;
                self.audits[index].prompt = prompt;
            }
            AuditCommand::Delete { audit_id, revision } => {
                let index = self.current(&audit_id, revision)?;
                self.audits.remove(index);
                self.deleted.insert(audit_id, revision);
            }
            AuditCommand::Reorder {
                list_version,
                order,
            } => {
                if list_version != self.list_version {
                    return Err("list_version_conflict");
                }
                if order.len() != self.audits.len() {
                    return Err("invalid_order");
                }
                let mut reordered = Vec::with_capacity(order.len());
                for id in order {
                    let index = self
                        .audits
                        .iter()
                        .position(|a| a.id == id)
                        .ok_or("invalid_order")?;
                    reordered.push(self.audits.remove(index));
                }
                self.audits = reordered;
            }
            AuditCommand::List {}
            | AuditCommand::QueueClear {}
            | AuditCommand::Pause {}
            | AuditCommand::Resume {} => return Err("invalid_command"),
        }
        Ok(())
    }

    fn persist(&self, dir: &Path) -> io::Result<()> {
        let yaml = serde_yaml::to_string(self).map_err(|_| io::ErrorKind::InvalidData)?;
        if yaml.len() > MAX_STATE_BYTES {
            return Err(io::ErrorKind::InvalidData.into());
        }
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        let parent = File::open(dir)?;
        let tmp = dir.join(format!(
            ".audits-{}-{}.tmp",
            std::process::id(),
            gate_ipc::monotonic_ns()
        ));
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)?;
        let result = file
            .write_all(yaml.as_bytes())
            .and_then(|_| file.sync_all())
            .and_then(|_| fs::rename(&tmp, dir.join(STATE_NAME)));
        if let Err(e) = result {
            let _ = fs::remove_file(tmp);
            return Err(e);
        }
        // The rename has committed. Keep memory consistent with the visible
        // file even if the filesystem cannot confirm directory durability.
        if let Err(e) = parent.sync_all() {
            eprintln!("gate-audit state_directory_sync_failed {:?}", e.kind());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gate_ipc::AuditCommand::*;
    use std::os::unix::fs::PermissionsExt;

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "catalog-{}-{}",
                std::process::id(),
                gate_ipc::monotonic_ns()
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn load(&self) -> io::Result<Catalog> {
            Catalog::load(&self.0, self.0.join("state"))
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn add(id: &str) -> AuditCommand {
        Add {
            audit_id: id.into(),
            prompt: format!("검사 {id}\n\"인용\""),
        }
    }
    fn update(revision: u64) -> AuditCommand {
        Update {
            audit_id: "A".into(),
            revision,
            prompt: "수정".into(),
        }
    }
    fn reorder(list_version: u64, ids: &[&str]) -> AuditCommand {
        Reorder {
            list_version,
            order: ids.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn changes_are_ordered_and_conflicts_preserve_snapshots_and_file() {
        let f = Fixture::new();
        let mut c = f.load().unwrap();
        assert_eq!(
            c.execute(List {}).unwrap(),
            AuditList {
                list_version: 0,
                audits: vec![]
            }
        );
        assert!(!c.dir.exists());
        c.execute(add("A")).unwrap();
        c.execute(add("B")).unwrap();
        let snapshot = c.snapshot();
        c.execute(update(1)).unwrap();
        let list = c.execute(reorder(3, &["B", "A"])).unwrap();
        assert_eq!(list.list_version, 4);
        assert_eq!(list.audits[0].audit_id, "B");
        assert_eq!(list.audits[1].revision, 2);
        assert_eq!(snapshot[0].id, "A");
        assert_eq!(snapshot[0].revision, 1);
        assert_eq!(snapshot[0].prompt, "검사 A\n\"인용\"");
        let path = c.dir.join(STATE_NAME);
        let bytes = fs::read(&path).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        for (cmd, error) in [
            (add("B"), "audit_exists"),
            (update(1), "revision_conflict"),
            (
                Delete {
                    audit_id: "C".into(),
                    revision: 1,
                },
                "audit_not_found",
            ),
            (reorder(3, &["A", "B"]), "list_version_conflict"),
            (reorder(4, &["A", "A"]), "invalid_order"),
            (reorder(4, &["A"]), "invalid_order"),
            (reorder(4, &["A", "C"]), "invalid_order"),
        ] {
            assert_eq!(c.execute(cmd), Err(error));
        }
        assert_eq!(c.execute(List {}).unwrap(), list);
        assert_eq!(fs::read(path).unwrap(), bytes);
        let mut restored = f.load().unwrap();
        assert_eq!(restored.execute(List {}).unwrap(), list);
        assert_eq!(restored.snapshot()[0].prompt, "검사 B\n\"인용\"");
        assert_eq!(restored.snapshot()[1].prompt, "수정");
    }

    #[test]
    fn persisted_empty_catalog_overrides_seed_and_remembers_deleted_revisions() {
        let f = Fixture::new();
        let seed = f.0.join("audit.yaml");
        let yaml = format!(
            "version: 1\naudit: {{id: A, revision: 7, prompt: '{}'}}\n",
            "x".repeat(20_000)
        );
        fs::write(&seed, &yaml).unwrap();
        let mut c = f.load().unwrap();
        assert_eq!(c.version(), 1);
        c.execute(add("B")).unwrap();
        let mut c = f.load().unwrap();
        assert_eq!(c.snapshot()[0].prompt.len(), 20_000);
        for (id, revision) in [("A", 7), ("B", 1)] {
            c.execute(Delete {
                audit_id: id.into(),
                revision,
            })
            .unwrap();
        }
        assert_eq!(fs::read_to_string(seed).unwrap(), yaml);
        let mut restored = f.load().unwrap();
        assert_eq!(restored.version(), 4);
        assert!(restored.snapshot().is_empty());
        assert_eq!(restored.execute(add("A")).unwrap().audits[0].revision, 8);
        assert_eq!(restored.execute(update(7)), Err("revision_conflict"));
    }

    #[test]
    fn yaml_scalars_round_trip_as_exact_text() {
        let f = Fixture::new();
        let mut c = f.load().unwrap();
        let prompt = "  검사\n---\r\n\t\0\u{85}\u{2028}\u{2029}검사\n";
        for id in ["false", "42", "-\n:"] {
            c.execute(Add {
                audit_id: id.into(),
                prompt: prompt.into(),
            })
            .unwrap();
        }
        for entry in f.load().unwrap().snapshot().iter() {
            assert_eq!(entry.prompt, prompt);
        }
    }

    #[test]
    fn rename_failure_keeps_live_catalog_and_cleans_temp_file() {
        let f = Fixture::new();
        let mut c = f.load().unwrap();
        let path = c.dir.join(STATE_NAME);
        fs::create_dir_all(&path).unwrap();
        assert_eq!(c.execute(add("A")), Err("state_write_failed"));
        assert_eq!(c.version(), 0);
        assert!(c.snapshot().is_empty());
        assert_eq!(fs::read_dir(&c.dir).unwrap().count(), 1);
        fs::remove_dir(path).unwrap();
        assert_eq!(c.execute(add("A")).unwrap().list_version, 1);
    }

    #[test]
    fn malformed_state_never_falls_back_to_seed_or_logs_prompts() {
        let f = Fixture::new();
        let mut c = f.load().unwrap();
        c.execute(add("A")).unwrap();
        fs::write(
            f.0.join("audit.yaml"),
            "version: 1\naudit: {id: A, revision: 1, prompt: valid}",
        )
        .unwrap();
        for item in [
            "audits: [{id: A, revision: 1, prompt: private}]\ndeleted: {A: 1}",
            "audits: [{id: A, revision: 1, prompt: false}]\ndeleted: {}",
            "audits: []\ndeleted: {A: 1, A: 2}",
            "audits: [{id: A, revision: 1, prompt: private}]\ndeleted: {}\nextra: true",
        ] {
            fs::write(
                c.dir.join(STATE_NAME),
                format!("version: 1\nlist_version: 2\n{item}"),
            )
            .unwrap();
            let error = f.load().err().expect("bad state accepted");
            assert!(!error.to_string().contains("private"));
        }
    }

    #[test]
    fn limits_preserve_history_and_versions_do_not_wrap() {
        let f = Fixture::new();
        let mut c = f.load().unwrap();
        c.deleted = (0..MAX_IDS).map(|i| (i.to_string(), 2)).collect();
        assert_eq!(c.execute(add("A")), Err("audit_limit"));
        assert_eq!(c.execute(add("0")).unwrap().audits[0].revision, 3);
        c.list_version = u64::MAX;
        assert_eq!(c.execute(add("1")), Err("audit_limit"));
        assert_eq!(c.snapshot().len(), 1);
    }
}
