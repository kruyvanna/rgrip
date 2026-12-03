//! What gets synced: the config files that make up a user's setup, read
//! into one value that can be hashed, shipped and written back.
//!
//! Synced: `connections.toml` (connections, their passwords, folders),
//! `settings.toml`, `commands.toml`, `diagrams.toml` and the saved queries
//! under `queries/` (empty folders are kept with a `.keep` marker).
//! Not synced: query history and bookmarks (per machine) and the sync
//! credentials themselves.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

const FIXED: [&str; 4] = ["connections.toml", "settings.toml", "commands.toml", "diagrams.toml"];
const QUERIES: &str = "queries";
const KEEP: &str = ".keep";

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Bundle {
    /// Path relative to the config folder (`/`-separated) → file text.
    pub files: BTreeMap<String, String>,
}

impl Bundle {
    /// Of the files on disk under `root` (the config folder).
    pub fn collect_in(root: &Path) -> Result<Bundle, String> {
        let mut files = BTreeMap::new();
        for name in FIXED {
            match std::fs::read_to_string(root.join(name)) {
                Ok(text) => {
                    files.insert(name.to_string(), text);
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("Cannot read {name}: {e}")),
            }
        }
        let queries = root.join(QUERIES);
        for q in super::super::config::load_queries_in(&queries) {
            let rel = relative(&queries, &q.path)?;
            let text = std::fs::read_to_string(&q.path).map_err(|e| format!("Cannot read {rel}: {e}"))?;
            files.insert(format!("{QUERIES}/{rel}"), text);
        }
        for folder in super::super::config::query_folders_in(&queries) {
            files.entry(format!("{QUERIES}/{folder}/{KEEP}")).or_default();
        }
        // A folder with queries doesn't need its marker.
        let used: Vec<String> = files.keys().filter(|k| !k.ends_with(KEEP)).cloned().collect();
        files.retain(|k, _| !k.ends_with(KEEP) || !used.iter().any(|u| u.starts_with(&k[..k.len() - KEEP.len()])));
        Ok(Bundle { files })
    }

