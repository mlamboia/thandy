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
#[allow(dead_code)]
pub struct SecretVault {
    directory: PathBuf,
    key: String,
    entries: BTreeMap<String, String>,
}

#[allow(dead_code)]
impl SecretVault {
    pub fn open(directory: impl AsRef<Path>) -> Result<Self, String> {
        let directory = directory.as_ref().to_path_buf();
        fs::create_dir_all(&directory)
            .map_err(|error| format!("could not create secret directory: {error}"))?;
        let key_path = directory.join("secrets.key");
        let key = match fs::read_to_string(&key_path) {
            Ok(key) if !key.trim().is_empty() => key.trim().to_owned(),
            _ => {
                let key = format!("{}{}", Uuid::new_v4(), Uuid::new_v4());
                write_private(&key_path, key.as_bytes())?;
                key
            }
        };
        let data_path = directory.join("secrets.thandy");
        let entries = match fs::read(&data_path) {
            Ok(bytes) if !bytes.is_empty() => {
                let plaintext = decrypt_bytes(&bytes, &key)
                    .map_err(|error| format!("could not open secret vault: {error}"))?;
                serde_json::from_slice(&plaintext)
                    .map_err(|error| format!("secret vault is not valid JSON: {error}"))?
            }
            _ => BTreeMap::new(),
        };
        Ok(Self {
            directory,
            key,
            entries,
        })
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

    #[test]
    fn secrets_are_encrypted_at_rest_and_round_trip() {
        let directory = temp_directory();
        let mut vault = SecretVault::open(&directory).expect("open vault");
        assert!(vault.names().next().is_none());
        vault.set("api_key", "very-secret-value").expect("set");
        assert_eq!(vault.get("api_key"), Some("very-secret-value"));

        let ciphertext = fs::read(directory.join("secrets.thandy")).expect("read vault");
        assert!(
            !ciphertext
                .windows(b"very-secret-value".len())
                .any(|window| window == b"very-secret-value")
        );

        let reopened = SecretVault::open(&directory).expect("reopen vault");
        assert_eq!(reopened.get("api_key"), Some("very-secret-value"));
        assert_eq!(reopened.values().count(), 1);

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn invalid_names_and_empty_values_are_rejected() {
        let directory = temp_directory();
        let mut vault = SecretVault::open(&directory).expect("open vault");
        assert!(vault.set("", "value").is_err());
        assert!(vault.set("bad name", "value").is_err());
        assert!(vault.set("valid", "").is_err());
        vault.set("valid", "value").expect("valid secret");
        vault.remove("valid").expect("remove");
        assert!(vault.get("valid").is_none());
        let _ = fs::remove_dir_all(directory);
    }
}
