use crate::archive::Archive;
use serde::Deserialize;
use std::{
    env, fs, io,
    path::{Path, PathBuf},
    sync::{Arc, mpsc::Receiver},
    time::{Duration, Instant},
};
use time::OffsetDateTime;

#[derive(Deserialize)]
struct Settings {
    retention_days: i64,
}

fn retention(path: &Path, env_days: Option<&str>) -> Option<time::Duration> {
    let days = match fs::read(path) {
        Ok(bytes) => {
            serde_yaml::from_slice::<Settings>(&bytes)
                .ok()?
                .retention_days
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => env_days.unwrap_or("7").parse().ok()?,
        Err(_) => return None,
    };
    Some(time::Duration::seconds(days.checked_mul(86_400)?)).filter(|v| v.is_positive())
}

pub fn run(archive: Arc<Archive>, stop: Receiver<()>) {
    let path =
        PathBuf::from(env::var_os("GATE_CONFIG_DIR").unwrap_or_else(|| "/etc/vision-gate".into()))
            .join("storage.yaml");
    let env_days = env::var_os("AUDIT_RETENTION_DAYS").map(|v| v.to_string_lossy().into_owned());
    let mut active = None;
    let mut invalid = false;
    let mut missing = false;
    let mut next = Instant::now();
    loop {
        let settings = retention(&path, env_days.as_deref());
        if !invalid && settings.is_none() {
            eprintln!("gate-storage invalid_retention");
        }
        invalid = settings.is_none();
        let changed = settings.is_some() && settings != active;
        active = settings.or(active);
        match archive.root() {
            Err(_) => {
                if !missing {
                    eprintln!("gate-storage mount_unavailable");
                }
                missing = true;
            }
            Ok(root) if missing || changed || Instant::now() >= next => {
                missing = false;
                if let Err(e) = archive.sweep(&root, active, OffsetDateTime::now_utc()) {
                    eprintln!("gate-storage cleanup_failed kind={:?}", e.kind());
                }
                next = Instant::now() + Duration::from_secs(300);
            }
            Ok(_) => (),
        }
        if stop.recv_timeout(Duration::from_secs(1))
            != Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn settings_and_invalid_values() {
        let path = env::temp_dir().join(format!(
            "vg-days-{}-{}",
            std::process::id(),
            gate_ipc::monotonic_ns()
        ));
        assert_eq!(retention(&path, None), Some(time::Duration::hours(168)));
        assert_eq!(retention(&path, Some("14")), Some(time::Duration::days(14)));
        assert_eq!(retention(&path, Some("-1")), None);
        fs::write(&path, "retention_days: 3").unwrap();
        assert_eq!(retention(&path, Some("14")), Some(time::Duration::days(3)));
        for invalid in ["0", "-2", "true", "1.5", "[]", "9223372036854775807"] {
            fs::write(&path, format!("retention_days: {invalid}")).unwrap();
            assert_eq!(retention(&path, Some("14")), None);
        }
        fs::remove_file(path).unwrap();
    }
}