    /// Fingerprint of the content, independent of how it was stored.
    pub fn hash(&self) -> String {
        let mut h = Sha256::new();
        for (path, text) in &self.files {
            h.update((path.len() as u64).to_le_bytes());
            h.update(path.as_bytes());
            h.update((text.len() as u64).to_le_bytes());
            h.update(text.as_bytes());
        }
        h.finalize().iter().map(|b| format!("{b:02x}")).collect()
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>, String> {
        serde_json::to_vec(&WireBundle { version: 1, files: self.files.clone() }).map_err(|e| e.to_string())
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Bundle, String> {
        let wire: WireBundle = serde_json::from_slice(bytes).map_err(|e| format!("Synced data is unreadable: {e}"))?;
        if wire.version != 1 {
            return Err(format!("Synced data is version {}, newer than this rgrip understands. Update rgrip.", wire.version));
        }
        for path in wire.files.keys() {
            check_path(path)?;
        }
        Ok(Bundle { files: wire.files })
    }

    /// Make the files under `root` match the bundle exactly: files it
    /// has are written, synced files it lacks are removed.
    pub fn apply_in(&self, root: &Path) -> Result<(), String> {
        for path in self.files.keys() {
            check_path(path)?;
        }
        for name in FIXED {
            let target = root.join(name);
            match self.files.get(name) {
                Some(text) => write_private(&target, text)?,
                None => match std::fs::remove_file(&target) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(format!("Cannot remove {name}: {e}")),
                },
            }
        }
        let queries = root.join(QUERIES);
        for (path, text) in self.files.iter().filter(|(p, _)| p.starts_with("queries/")) {
            let target = root.join(path);
            if let Some(dir) = target.parent() {
                std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
            }
            if !path.ends_with(KEEP) {
                std::fs::write(&target, text).map_err(|e| format!("Cannot write {path}: {e}"))?;
            }
        }
        // Queries and folders that are no longer there.
        for q in super::super::config::load_queries_in(&queries) {
            if !self.files.contains_key(&format!("{QUERIES}/{}", relative(&queries, &q.path)?)) {
                std::fs::remove_file(&q.path).map_err(|e| format!("Cannot remove {}: {e}", q.path.display()))?;
            }
        }
        for folder in super::super::config::query_folders_in(&queries) {
            let wanted = self.files.keys().any(|k| k.starts_with(&format!("{QUERIES}/{folder}/")));
            if !wanted {
                let dir = queries.join(&folder);
                let _ = std::fs::remove_file(dir.join(".DS_Store"));
                let _ = std::fs::remove_dir(&dir); // only when empty
            }
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct WireBundle {
    version: u32,
    files: BTreeMap<String, String>,
}

/// `/`-separated path of `file` under `base`.
fn relative(base: &Path, file: &Path) -> Result<String, String> {
    let rel = file.strip_prefix(base).map_err(|_| format!("Unexpected file {}", file.display()))?;
    Ok(rel.components().map(|c| c.as_os_str().to_string_lossy().to_string()).collect::<Vec<_>>().join("/"))
}

/// Only known files, and queries inside `queries/` (one folder level at
/// most): a bundle from the cloud must never write anywhere else.
fn check_path(path: &str) -> Result<(), String> {
    let bad = || Err(format!("Synced data contains an unexpected file ({path:?}); not applying it"));
    if FIXED.contains(&path) {
        return Ok(());
    }
    let Some(rest) = path.strip_prefix("queries/") else { return bad() };
    let parts: Vec<&str> = rest.split('/').collect();
    let plain = Path::new(rest).components().all(|c| matches!(c, Component::Normal(_)));
    let name_ok = |n: &str| !n.is_empty() && !n.contains('\\') && !n.contains('\0') && n != ".DS_Store";
    let kind_ok = match parts.as_slice() {
        [file] => file.ends_with(".sql") && !file.starts_with('.'),
        [folder, file] => !folder.starts_with('.') && (file.ends_with(".sql") && !file.starts_with('.') || *file == KEEP),
        _ => false,
    };
    if plain && kind_ok && parts.iter().all(|p| name_ok(p)) { Ok(()) } else { bad() }
}

fn write_private(path: &PathBuf, text: &str) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    std::fs::write(path, text).map_err(|e| format!("Cannot write {}: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config;

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rgrip-bundle-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn collects_applies_and_mirrors() {
        let a = dir("a");
        std::fs::write(a.join("connections.toml"), "[[connections]]\nid = \"x\"\npassword = \"pw\"\n").unwrap();
        std::fs::write(a.join("settings.toml"), "theme = \"Dark\"\n").unwrap();
        std::fs::write(a.join("history.jsonl"), "private to this machine").unwrap();
        let q = a.join("queries");
        let d = config::create_query_in(&q, "daily", "select 1", Some("x".into()), None, vec![]).unwrap();
        config::move_query_in(&q, &d, Some("Reports")).unwrap();
        config::create_query_in(&q, "top", "select 2", None, None, vec![]).unwrap();
        config::create_query_folder_in(&q, "Empty").unwrap();

        let bundle = Bundle::collect_in(&a).unwrap();
        let keys: Vec<&str> = bundle.files.keys().map(String::as_str).collect();
        assert_eq!(keys, ["connections.toml", "queries/Empty/.keep", "queries/Reports/daily.sql", "queries/top.sql", "settings.toml"]);
        assert_eq!(Bundle::from_bytes(&bundle.to_bytes().unwrap()).unwrap(), bundle);

        // Another machine with stale files: applying makes it identical.
        let b = dir("b");
        std::fs::write(b.join("commands.toml"), "stale").unwrap();
        config::create_query_in(&b.join("queries"), "old", "select 0", None, None, vec![]).unwrap();
        config::create_query_folder_in(&b.join("queries"), "Gone").unwrap();
        bundle.apply_in(&b).unwrap();
        let after = Bundle::collect_in(&b).unwrap();
        assert_eq!(after, bundle);
        assert_eq!(after.hash(), bundle.hash());
        assert!(!b.join("commands.toml").exists() && !b.join("queries/old.sql").exists() && !b.join("queries/Gone").exists());
        assert!(!b.join("history.jsonl").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(b.join("connections.toml")).unwrap().permissions().mode() & 0o777, 0o600);
        }

        // Changing anything changes the hash.
        let mut changed = bundle.clone();
        changed.files.insert("settings.toml".into(), "theme = \"Light\"\n".into());
        assert_ne!(changed.hash(), bundle.hash());
        let _ = std::fs::remove_dir_all(a);
        let _ = std::fs::remove_dir_all(b);
    }

    #[test]
    fn refuses_paths_outside_the_config_folder() {
        for bad in ["../evil.toml", "queries/../../evil.sql", "queries/a/b/c.sql", "/etc/passwd", "queries/x.txt", "sync.toml", "queries//x.sql", "queries/.hidden/x.sql", "history.jsonl", "queries/a\\b.sql"] {
            let b = Bundle { files: BTreeMap::from([(bad.to_string(), String::new())]) };
            assert!(Bundle::from_bytes(&b.to_bytes().unwrap()).is_err(), "{bad} should be refused");
            let root = dir("evil");
            assert!(b.apply_in(&root).is_err(), "{bad} should not apply");
            let _ = std::fs::remove_dir_all(root);
        }
        let ok = Bundle { files: BTreeMap::from([("queries/F/a b.sql".to_string(), "x".to_string()), ("queries/F/.keep".to_string(), String::new())]) };
        assert!(Bundle::from_bytes(&ok.to_bytes().unwrap()).is_ok());
        // Newer format: refuse rather than guess.
        assert!(Bundle::from_bytes(br#"{"version":2,"files":{}}"#).unwrap_err().contains("Update rgrip"));
    }
}
