use std::io::{Read, Write};

use age::secrecy::SecretString;
use serde::{Deserialize, Serialize};
use thandy_action_core::ActionDefinition;
use thiserror::Error;

use crate::{ApiCollection, ApiFolder, ApiRequest, ApiWorkspace};

const FILE_MAGIC: &[u8] = b"THANDY-API-EXPORT\0\x01\n";
const MAX_EXPORT_BYTES: usize = 64 * 1024 * 1024;
const MAX_PLAINTEXT_BYTES: u64 = MAX_EXPORT_BYTES as u64;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExportPackage {
    pub format: String,
    pub schema_version: u32,
    pub content: ExportContent,
}

impl ExportPackage {
    pub fn new(content: ExportContent) -> Self {
        Self {
            format: "thandy-api".to_owned(),
            schema_version: 1,
            content,
        }
    }

    fn validate(&self) -> Result<(), ExportError> {
        if self.format != "thandy-api" || self.schema_version != 1 {
            return Err(ExportError::UnsupportedPackage);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "resource", rename_all = "snake_case")]
pub enum ExportContent {
    Workspace(ApiWorkspace),
    Collection(ApiCollection),
    Folder(ApiFolder),
    Request(ApiRequest),
    Shortcut(ActionDefinition),
    Shortcuts(Vec<ActionDefinition>),
}

/// Serialize an API resource and encrypt it into a Thandy-specific binary envelope.
/// A passphrase makes the file portable between Thandy installations.
pub fn encrypt_export(package: &ExportPackage, passphrase: &str) -> Result<Vec<u8>, ExportError> {
    if passphrase.is_empty() {
        return Err(ExportError::PassphraseRequired);
    }
    package.validate()?;
    let plaintext = serde_json::to_vec(package)?;
    if plaintext.len() > MAX_EXPORT_BYTES {
        return Err(ExportError::ExportTooLarge);
    }

    let recipient = age::scrypt::Recipient::new(SecretString::from(passphrase.to_owned()));
    encrypt_with_recipient(&plaintext, &recipient)
}

pub fn decrypt_export(encrypted: &[u8], passphrase: &str) -> Result<ExportPackage, ExportError> {
    if passphrase.is_empty() {
        return Err(ExportError::PassphraseRequired);
    }
    if encrypted.len() > MAX_EXPORT_BYTES || !encrypted.starts_with(FILE_MAGIC) {
        return Err(ExportError::NotAThandyExport);
    }

    let payload = &encrypted[FILE_MAGIC.len()..];
    let decryptor =
        age::Decryptor::new(payload).map_err(|_| ExportError::DamagedOrWrongPassphrase)?;
    if !decryptor.is_scrypt() {
        return Err(ExportError::UnsupportedEncryption);
    }
    let identity = age::scrypt::Identity::new(SecretString::from(passphrase.to_owned()));
    let reader = decryptor
        .decrypt(std::iter::once(&identity as &dyn age::Identity))
        .map_err(|_| ExportError::DamagedOrWrongPassphrase)?;
    let mut plaintext = Vec::new();
    reader
        .take(MAX_PLAINTEXT_BYTES + 1)
        .read_to_end(&mut plaintext)
        .map_err(|_| ExportError::DamagedOrWrongPassphrase)?;
    if plaintext.len() > MAX_EXPORT_BYTES {
        return Err(ExportError::ExportTooLarge);
    }

    let package: ExportPackage = serde_json::from_slice(&plaintext)?;
    package.validate()?;
    Ok(package)
}

/// Encrypt arbitrary local data (for example the secret vault) with the same
/// passphrase envelope used by exports. The envelope is authenticated and
/// bounded to 64 MiB.
pub fn encrypt_bytes(plaintext: &[u8], passphrase: &str) -> Result<Vec<u8>, ExportError> {
    if passphrase.is_empty() {
        return Err(ExportError::PassphraseRequired);
    }
    if plaintext.len() > MAX_EXPORT_BYTES {
        return Err(ExportError::ExportTooLarge);
    }
    let recipient = age::scrypt::Recipient::new(SecretString::from(passphrase.to_owned()));
    encrypt_with_recipient(plaintext, &recipient)
}

pub fn decrypt_bytes(encrypted: &[u8], passphrase: &str) -> Result<Vec<u8>, ExportError> {
    if passphrase.is_empty() {
        return Err(ExportError::PassphraseRequired);
    }
    if encrypted.len() > MAX_EXPORT_BYTES || !encrypted.starts_with(FILE_MAGIC) {
        return Err(ExportError::NotAThandyExport);
    }
    let payload = &encrypted[FILE_MAGIC.len()..];
    let decryptor =
        age::Decryptor::new(payload).map_err(|_| ExportError::DamagedOrWrongPassphrase)?;
    if !decryptor.is_scrypt() {
        return Err(ExportError::UnsupportedEncryption);
    }
    let identity = age::scrypt::Identity::new(SecretString::from(passphrase.to_owned()));
    let reader = decryptor
        .decrypt(std::iter::once(&identity as &dyn age::Identity))
        .map_err(|_| ExportError::DamagedOrWrongPassphrase)?;
    let mut plaintext = Vec::new();
    reader
        .take(MAX_PLAINTEXT_BYTES + 1)
        .read_to_end(&mut plaintext)
        .map_err(|_| ExportError::DamagedOrWrongPassphrase)?;
    if plaintext.len() > MAX_EXPORT_BYTES {
        return Err(ExportError::ExportTooLarge);
    }
    Ok(plaintext)
}

fn encrypt_with_recipient(
    plaintext: &[u8],
    recipient: &impl age::Recipient,
) -> Result<Vec<u8>, ExportError> {
    let encryptor =
        age::Encryptor::with_recipients(std::iter::once(recipient as &dyn age::Recipient))?;
    let mut ciphertext = Vec::new();
    {
        let mut writer = encryptor.wrap_output(&mut ciphertext)?;
        writer.write_all(plaintext)?;
        writer.finish()?;
    }
    let mut output = Vec::with_capacity(FILE_MAGIC.len() + ciphertext.len());
    output.extend_from_slice(FILE_MAGIC);
    output.extend_from_slice(&ciphertext);
    Ok(output)
}

#[derive(Debug, Error)]
pub enum ExportError {
    #[error("an export passphrase is required")]
    PassphraseRequired,
    #[error("file is not a supported Thandy API export")]
    NotAThandyExport,
    #[error("export encryption type is not supported")]
    UnsupportedEncryption,
    #[error("the export is damaged or the passphrase is incorrect")]
    DamagedOrWrongPassphrase,
    #[error("unsupported Thandy export package version")]
    UnsupportedPackage,
    #[error("export package exceeds the 64 MiB limit")]
    ExportTooLarge,
    #[error(transparent)]
    AgeEncrypt(#[from] age::EncryptError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

#[cfg(test)]
mod tests {
    use super::*;
    use thandy_action_core::ActionDefinition;

    #[test]
    fn saved_shortcuts_have_distinct_single_and_all_export_packages() {
        let single =
            ExportPackage::new(ExportContent::Shortcut(ActionDefinition::new("Translate")));
        let all = ExportPackage::new(ExportContent::Shortcuts(vec![
            ActionDefinition::new("Translate"),
            ActionDefinition::new("Summarize"),
        ]));
        for package in [single, all] {
            let bytes = serde_json::to_vec(&package).expect("serialize shortcuts");
            let decoded: ExportPackage =
                serde_json::from_slice(&bytes).expect("deserialize shortcuts");
            assert_eq!(decoded, package);
        }
    }

    #[test]
    fn export_is_encrypted_and_round_trips_through_thandy_reader() {
        let package = ExportPackage::new(ExportContent::Request(ApiRequest::new("Get users")));
        let encrypted = encrypt_export(&package, "a long test passphrase").expect("encrypt export");

        assert!(encrypted.starts_with(FILE_MAGIC));
        assert!(
            !encrypted
                .windows(b"Get users".len())
                .any(|window| window == b"Get users")
        );
        assert_eq!(
            decrypt_export(&encrypted, "a long test passphrase").expect("decrypt Thandy export"),
            package
        );
        assert!(matches!(
            decrypt_export(&encrypted, "incorrect passphrase"),
            Err(ExportError::DamagedOrWrongPassphrase)
        ));
    }

    #[test]
    fn export_requires_thandy_header_and_nonempty_password() {
        assert!(matches!(
            decrypt_export(b"plain json", "password"),
            Err(ExportError::NotAThandyExport)
        ));
        assert!(matches!(
            encrypt_export(
                &ExportPackage::new(ExportContent::Request(ApiRequest::new("Request"))),
                ""
            ),
            Err(ExportError::PassphraseRequired)
        ));
    }

    #[test]
    fn generic_encryption_round_trips_and_rejects_wrong_keys() {
        let encrypted = encrypt_bytes(b"api_key=secret", "vault-key").expect("encrypt vault");
        assert!(
            !encrypted
                .windows(12)
                .any(|window| window == b"api_key=secr")
        );
        assert_eq!(
            decrypt_bytes(&encrypted, "vault-key").expect("decrypt vault"),
            b"api_key=secret"
        );
        assert!(matches!(
            decrypt_bytes(&encrypted, "wrong-key"),
            Err(ExportError::DamagedOrWrongPassphrase)
        ));
        assert!(matches!(
            decrypt_bytes(b"plain", "vault-key"),
            Err(ExportError::NotAThandyExport)
        ));
    }
}
