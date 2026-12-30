use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
};

use thandy_api_workbench::{decrypt_bytes, encrypt_bytes};
use uuid::Uuid;

/// Machine-local encrypted secret store. Values are never written to the
/// workspace JSON or SQLite settings: they live in a separate age envelope and
/// are referenced from requests as `{{secret.NAME}}`.
/// Abstraction over the machine keyring so the vault can be tested without
/// touching the real desktop session bus or keyring.
pub trait KeyStore {
    fn lookup(&self, account: &str) -> Result<Option<String>, String>;
    fn store(&self, account: &str, secret: &str) -> Result<(), String>;
    fn backend_name(&self) -> &'static str;
}

#[cfg_attr(test, allow(dead_code))]
struct SystemKeyStore;

impl KeyStore for SystemKeyStore {
    fn lookup(&self, account: &str) -> Result<Option<String>, String> {
        crate::keyring::lookup(account)
    }

    fn store(&self, account: &str, secret: &str) -> Result<(), String> {
        crate::keyring::store(account, secret)
    }

    fn backend_name(&self) -> &'static str {
        crate::keyring::backend_name()
    }
}

#[cfg(test)]
struct DisabledKeyStore;

#[cfg(test)]
impl KeyStore for DisabledKeyStore {
    fn lookup(&self, _account: &str) -> Result<Option<String>, String> {
        Err("keyring disabled in unit tests".to_owned())
    }

    fn store(&self, _account: &str, _secret: &str) -> Result<(), String> {
        Err("keyring disabled in unit tests".to_owned())
    }

    fn backend_name(&self) -> &'static str {
        "test-disabled"
    }
}

#[allow(dead_code)]
pub struct SecretVault {
    directory: PathBuf,
    key: String,
    entries: BTreeMap<String, String>,
    keyring_backend: Option<&'static str>,
}

#[allow(dead_code)]
impl SecretVault {
    pub fn open(directory: impl AsRef<Path>) -> Result<Self, String> {
        #[cfg(test)]
        let store: &dyn KeyStore = &DisabledKeyStore;
        #[cfg(not(test))]
        let store: &dyn KeyStore = &SystemKeyStore;
        Self::open_with_store(directory, store)
    }

    pub fn open_with_store(
        directory: impl AsRef<Path>,
        store: &dyn KeyStore,
    ) -> Result<Self, String> {
        let directory = directory.as_ref().to_path_buf();
        fs::create_dir_all(&directory)
            .map_err(|error| format!("could not create secret directory: {error}"))?;
        let key_path = directory.join("secrets.key");
        let data_path = directory.join("secrets.thandy");
        let vault_bytes = fs::read(&data_path).ok().filter(|bytes| !bytes.is_empty());
        let file_key = fs::read_to_string(&key_path)
            .ok()
            .map(|key| key.trim().to_owned())
            .filter(|key| !key.is_empty());
        let keyring_key = store
            .lookup(crate::keyring::ACCOUNT)
            .ok()
            .flatten()
            .map(|key| key.trim().to_owned())
            .filter(|key| !key.is_empty());

        // Prefer the keyring, but verify it actually opens an existing vault.
        // This keeps a pre-keyring vault readable after the upgrade.
        let mut candidates = Vec::new();
        if let Some(key) = keyring_key.clone() {
            candidates.push((key, true));
        }
        if let Some(key) = file_key.clone()
            && !candidates.iter().any(|(existing, _)| existing == &key)
        {
            candidates.push((key, false));
        }
        let selected = if let Some(bytes) = &vault_bytes {
            candidates
                .into_iter()
                .find(|(key, _)| decrypt_bytes(bytes, key).is_ok())
        } else {
            candidates.into_iter().next()
        };

        let (key, from_keyring) = match selected {
            Some((key, true)) => (key, true),
            Some((key, false)) => (key, false),
            None if vault_bytes.is_some() => {
                return Err(
                    "could not unlock the secret vault with the OS keyring or local key".to_owned(),
                );
            }
            None => {
                let key = format!("{}{}", Uuid::new_v4(), Uuid::new_v4());
                (key, false)
            }
        };

        // Move the key into the OS keyring whenever possible. Only when the
        // keyring rejects the request do we keep the 0600 local fallback.
        let keyring_backend = if from_keyring {
            if key_path.exists() {
                let _ = fs::remove_file(&key_path);
            }
            Some(store.backend_name())
        } else {
            match store.store(crate::keyring::ACCOUNT, &key) {
                Ok(()) => {
                    if key_path.exists() {
                        let _ = fs::remove_file(&key_path);
                    }
                    Some(store.backend_name())
                }
                Err(_) => {
                    write_private(&key_path, key.as_bytes())?;
                    None
                }
            }
        };

        let entries = match vault_bytes {
            Some(bytes) => {
                let plaintext = decrypt_bytes(&bytes, &key)
                    .map_err(|error| format!("could not open secret vault: {error}"))?;
                serde_json::from_slice(&plaintext)
                    .map_err(|error| format!("secret vault is not valid JSON: {error}"))?
            }
            None => BTreeMap::new(),
        };
        Ok(Self {
            directory,
            key,
            entries,
            keyring_backend,
        })
    }

