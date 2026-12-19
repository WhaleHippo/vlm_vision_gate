use serde::Deserialize;
use std::{
    collections::BTreeMap,
    env,
    fs::{self, File},
    io::{self, ErrorKind},
    net::SocketAddr,
    os::unix::fs::DirBuilderExt,
    path::PathBuf,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Registry {
    version: u8,
    sources: Vec<Source>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    pub source_id: String,
    pub kind: String,
    pub adapter: String,
    pub endpoint: String,
}

pub struct Config {
    pub bin: PathBuf,
    pub media_config: PathBuf,
    pub rtsp: SocketAddr,
    pub tunnel: PathBuf,
    pub sources: BTreeMap<String, Source>,
    pub audit: Option<String>,
    run: PathBuf,
    _lock: File,
}

fn path(key: &str, default: &str) -> PathBuf {
    env::var_os(key)
        .map(PathBuf::from)
        .unwrap_or_else(|| default.into())
}

impl Config {
    pub fn load() -> io::Result<Self> {
        // Reject an accidental --group-add or user override that would
        // let the supervisor and every child traverse the private spool.
        if env::var_os("GATE_CONTAINER").is_some()
            && fs::symlink_metadata("/var/spool/vision-gate/audit").is_ok()
        {
            return Err(io::Error::other("audit spool is not isolated"));
        }
        let dir = path("GATE_CONFIG_DIR", "/etc/vision-gate");
        let registry: Registry = serde_yaml::from_reader(File::open(dir.join("sources.yaml"))?)
            .map_err(|_| io::Error::other("invalid sources.yaml"))?;
        if registry.version != 1 || registry.sources.is_empty() {
            return Err(ErrorKind::InvalidData.into());
        }
        let mut sources = BTreeMap::new();
        for source in registry.sources {
            let id = &source.source_id;
            if !(1..=64).contains(&id.len())
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                || sources.contains_key(id)
            {
                return Err(io::Error::other("duplicate or invalid source_id"));
            }
            sources.insert(id.clone(), source);
        }
        let audit = env::var("AUDIT_SOURCE_ID")
            .ok()
            .filter(|id| sources.contains_key(id));
        if audit.is_none() {
            eprintln!("gate-supervisor invalid AUDIT_SOURCE_ID, audit disabled");
        }
        let rtsp: SocketAddr = env::var("GATE_RTSP_ADDR")
            .unwrap_or_else(|_| "127.0.0.1:8554".into())
            .parse()
            .map_err(|_| ErrorKind::InvalidInput)?;
        if !rtsp.ip().is_loopback() {
            return Err(ErrorKind::InvalidInput.into());
        }
        let run = path("GATE_RUN_DIR", "/run/vision-gate");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&run)?;
        let lock = File::open(&run)?;
        lock.try_lock()?;
        Ok(Self {
            bin: env::current_exe()?
                .parent()
                .ok_or(ErrorKind::NotFound)?
                .to_owned(),
            media_config: dir.join("mediamtx.yml"),
            rtsp,
            tunnel: path("GATE_TUNNEL_SOCKET", "/run/vision-tunnel/register.sock"),
            sources,
            audit,
            run,
            _lock: lock,
        })
    }

    pub fn socket(&self, name: &str) -> PathBuf {
        self.run.join(format!("{name}.sock"))
    }
}
