//! Sync of the user's setup (connections, folders, settings, saved queries,
//! slash commands, diagram layouts) to a cloud store.
//!
//! The setup is read into one [`bundle::Bundle`], encrypted with the user's
//! passphrase ([`crypt`]) and kept as a single file at the provider
//! ([`google`] for Google Drive). A fingerprint of the content travels with
//! the file, so what changed where can be told without downloading it:
//! `base` is the fingerprint at the last successful sync, and comparing it
//! with the local and remote ones says whether to push, pull, or ask.

pub mod bundle;
pub mod crypt;
pub mod google;
pub mod secrets;

use crate::config;
use bundle::Bundle;
use secrets::{Keychain, SecretStore, Secrets};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// The file at the provider.
#[derive(Clone, Debug, PartialEq)]
pub struct RemoteFile {
    pub id: String,
    /// Fingerprint of the content, recorded at upload.
    pub hash: Option<String>,
    /// RFC 3339, as the provider reports it.
    pub modified: String,
}

/// A cloud store holding one sync file.
#[allow(async_fn_in_trait)]
pub trait Remote {
    async fn find(&mut self) -> Result<Option<RemoteFile>, String>;
    async fn download(&mut self, file: &RemoteFile) -> Result<Vec<u8>, String>;
    async fn upload(&mut self, existing: Option<&RemoteFile>, hash: &str, data: &[u8]) -> Result<RemoteFile, String>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Plan {
    /// Same on both sides.
    InSync,
    /// Only this machine changed (or nothing is stored yet).
    Push,
    /// Only the cloud copy changed.
    Pull,
    /// Both changed since the last sync (or never synced): the user decides.
    Conflict,
}

/// What to do, from the fingerprints of this machine, the cloud copy
/// (`None`: nothing stored) and the last sync.
pub fn plan(local: &str, remote: Option<&RemoteFile>, base: Option<&str>) -> Plan {
    let Some(remote) = remote else { return Plan::Push };
    match (remote.hash.as_deref(), base) {
        (Some(r), _) if r == local => Plan::InSync,
        (Some(r), Some(b)) if r == b => Plan::Push,
        (_, Some(b)) if b == local => Plan::Pull,
        _ => Plan::Conflict,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Look, change nothing.
    Check,
    /// Do what [`plan`] says; stop at a conflict.
    Sync,
    /// Replace the cloud copy with this machine's setup.
    Push,
    /// Replace this machine's setup with the cloud copy.
    Pull,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    /// What the comparison said before acting.
    pub plan: Plan,
    /// What was done: `Push` or `Pull` when data moved.
    pub moved: Option<Plan>,
    /// When the cloud copy was last changed, if there is one.
    pub remote_modified: Option<String>,
}

impl Report {
    pub fn summary(&self) -> &'static str {
        match (self.moved, self.plan) {
            (Some(Plan::Push), _) => "Uploaded your setup",
            (Some(Plan::Pull), _) => "Downloaded the synced setup",
            (_, Plan::InSync) => "Already in sync",
            (_, Plan::Conflict) => "Changed here and in the cloud",
            (_, Plan::Push) => "This Mac has changes to upload",
            (_, Plan::Pull) => "The cloud has changes to download",
        }
    }
}

/// Run `action` between the config folder `dir` and `remote`. `base` is the
/// fingerprint of the last sync; the new one comes back when data moved or
/// the two sides turned out equal.
pub async fn run_in<R: Remote>(dir: &Path, remote: &mut R, passphrase: &str, base: Option<&str>, action: Action) -> Result<(Report, Option<String>), String> {
    let local = Bundle::collect_in(dir)?;
    let local_hash = local.hash();
    let found = remote.find().await?;
    let planned = plan(&local_hash, found.as_ref(), base);
    let report = |moved: Option<Plan>, file: Option<&RemoteFile>| Report { plan: planned, moved, remote_modified: file.map(|f| f.modified.clone()) };
    let do_plan = match action {
        Action::Check => return Ok((report(None, found.as_ref()), (planned == Plan::InSync).then(|| local_hash.clone()))),
        Action::Sync => planned,
        Action::Push => Plan::Push,
        Action::Pull => Plan::Pull,
    };
    match do_plan {
        Plan::InSync => Ok((report(None, found.as_ref()), Some(local_hash))),
        Plan::Conflict => Ok((report(None, found.as_ref()), None)),
        Plan::Push => {
            if passphrase.is_empty() {
                return Err("Set a sync passphrase first".into());
            }
            let sealed = crypt::encrypt(passphrase, &local.to_bytes()?)?;
            let file = remote.upload(found.as_ref(), &local_hash, &sealed).await?;
            Ok((report(Some(Plan::Push), Some(&file)), Some(local_hash)))
        }
        Plan::Pull => {
            let file = found.ok_or("Nothing has been synced yet: there is nothing to download")?;
            if passphrase.is_empty() {
                return Err("Enter the sync passphrase first".into());
            }
            let bundle = Bundle::from_bytes(&crypt::decrypt(passphrase, &remote.download(&file).await?)?)?;
            backup(dir, &local)?;
            bundle.apply_in(dir)?;
            let hash = bundle.hash();
            Ok((report(Some(Plan::Pull), Some(&file)), Some(hash)))
        }
    }
}

const KEEP_BACKUPS: usize = 5;

/// Keep what a pull is about to replace, in `sync-backup/`.
fn backup(dir: &Path, current: &Bundle) -> Result<(), String> {
    let folder = dir.join("sync-backup");
    std::fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or_default();
    let path = folder.join(format!("{stamp}.json"));
    std::fs::write(&path, current.to_bytes()?).map_err(|e| format!("Cannot back up the current setup: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    let mut old: Vec<PathBuf> = std::fs::read_dir(&folder).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "json")).collect();
    old.sort_by_key(|p| p.file_stem().and_then(|s| s.to_str()).and_then(|s| s.parse::<u128>().ok()));
    while old.len() > KEEP_BACKUPS {
        let _ = std::fs::remove_file(old.remove(0));
    }
    Ok(())
}

/// What is remembered between runs: the sign-in, the passphrase and the last
/// sync. The secrets in it go to the Keychain ([`secrets`]); the rest is
/// `sync.toml`, private (0600) like `connections.toml`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SyncConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub google: Option<google::GoogleAuth>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub passphrase: String,
    /// Fingerprint of the setup at the last sync.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// Unix seconds of the last sync.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_synced: Option<u64>,
}

impl SyncConfig {
    fn secrets(&self) -> Secrets {
        let g = self.google.as_ref();
        Secrets {
            passphrase: self.passphrase.clone(),
            refresh_token: g.map(|g| g.refresh_token.clone()).unwrap_or_default(),
            access_token: g.map(|g| g.access_token.clone()).unwrap_or_default(),
        }
    }

    /// Fill what the file doesn't have from `s`.
    fn fill_from(&mut self, s: Secrets) {
        if self.passphrase.is_empty() {
            self.passphrase = s.passphrase;
        }
        if let Some(g) = &mut self.google {
            if g.refresh_token.is_empty() {
                g.refresh_token = s.refresh_token;
            }
            if g.access_token.is_empty() {
                g.access_token = s.access_token;
            }
        }
    }

    /// Without the secrets, for the file.
    fn without_secrets(&self) -> SyncConfig {
        let mut c = self.clone();
        c.passphrase.clear();
        if let Some(g) = &mut c.google {
            g.refresh_token.clear();
            g.access_token.clear();
        }
        c
    }
}

fn dir() -> Result<PathBuf, String> {
    config::config_path().and_then(|p| p.parent().map(Path::to_path_buf)).ok_or_else(|| "no config directory".to_string())
}

fn config_file() -> Result<PathBuf, String> {
    Ok(dir()?.join("sync.toml"))
}

/// Read `path`, taking secrets the file lacks from `store`. A file that
/// still holds secrets (an older version, or the Keychain was unavailable)
/// keeps working and moves to the store on the next save.
fn load_config_with(path: &Path, store: &impl SecretStore) -> SyncConfig {
    let mut cfg: SyncConfig = std::fs::read_to_string(path).ok().and_then(|s| toml::from_str(&s).ok()).unwrap_or_default();
    if let Some(s) = store.get() {
        cfg.fill_from(s);
    }
    cfg
}

/// Secrets to `store` and the rest to `path`. If the store refuses, the
/// secrets stay in the file rather than being lost.
fn save_config_with(path: &Path, store: &impl SecretStore, cfg: &SyncConfig) -> Result<(), String> {
    let secrets = cfg.secrets();
    let file = if secrets.is_empty() {
        store.delete();
        cfg.clone()
    } else if store.set(&secrets).is_ok() {
        cfg.without_secrets()
    } else {
        cfg.clone()
    };
    config::write_toml(path, &file)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

pub fn load_config() -> SyncConfig {
    config_file().map(|p| load_config_with(&p, &Keychain::new())).unwrap_or_default()
}

pub fn save_config(cfg: &SyncConfig) -> Result<(), String> {
    save_config_with(&config_file()?, &Keychain::new(), cfg)
}

/// Sign in to Google Drive; `open` shows the consent page. Returns the account.
pub async fn connect_google(open: impl FnOnce(&str)) -> Result<String, String> {
    let auth = google::authorize(open).await?;
    let mut cfg = load_config();
    let email = auth.email.clone();
    // A different account has its own cloud copy: forget the last sync.
    if cfg.google.as_ref().is_none_or(|g| g.email != auth.email) {
        cfg.base = None;
        cfg.last_synced = None;
    }
    cfg.google = Some(auth);
    save_config(&cfg)?;
    Ok(email)
}

/// Forget the sign-in (and the passphrase). Nothing is deleted in the cloud.
pub fn disconnect() -> Result<(), String> {
    save_config(&SyncConfig::default())
}

/// [`run_in`] for Google Drive and the real config folder; remembers the
/// outcome.
pub async fn run_google(action: Action) -> Result<Report, String> {
    let mut cfg = load_config();
    let auth = cfg.google.clone().ok_or("Not connected to Google Drive")?;
    let mut drive = google::Drive(auth);
    let result = run_in(&dir()?, &mut drive, &cfg.passphrase, cfg.base.as_deref(), action).await;
    // Keep a refreshed access token even when the run failed.
    cfg.google = Some(drive.0);
    if let Ok((_, Some(base))) = &result {
        cfg.base = Some(base.clone());
        if action != Action::Check {
            cfg.last_synced = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok().map(|d| d.as_secs());
        }
    }
    save_config(&cfg)?;
    result.map(|(report, _)| report)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A cloud store in memory.
    #[derive(Default)]
    struct Fake {
        file: Option<(RemoteFile, Vec<u8>)>,
        uploads: usize,
    }

    impl Remote for Fake {
        async fn find(&mut self) -> Result<Option<RemoteFile>, String> {
            Ok(self.file.as_ref().map(|(f, _)| f.clone()))
        }
        async fn download(&mut self, _: &RemoteFile) -> Result<Vec<u8>, String> {
            Ok(self.file.as_ref().unwrap().1.clone())
        }
        async fn upload(&mut self, _: Option<&RemoteFile>, hash: &str, data: &[u8]) -> Result<RemoteFile, String> {
            self.uploads += 1;
            let f = RemoteFile { id: "1".into(), hash: Some(hash.into()), modified: format!("t{}", self.uploads) };
            self.file = Some((f.clone(), data.to_vec()));
            Ok(f)
        }
    }

    fn remote(hash: Option<&str>) -> RemoteFile {
        RemoteFile { id: "1".into(), hash: hash.map(str::to_string), modified: String::new() }
    }

    #[test]
    fn plans() {
        assert_eq!(plan("L", None, None), Plan::Push);
        assert_eq!(plan("L", Some(&remote(Some("L"))), None), Plan::InSync);
        assert_eq!(plan("L2", Some(&remote(Some("B"))), Some("B")), Plan::Push);
        assert_eq!(plan("B", Some(&remote(Some("R2"))), Some("B")), Plan::Pull);
        assert_eq!(plan("L2", Some(&remote(Some("R2"))), Some("B")), Plan::Conflict);
        // Never synced here, but the cloud already has something else.
        assert_eq!(plan("L", Some(&remote(Some("R"))), None), Plan::Conflict);
        // A cloud copy without a fingerprint can't be compared.
        assert_eq!(plan("L", Some(&remote(None)), Some("L")), Plan::Pull);
        assert_eq!(plan("L2", Some(&remote(None)), Some("L")), Plan::Conflict);
    }

    fn setup(tag: &str, theme: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rgrip-sync-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("settings.toml"), format!("theme = \"{theme}\"\n")).unwrap();
        std::fs::write(d.join("connections.toml"), "[[connections]]\nid = \"x\"\npassword = \"pw-secret\"\n").unwrap();
        d
    }

    #[tokio::test]
    async fn two_machines_through_the_cloud() {
        let (mac1, mac2) = (setup("m1", "Dark"), setup("m2", "Light"));
        std::fs::remove_file(mac2.join("connections.toml")).unwrap();
        let mut cloud = Fake::default();

        // First machine: nothing in the cloud yet, so it uploads, encrypted.
        let (r, base1) = run_in(&mac1, &mut cloud, "pass", None, Action::Sync).await.unwrap();
        assert_eq!((r.plan, r.moved), (Plan::Push, Some(Plan::Push)));
        assert!(!String::from_utf8_lossy(&cloud.file.as_ref().unwrap().1).contains("pw-secret"));
        let base1 = base1.unwrap();

        // Second machine has its own different setup: a conflict, nothing touched.
        let (r, base) = run_in(&mac2, &mut cloud, "pass", None, Action::Sync).await.unwrap();
        assert_eq!((r.plan, r.moved, base), (Plan::Conflict, None, None));
        assert_eq!(std::fs::read_to_string(mac2.join("settings.toml")).unwrap(), "theme = \"Light\"\n");

        // Keep the cloud's: pulled, the old one is backed up, and both now agree.
        let (r, base2) = run_in(&mac2, &mut cloud, "pass", None, Action::Pull).await.unwrap();
        assert_eq!(r.moved, Some(Plan::Pull));
        assert_eq!(base2.as_deref(), Some(base1.as_str()));
        assert_eq!(std::fs::read_to_string(mac2.join("settings.toml")).unwrap(), "theme = \"Dark\"\n");
        assert_eq!(std::fs::read_dir(mac2.join("sync-backup")).unwrap().count(), 1);
        let (r, _) = run_in(&mac2, &mut cloud, "pass", base2.as_deref(), Action::Sync).await.unwrap();
        assert_eq!((r.plan, r.moved), (Plan::InSync, None));

        // Mac 2 edits and syncs: pushed. Mac 1 then pulls it.
        std::fs::write(mac2.join("settings.toml"), "theme = \"System\"\n").unwrap();
        let (r, base2) = run_in(&mac2, &mut cloud, "pass", base2.as_deref(), Action::Sync).await.unwrap();
        assert_eq!(r.moved, Some(Plan::Push));
        let (r, base1) = run_in(&mac1, &mut cloud, "pass", Some(&base1), Action::Sync).await.unwrap();
        assert_eq!((r.plan, r.moved), (Plan::Pull, Some(Plan::Pull)));
        assert_eq!(std::fs::read_to_string(mac1.join("settings.toml")).unwrap(), "theme = \"System\"\n");
        assert_eq!(base1, base2);

        // Both edit: a conflict that neither side resolves on its own.
        std::fs::write(mac1.join("settings.toml"), "theme = \"A\"\n").unwrap();
        std::fs::write(mac2.join("settings.toml"), "theme = \"B\"\n").unwrap();
        let (_, base2b) = run_in(&mac2, &mut cloud, "pass", base2.as_deref(), Action::Sync).await.unwrap();
        assert!(base2b.is_some());
        let uploads = cloud.uploads;
        let (r, none) = run_in(&mac1, &mut cloud, "pass", base1.as_deref(), Action::Sync).await.unwrap();
        assert_eq!((r.plan, r.moved, none, cloud.uploads), (Plan::Conflict, None, None, uploads));
        // "Keep this Mac" overwrites the cloud.
        run_in(&mac1, &mut cloud, "pass", base1.as_deref(), Action::Push).await.unwrap();
        assert_eq!(cloud.uploads, uploads + 1);

        // Check never changes anything.
        let (r, _) = run_in(&mac2, &mut cloud, "pass", base2b.as_deref(), Action::Check).await.unwrap();
        assert_eq!((r.plan, r.moved), (Plan::Pull, None));
        assert_eq!(std::fs::read_to_string(mac2.join("settings.toml")).unwrap(), "theme = \"B\"\n");

        // Wrong passphrase: refused, and the local files are left alone.
        let err = run_in(&mac2, &mut cloud, "nope", base2b.as_deref(), Action::Pull).await.unwrap_err();
        assert!(err.contains("Wrong passphrase"), "{err}");
        assert_eq!(std::fs::read_to_string(mac2.join("settings.toml")).unwrap(), "theme = \"B\"\n");
        assert!(run_in(&mac2, &mut cloud, "", None, Action::Push).await.unwrap_err().contains("passphrase"));

        for d in [mac1, mac2] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[test]
    fn backups_are_capped() {
        let d = setup("bk", "Dark");
        let b = Bundle::collect_in(&d).unwrap();
        for _ in 0..8 {
            backup(&d, &b).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(std::fs::read_dir(d.join("sync-backup")).unwrap().count(), KEEP_BACKUPS);
        let _ = std::fs::remove_dir_all(d);
    }

    /// A keychain in memory; `refuse` makes it fail like a locked one.
    #[derive(Default)]
    struct FakeStore {
        held: std::cell::RefCell<Option<Secrets>>,
        refuse: bool,
    }

    impl SecretStore for FakeStore {
        fn get(&self) -> Option<Secrets> {
            self.held.borrow().clone()
        }
        fn set(&self, s: &Secrets) -> Result<(), String> {
            if self.refuse {
                return Err("locked".into());
            }
            *self.held.borrow_mut() = Some(s.clone());
            Ok(())
        }
        fn delete(&self) {
            *self.held.borrow_mut() = None;
        }
    }

    fn sample() -> SyncConfig {
        SyncConfig {
            google: Some(google::GoogleAuth { email: "a@b.c".into(), refresh_token: "rt-secret".into(), access_token: "at-secret".into(), expires_at: 9 }),
            passphrase: "pp-secret".into(),
            base: Some("h".into()),
            last_synced: Some(5),
        }
    }

    #[test]
    fn secrets_go_to_the_store_and_not_the_file() {
        let dir = std::env::temp_dir().join(format!("rgrip-secrets-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("sync.toml");
        let store = FakeStore::default();
        save_config_with(&path, &store, &sample()).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("secret"), "{text}");
        assert!(text.contains("a@b.c") && text.contains("last_synced"));
        assert_eq!(load_config_with(&path, &store), sample());

        // Disconnect: nothing left in either place.
        save_config_with(&path, &store, &SyncConfig::default()).unwrap();
        assert_eq!(store.get(), None);
        assert_eq!(load_config_with(&path, &store), SyncConfig::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_locked_keychain_falls_back_to_the_file() {
        let dir = std::env::temp_dir().join(format!("rgrip-secrets-fallback-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("sync.toml");
        let locked = FakeStore { refuse: true, ..Default::default() };
        save_config_with(&path, &locked, &sample()).unwrap();
        assert!(std::fs::read_to_string(&path).unwrap().contains("pp-secret"));
        assert_eq!(load_config_with(&path, &locked), sample());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_older_file_with_secrets_moves_to_the_store_on_save() {
        let dir = std::env::temp_dir().join(format!("rgrip-secrets-migrate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("sync.toml");
        let old = "passphrase = \"pp-secret\"\nbase = \"h\"\nlast_synced = 5\n\n[google]\nemail = \"a@b.c\"\nrefresh_token = \"rt-secret\"\naccess_token = \"at-secret\"\nexpires_at = 9\n";
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, old).unwrap();
        let store = FakeStore::default();
        let cfg = load_config_with(&path, &store);
        assert_eq!(cfg, sample());
        save_config_with(&path, &store, &cfg).unwrap();
        assert!(!std::fs::read_to_string(&path).unwrap().contains("secret"));
        assert_eq!(load_config_with(&path, &store), sample());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_round_trip_keeps_secrets_private() {
        let cfg = SyncConfig {
            google: Some(google::GoogleAuth { email: "a@b.c".into(), refresh_token: "r".into(), ..Default::default() }),
            passphrase: "pp".into(),
            base: Some("h".into()),
            last_synced: Some(5),
        };
        assert_eq!(toml::from_str::<SyncConfig>(&toml::to_string_pretty(&cfg).unwrap()).unwrap(), cfg);
        assert_eq!(toml::from_str::<SyncConfig>("").unwrap(), SyncConfig::default());
    }
}