    /// Backend currently protecting the vault key, or `None` for the 0600 file fallback.
    pub fn keyring_backend(&self) -> Option<&'static str> {
        self.keyring_backend
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.entries.keys().map(String::as_str)
    }

    pub fn values(&self) -> impl Iterator<Item = (&str, &str)> {
        self.entries
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.entries.get(name).map(String::as_str)
    }

    pub fn set(&mut self, name: &str, value: &str) -> Result<(), String> {
        let name = validate_name(name)?;
        if value.is_empty() {
            return Err("secret value cannot be empty".to_owned());
        }
        self.entries.insert(name.to_owned(), value.to_owned());
        self.save()
    }

    pub fn remove(&mut self, name: &str) -> Result<(), String> {
        self.entries.remove(name);
        self.save()
    }

    fn save(&self) -> Result<(), String> {
        let plaintext = serde_json::to_vec(&self.entries)
            .map_err(|error| format!("could not serialize secrets: {error}"))?;
        let encrypted = encrypt_bytes(&plaintext, &self.key)
            .map_err(|error| format!("could not encrypt secrets: {error}"))?;
        let path = self.directory.join("secrets.thandy");
        let temporary = self.directory.join("secrets.thandy.tmp");
        write_private(&temporary, &encrypted)?;
        fs::rename(&temporary, &path)
            .map_err(|error| format!("could not replace secret vault: {error}"))?;
        Ok(())
    }
}

fn validate_name(name: &str) -> Result<&str, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("secret name cannot be empty".to_owned());
    }
    if !name
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '-' | '.'))
    {
        return Err(
            "secret names may contain letters, digits, dots, dashes and underscores".to_owned(),
        );
    }
    Ok(name)
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|error| format!("could not write {}: {error}", path.display()))?;
    file.write_all(bytes)
        .map_err(|error| format!("could not write {}: {error}", path.display()))?;
    file.sync_all()
        .map_err(|error| format!("could not flush {}: {error}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    fn temp_directory() -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        std::env::temp_dir().join(format!("thandy-secrets-{nanos}"))
    }

    struct MemoryKeyStore {
        key: std::cell::RefCell<Option<String>>,
        fail: bool,
    }

    impl MemoryKeyStore {
        fn working() -> Self {
            Self {
                key: std::cell::RefCell::new(None),
                fail: false,
            }
        }

        fn failing() -> Self {
            Self {
                key: std::cell::RefCell::new(None),
                fail: true,
            }
        }
    }

    impl KeyStore for MemoryKeyStore {
        fn lookup(&self, _account: &str) -> Result<Option<String>, String> {
            if self.fail {
                return Err("keyring unavailable".to_owned());
            }
            Ok(self.key.borrow().clone())
        }

        fn store(&self, _account: &str, secret: &str) -> Result<(), String> {
            if self.fail {
                return Err("keyring unavailable".to_owned());
            }
            *self.key.borrow_mut() = Some(secret.to_owned());
            Ok(())
        }

        fn backend_name(&self) -> &'static str {
            "memory-keyring"
        }
    }

    #[test]
    fn secrets_are_encrypted_at_rest_and_round_trip() {
        let directory = temp_directory();
        let store = MemoryKeyStore::working();
        let mut vault = SecretVault::open_with_store(&directory, &store).expect("open vault");
        assert!(vault.names().next().is_none());
        vault.set("api_key", "very-secret-value").expect("set");
        assert_eq!(vault.get("api_key"), Some("very-secret-value"));

        let ciphertext = fs::read(directory.join("secrets.thandy")).expect("read vault");
        assert!(
            !ciphertext
                .windows(b"very-secret-value".len())
                .any(|window| window == b"very-secret-value")
        );

        assert_eq!(vault.keyring_backend(), Some("memory-keyring"));
        assert!(
            !directory.join("secrets.key").exists(),
            "keyring-protected vault must not leave a plaintext key file"
        );
        assert!(store.key.borrow().is_some());

        let reopened = SecretVault::open_with_store(&directory, &store).expect("reopen vault");
        assert_eq!(reopened.get("api_key"), Some("very-secret-value"));
        assert_eq!(reopened.values().count(), 1);

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn keyring_failure_falls_back_to_a_private_file_key() {
        let directory = temp_directory();
        let store = MemoryKeyStore::failing();
        let mut vault = SecretVault::open_with_store(&directory, &store).expect("open vault");
        assert_eq!(vault.keyring_backend(), None);
        vault.set("api_key", "fallback-value").expect("set");
        let key_path = directory.join("secrets.key");
        assert!(key_path.exists(), "fallback key file must exist");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&key_path)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        let reopened = SecretVault::open_with_store(&directory, &store).expect("reopen vault");
        assert_eq!(reopened.get("api_key"), Some("fallback-value"));
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn legacy_file_key_is_migrated_into_the_os_keyring() {
        let directory = temp_directory();
        let failing = MemoryKeyStore::failing();
        let mut legacy =
            SecretVault::open_with_store(&directory, &failing).expect("open legacy vault");
        legacy.set("token", "legacy-secret").expect("set");
        drop(legacy);
        let key_path = directory.join("secrets.key");
        assert!(key_path.exists());

        let keyring = MemoryKeyStore::working();
        let migrated = SecretVault::open_with_store(&directory, &keyring).expect("migrate vault");
        assert_eq!(migrated.get("token"), Some("legacy-secret"));
        assert_eq!(migrated.keyring_backend(), Some("memory-keyring"));
        assert!(!key_path.exists(), "legacy key file should be removed");
        assert!(keyring.key.borrow().is_some());

        let reopened =
            SecretVault::open_with_store(&directory, &keyring).expect("reopen migrated vault");
        assert_eq!(reopened.get("token"), Some("legacy-secret"));
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn invalid_names_and_empty_values_are_rejected() {
        let directory = temp_directory();
        let store = MemoryKeyStore::working();
        let mut vault = SecretVault::open_with_store(&directory, &store).expect("open vault");
        assert!(vault.set("", "value").is_err());
        assert!(vault.set("bad name", "value").is_err());
        assert!(vault.set("valid", "").is_err());
        vault.set("valid", "value").expect("valid secret");
        vault.remove("valid").expect("remove");
        assert!(vault.get("valid").is_none());
        let _ = fs::remove_dir_all(directory);
    }
}
