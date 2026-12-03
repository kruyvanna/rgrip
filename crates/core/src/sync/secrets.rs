//! Where the sync secrets (passphrase and Google tokens) are kept: the macOS
//! Keychain, so they aren't sitting in a file. If the Keychain can't be used
//! they stay in `sync.toml` (private, 0600), as before.

use serde::{Deserialize, Serialize};

/// The secret part of [`super::SyncConfig`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Secrets {
    #[serde(default)]
    pub passphrase: String,
    #[serde(default)]
    pub refresh_token: String,
    #[serde(default)]
    pub access_token: String,
}

impl Secrets {
    pub fn is_empty(&self) -> bool {
        self.passphrase.is_empty() && self.refresh_token.is_empty() && self.access_token.is_empty()
    }
}

/// A place to put one blob of secrets.
pub trait SecretStore {
    fn get(&self) -> Option<Secrets>;
    fn set(&self, secrets: &Secrets) -> Result<(), String>;
    fn delete(&self);
}

/// The login Keychain, as one generic password item.
pub struct Keychain {
    service: String,
}

impl Keychain {
    pub fn new() -> Self {
        Self { service: "dev.rgrip.rgrip.cloud-sync".into() }
    }

    #[cfg(test)]
    fn with_service(service: &str) -> Self {
        Self { service: service.into() }
    }
}

impl Default for Keychain {
    fn default() -> Self {
        Self::new()
    }
}

const ACCOUNT: &str = "secrets";

#[cfg(target_os = "macos")]
impl SecretStore for Keychain {
    fn get(&self) -> Option<Secrets> {
        let bytes = security_framework::passwords::get_generic_password(&self.service, ACCOUNT).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    fn set(&self, secrets: &Secrets) -> Result<(), String> {
        let bytes = serde_json::to_vec(secrets).map_err(|e| e.to_string())?;
        security_framework::passwords::set_generic_password(&self.service, ACCOUNT, &bytes).map_err(|e| format!("Keychain: {e}"))
    }

    fn delete(&self) {
        let _ = security_framework::passwords::delete_generic_password(&self.service, ACCOUNT);
    }
}

#[cfg(not(target_os = "macos"))]
impl SecretStore for Keychain {
    fn get(&self) -> Option<Secrets> {
        let _ = (&self.service, ACCOUNT);
        None
    }
    fn set(&self, _: &Secrets) -> Result<(), String> {
        Err("no keychain on this platform".into())
    }
    fn delete(&self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs a usable login keychain, so run on a Mac with
    /// `cargo test -p rgrip-core -- --ignored keychain`.
    #[test]
    #[ignore]
    #[cfg(target_os = "macos")]
    fn keychain_round_trip() {
        let k = Keychain::with_service(&format!("dev.rgrip.rgrip.test-{}", std::process::id()));
        let s = Secrets { passphrase: "pp".into(), refresh_token: "rt".into(), access_token: "at".into() };
        assert_eq!(k.get(), None);
        k.set(&s).unwrap();
        assert_eq!(k.get(), Some(s.clone()));
        // Replacing works (an update, not a duplicate-item error).
        let s2 = Secrets { passphrase: "new".into(), ..s };
        k.set(&s2).unwrap();
        assert_eq!(k.get(), Some(s2));
        k.delete();
        assert_eq!(k.get(), None);
    }
}
