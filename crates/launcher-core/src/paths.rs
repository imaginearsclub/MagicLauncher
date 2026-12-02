//! On-disk layout. Mirrors the vanilla launcher layout (versions/<id>/<id>.json etc.).
//! Never uses the player's `.minecraft`.
//!
//! <root>/
//!   libraries/  versions/  assets/  runtimes/   shared game files
//!   instance/                                    Release game directory (mods, config, saves…)
//!   instance-beta/  instance-alpha/              test channels' game directories
//!   cache/                                       installers and temp downloads
//!   settings.json  account.json

use crate::channel::Channel;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct Paths {
    pub root: PathBuf,
}

impl Paths {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
    pub fn libraries(&self) -> PathBuf {
        self.root.join("libraries")
    }
    pub fn versions(&self) -> PathBuf {
        self.root.join("versions")
    }
    pub fn version_dir(&self, id: &str) -> PathBuf {
        self.versions().join(id)
    }
    pub fn version_json(&self, id: &str) -> PathBuf {
        self.version_dir(id).join(format!("{id}.json"))
    }
    pub fn version_jar(&self, id: &str) -> PathBuf {
        self.version_dir(id).join(format!("{id}.jar"))
    }
    pub fn natives(&self, id: &str) -> PathBuf {
        self.version_dir(id).join("natives")
    }
    pub fn assets(&self) -> PathBuf {
        self.root.join("assets")
    }
    pub fn runtimes(&self) -> PathBuf {
        self.root.join("runtimes")
    }
    /// The game directory for a channel: `instance` (Release), `instance-beta`, `instance-alpha`.
    pub fn instance(&self, channel: Channel) -> PathBuf {
        self.root.join(channel.instance_dir())
    }
    pub fn cache(&self) -> PathBuf {
        self.root.join("cache")
    }
    pub fn settings(&self) -> PathBuf {
        self.root.join("settings.json")
    }
    pub fn account(&self) -> PathBuf {
        self.root.join("account.json")
    }
    /// Signed-in accounts (public profiles) and the active one.
    pub fn accounts(&self) -> PathBuf {
        self.root.join("accounts.json")
    }
}

/// Build a unique sibling `.part` path (`dir/name.ext.<pid>.<seq>.part`) so concurrent
/// writers or downloads targeting the same destination never collide on one temp file.
pub(crate) fn unique_part_path(path: &Path) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.{seq}.part", std::process::id()));
    path.with_file_name(name)
}

/// Write `bytes` to `path` via a unique sibling `.part` file + `sync_all` + rename so a crash
/// or power loss mid-write never leaves a half-written JSON file behind, and concurrent saves
/// never collide on the same staging file.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> crate::Result<()> {
    use std::io::Write;
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(dir) = parent {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = unique_part_path(path);
    let write_res = (|| -> std::io::Result<()> {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    #[cfg(unix)]
    {
        let dir = parent.unwrap_or_else(|| Path::new("."));
        std::fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

/// Join a relative path from an untrusted manifest onto `base`, rejecting
/// absolute paths, `..`, drive prefixes and anything else that could escape.
pub fn safe_join(base: &Path, rel: &str) -> crate::Result<PathBuf> {
    use std::path::Component;
    if rel.is_empty() || rel.contains('\\') || rel.contains(':') {
        return Err(crate::Error::UnsafePath(rel.to_string()));
    }
    let mut out = base.to_path_buf();
    for c in Path::new(rel).components() {
        match c {
            Component::Normal(p) => out.push(p),
            _ => return Err(crate::Error::UnsafePath(rel.to_string())),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_join_accepts_normal_paths() {
        let base = Path::new("/base");
        assert_eq!(
            safe_join(base, "mods/a.jar").unwrap(),
            base.join("mods").join("a.jar")
        );
    }

    #[test]
    fn safe_join_rejects_escapes() {
        let base = Path::new("/base");
        for bad in ["../x", "mods/../../x", "/etc/passwd", "C:/x", "a\\b", ""] {
            assert!(safe_join(base, bad).is_err(), "{bad} should be rejected");
        }
    }

    #[test]
    fn write_atomic_creates_and_replaces_without_leaving_part_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("sub").join("settings.json");
        write_atomic(&target, b"{\"a\":1}").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"{\"a\":1}");
        write_atomic(&target, b"{\"a\":2}").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"{\"a\":2}");
        let entries: Vec<_> = std::fs::read_dir(target.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["settings.json"]);
    }

    #[test]
    fn write_atomic_cleans_up_part_file_when_rename_fails() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("is_a_dir");
        std::fs::create_dir_all(&target).unwrap();
        assert!(write_atomic(&target, b"data").is_err());
        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["is_a_dir"]);
    }

    #[test]
    fn write_atomic_concurrent_writers_never_collide_or_expose_partial_data() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("state.json");
        let payload_a = "A".repeat(4096);
        let payload_b = "B".repeat(4096);
        write_atomic(&target, payload_a.as_bytes()).unwrap();
        let writes_ok = AtomicUsize::new(0);
        let reads_ok = AtomicUsize::new(0);

        std::thread::scope(|s| {
            let t1 = target.clone();
            let a = payload_a.clone();
            let w1 = &writes_ok;
            s.spawn(move || {
                for _ in 0..25 {
                    match write_atomic(&t1, a.as_bytes()) {
                        Ok(()) => {
                            w1.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(e) => {
                            // On Windows, renaming over a file held open by a concurrent reader
                            // can transiently fail with PermissionDenied; staging collisions
                            // (NotFound) and Unix failures must never happen.
                            assert!(
                                cfg!(windows)
                                    && matches!(
                                        &e,
                                        crate::Error::Io(io)
                                            if io.kind() == std::io::ErrorKind::PermissionDenied
                                    ),
                                "unexpected write_atomic error: {e}"
                            );
                        }
                    }
                }
            });
            let t2 = target.clone();
            let b = payload_b.clone();
            let w2 = &writes_ok;
            s.spawn(move || {
                for _ in 0..25 {
                    match write_atomic(&t2, b.as_bytes()) {
                        Ok(()) => {
                            w2.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(e) => {
                            assert!(
                                cfg!(windows)
                                    && matches!(
                                        &e,
                                        crate::Error::Io(io)
                                            if io.kind() == std::io::ErrorKind::PermissionDenied
                                    ),
                                "unexpected write_atomic error: {e}"
                            );
                        }
                    }
                }
            });
            for _ in 0..50 {
                match std::fs::read_to_string(&target) {
                    Ok(got) => {
                        reads_ok.fetch_add(1, Ordering::Relaxed);
                        assert!(
                            got == payload_a || got == payload_b,
                            "reader observed partial contents (len {})",
                            got.len()
                        );
                    }
                    Err(e) => {
                        assert!(
                            cfg!(windows) && e.kind() == std::io::ErrorKind::PermissionDenied,
                            "unexpected read error: {e}"
                        );
                    }
                }
            }
        });
        assert!(writes_ok.load(Ordering::Relaxed) > 0);
        assert!(reads_ok.load(Ordering::Relaxed) > 0);
        let remaining: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(remaining, vec!["state.json"]);
    }
}
