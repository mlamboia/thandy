//! Capability scopes, token hashing, redaction and secret-vault helpers.

use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
};

use serde_json::Value;
use sha2::{Digest, Sha256};
use thandy_api_workbench::{decrypt_bytes, encrypt_bytes};
use uuid::Uuid;

pub const SCOPES: &[&str] = &[
    "read",
    "write",
    "execute",
    "secrets:write",
    "export",
    "webhooks",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scopes(pub Vec<String>);

impl Scopes {
    pub fn all() -> Self {
        Self(SCOPES.iter().map(|scope| (*scope).to_owned()).collect())
    }

    pub fn read_only() -> Self {
        Self(vec!["read".to_owned()])
    }

    pub fn parse(input: &str) -> Result<Self, String> {
        if input.trim().is_empty() {
            return Ok(Self::all());
        }
        let mut scopes = Vec::new();
        for raw in input.split([',', ' ', ';']) {
            let scope = raw.trim();
            if scope.is_empty() {
                continue;
            }
            if scope == "all" {
                return Ok(Self::all());
            } else if !SCOPES.contains(&scope) {
                return Err(format!(
                    "unknown MCP scope '{scope}'; expected one of {}",
                    SCOPES.join(", ")
                ));
            }
            if !scopes.iter().any(|existing: &String| existing == scope) {
                scopes.push(scope.to_owned());
            }
        }
        if scopes.is_empty() {
            return Err("at least one MCP scope is required".to_owned());
        }
        Ok(Self(scopes))
    }

    pub fn has(&self, scope: &str) -> bool {
        self.0.iter().any(|candidate| candidate == scope)
    }

    pub fn require(&self, scope: &str) -> Result<(), String> {
        if self.has(scope) {
            Ok(())
        } else {
            Err(format!("missing MCP capability '{scope}'"))
        }
    }

    pub fn require_all(&self, required: &[&str]) -> Result<(), String> {
        for scope in required {
            self.require(scope)?;
        }
        Ok(())
    }

    pub fn intersect(&self, allowed: &Scopes) -> Scopes {
        Scopes(
            self.0
                .iter()
                .filter(|scope| allowed.has(scope))
                .cloned()
                .collect(),
        )
    }
}

pub fn hash_token(token: &str) -> String {
    let digest = Sha256::digest(token.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn generate_token() -> String {
    format!("thm_{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

pub fn generate_session_id() -> String {
    format!("mcp-{}", Uuid::new_v4())
}

/// Known secret values gathered from workspace variables and the encrypted vault.
#[derive(Debug, Default, Clone)]
pub struct Redactor {
    secrets: Vec<String>,
}

impl Redactor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_secret(&mut self, value: impl Into<String>) {
        let value = value.into();
        if !value.is_empty() && !self.secrets.contains(&value) {
            self.secrets.push(value);
        }
    }

    pub fn extend(&mut self, values: impl IntoIterator<Item = String>) {
        for value in values {
            self.add_secret(value);
        }
    }

    pub fn redact_text(&self, text: &str) -> String {
        let mut output = text.to_owned();
        for secret in &self.secrets {
            if secret.len() >= 3 {
                output = output.replace(secret, "[REDACTED]");
            }
        }
        output
    }

    pub fn redact_value(&self, value: &mut Value) {
        redact_value(value, None, self);
    }

    pub fn redacted_copy(&self, value: &Value) -> Value {
        let mut copy = value.clone();
        self.redact_value(&mut copy);
        copy
    }
}

pub fn is_sensitive_key(key: &str) -> bool {
    let normalized = key.to_ascii_lowercase().replace(['-', '_'], "");
    normalized == "authorization"
        || normalized == "proxyauthorization"
        || normalized == "cookie"
        || normalized == "setcookie"
        || normalized.contains("password")
        || normalized.contains("passphrase")
        || normalized.contains("secret")
        || normalized.ends_with("token")
        || normalized.contains("apikey")
}

fn redact_value(value: &mut Value, key: Option<&str>, redactor: &Redactor) {
    match value {
        Value::Object(object) => {
            let is_secret_variable = object.get("secret").and_then(Value::as_bool) == Some(true);
            let header_name = object
                .get("name")
                .and_then(Value::as_str)
                .map(str::to_owned);
            for (child_key, child) in object.iter_mut() {
                if child_key == "value"
                    && (is_secret_variable
                        || header_name.as_deref().is_some_and(is_sensitive_key)
                        || key.is_some_and(is_sensitive_key))
                    && child.is_string()
                {
                    *child = Value::String("[REDACTED]".to_owned());
                    continue;
                }
                redact_value(child, Some(child_key), redactor);
            }
        }
        Value::Array(items) => {
            for item in items {
                redact_value(item, key, redactor);
            }
        }
        Value::String(text) => {
            let normalized_key = key.map(|key| key.to_ascii_lowercase().replace(['-', '_'], ""));
            let key_is_sensitive = normalized_key.as_deref().is_some_and(is_sensitive_key);
            if key_is_sensitive && !text.is_empty() && !text.starts_with("{{") {
                *text = "[REDACTED]".to_owned();
            } else {
                let redacted = redactor.redact_text(text);
                if redacted != *text {
                    *text = redacted;
                }
            }
        }
        _ => {}
    }
}

/// Redact a list of variables: secret values never leave the server.
pub fn redact_variables(variables: &[Value]) -> Vec<Value> {
    variables
        .iter()
        .map(|variable| {
            let mut copy = variable.clone();
            if let Some(object) = copy.as_object_mut()
                && object.get("secret").and_then(Value::as_bool) == Some(true)
            {
                object.insert("value".to_owned(), Value::String("[REDACTED]".to_owned()));
            }
            copy
        })
        .collect()
}

/// Compatible with the desktop `SecretVault`: age-encrypted JSON keyed by a
/// random local key stored with mode 0600.
pub struct SecretVault {
    directory: PathBuf,
    key: String,
    entries: BTreeMap<String, String>,
}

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
        let name = validate_secret_name(name)?;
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

pub fn validate_secret_name(name: &str) -> Result<&str, String> {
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
    use super::*;

    #[test]
    fn scopes_parse_and_enforce() {
        assert_eq!(Scopes::parse("read").unwrap().0, vec!["read"]);
        assert!(Scopes::parse("read, write").unwrap().has("write"));
        assert!(Scopes::parse("root").is_err());
        let read = Scopes::read_only();
        assert!(read.require("read").is_ok());
        assert!(read.require("write").is_err());
        let all = Scopes::all();
        assert_eq!(
            Scopes::parse("read,execute").unwrap().intersect(&all).0,
            vec!["read", "execute"]
        );
    }

    #[test]
    fn redaction_hides_secret_variables_values_and_headers() {
        let mut redactor = Redactor::new();
        redactor.add_secret("super-secret-value");
        let mut value = serde_json::json!({
            "variables": [
                {"name": "token", "value": "plain-literal", "secret": true},
                {"name": "host", "value": "example.com", "secret": false}
            ],
            "headers": [
                {"name": "Authorization", "value": "Bearer abc"},
                {"name": "X-Trace", "value": "echo super-secret-value"}
            ],
            "auth": {"type": "bearer", "token": "abc"}
        });
        redactor.redact_value(&mut value);
        assert_eq!(value["variables"][0]["value"], "[REDACTED]");
        assert_eq!(value["variables"][1]["value"], "example.com");
        assert_eq!(value["headers"][0]["value"], "[REDACTED]");
        assert!(
            value["headers"][1]["value"]
                .as_str()
                .unwrap()
                .contains("[REDACTED]")
        );
        assert_eq!(value["auth"]["token"], "[REDACTED]");
    }

    #[test]
    fn vault_is_encrypted_and_round_trips() {
        let directory = std::env::temp_dir().join(format!("thandy-mcp-vault-{}", Uuid::new_v4()));
        let mut vault = SecretVault::open(&directory).expect("open vault");
        vault.set("api_key", "very-secret").expect("set");
        let ciphertext = fs::read(directory.join("secrets.thandy")).expect("read");
        assert!(
            !ciphertext
                .windows(b"very-secret".len())
                .any(|window| window == b"very-secret")
        );
        let reopened = SecretVault::open(&directory).expect("reopen");
        assert_eq!(reopened.get("api_key"), Some("very-secret"));
        let _ = fs::remove_dir_all(directory);
    }
}
