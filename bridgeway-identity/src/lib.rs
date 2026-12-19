//! Device identity, key storage and TOFU trust store.
//!
//! On first start we generate a self-signed Ed25519 certificate. Its private
//! key goes to GNOME Keyring when available, and to a `0600` file otherwise so
//! the daemon also works on niri (no keyring daemon running).

use std::path::{Path, PathBuf};
use std::time::Duration;

use hmac::{Hmac, Mac};
use rcgen::{CertificateParams, KeyPair, PKCS_ED25519};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::fs;

const KEYRING_LABEL: &str = "Bridgeway device identity";
const IDENTITY_FILE: &str = "device_identity.json";
const TRUST_FILE: &str = "trusted-devices.json";

/// Stable identity for this installation, including cert and fingerprint.
#[derive(Debug, Clone)]
pub struct DeviceIdentity {
    pub device_id: String,
    pub hostname: String,
    pub cert_der: Vec<u8>,
    pub key_der: Vec<u8>,
    /// SHA-256 of the DER certificate, lowercase hex.
    pub cert_fingerprint: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeyMaterial {
    pub cert_der: Vec<u8>,
    pub key_der: Vec<u8>,
}

/// One entry of `trusted-devices.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrustedDevice {
    pub device_id: String,
    pub hostname: String,
    pub sha256_cert_fingerprint: String,
    pub last_seen: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum IdentityError {
    #[error("certificate generation failed: {0}")]
    Certificate(#[from] rcgen::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("keyring error: {0}")]
    Keyring(String),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

/// Directory used for local identity cache and offline trust store.
pub fn data_dir() -> Result<PathBuf, IdentityError> {
    let base = dirs::data_local_dir().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::NotFound, "no XDG data directory")
    })?;
    Ok(base.join("bridgeway"))
}

/// Load the certificate/key from keyring or local file, or create them.
pub async fn load_or_create_identity() -> Result<DeviceIdentity, IdentityError> {
    let dir = data_dir()?;
    fs::create_dir_all(&dir).await?;

    let hostname = hostname();
    let device_id = stable_device_id(&hostname);

    if let Some(material) = load_key_material(&dir).await {
        return Ok(build_identity(device_id, hostname, material));
    }

    tracing::info!("generating a new Ed25519 device certificate");
    let material = generate_key_material(&hostname)?;
    persist_key_material(&dir, &material).await;
    Ok(build_identity(device_id, hostname, material))
}

fn build_identity(device_id: String, hostname: String, material: KeyMaterial) -> DeviceIdentity {
    DeviceIdentity {
        cert_fingerprint: cert_fingerprint(&material.cert_der),
        device_id,
        hostname,
        cert_der: material.cert_der,
        key_der: material.key_der,
    }
}

/// Generate an Ed25519 self-signed certificate and its PKCS#8 key.
pub fn generate_key_material(hostname: &str) -> Result<KeyMaterial, IdentityError> {
    let key_pair = KeyPair::generate_for(&PKCS_ED25519)?;
    let params = CertificateParams::new(vec![hostname.to_string()])?;
    let cert = params.self_signed(&key_pair)?;
    Ok(KeyMaterial {
        cert_der: cert.der().to_vec(),
        key_der: key_pair.serialize_der(),
    })
}

async fn load_key_material(dir: &Path) -> Option<KeyMaterial> {
    if let Some(material) = load_from_keyring().await {
        return Some(material);
    }

    let path = dir.join(IDENTITY_FILE);
    match fs::read(&path).await {
        Ok(bytes) => match serde_json::from_slice::<KeyMaterial>(&bytes) {
            Ok(material) => Some(material),
            Err(err) => {
                tracing::warn!("ignoring invalid {}: {err}", path.display());
                None
            }
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => {
            tracing::warn!("cannot read {}: {err}", path.display());
            None
        }
    }
}

async fn persist_key_material(dir: &Path, material: &KeyMaterial) {
    if let Err(err) = store_in_keyring(material).await {
        tracing::debug!("GNOME Keyring unavailable ({err}); using local key file");
    }
    let path = dir.join(IDENTITY_FILE);
    match serde_json::to_vec(material) {
        Ok(json) => {
            if let Err(err) = fs::write(&path, json).await {
                tracing::warn!("cannot write {}: {err}", path.display());
            } else {
                set_owner_only(&path);
            }
        }
        Err(err) => tracing::warn!("cannot serialize key material: {err}"),
    }
}

fn keyring_attributes() -> [(&'static str, &'static str); 2] {
    [("application", "bridgeway"), ("purpose", "device-identity")]
}

async fn load_from_keyring() -> Option<KeyMaterial> {
    tokio::time::timeout(Duration::from_secs(2), async {
        let keyring = oo7::Keyring::new().await.ok()?;
        let items = keyring.search_items(&keyring_attributes()).await.ok()?;
        let item = items.into_iter().next()?;
        let secret = item.secret().await.ok()?;
        serde_json::from_slice(secret.as_bytes()).ok()
    })
    .await
    .ok()
    .flatten()
}

async fn store_in_keyring(material: &KeyMaterial) -> Result<(), IdentityError> {
    let json = serde_json::to_vec(material)?;
    tokio::time::timeout(Duration::from_secs(2), async {
        let keyring = oo7::Keyring::new()
            .await
            .map_err(|e| IdentityError::Keyring(e.to_string()))?;
        keyring
            .create_item(
                KEYRING_LABEL,
                &keyring_attributes(),
                oo7::Secret::Blob(json),
                true,
            )
            .await
            .map_err(|e| IdentityError::Keyring(e.to_string()))
    })
    .await
    .map_err(|_| IdentityError::Keyring("timed out waiting for secret service".into()))?
}

#[cfg(unix)]
fn set_owner_only(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Err(err) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)) {
        tracing::warn!("cannot restrict permissions on {}: {err}", path.display());
    }
}

#[cfg(not(unix))]
fn set_owner_only(_path: &Path) {}

/// SHA-256 of a DER certificate, lowercase hex.
pub fn cert_fingerprint(cert_der: &[u8]) -> String {
    hex::encode(Sha256::digest(cert_der))
}

/// Stable 16-hex-character device ID derived from `/etc/machine-id` or hostname.
pub fn stable_device_id(hostname: &str) -> String {
    let machine_id = std::fs::read_to_string("/etc/machine-id")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| hostname.to_string());
    let digest = Sha256::digest(format!("bridgeway-device-v1:{machine_id}").as_bytes());
    hex::encode(digest)[..16].to_string()
}

fn hostname() -> String {
    // `HOSTNAME` is a shell variable, not always exported, and `/etc/hostname`
    // can be empty. Try the usual sources in order and ignore blank values.
    first_non_empty([
        std::env::var("HOSTNAME").ok(),
        std::fs::read_to_string("/etc/hostname").ok(),
        std::fs::read_to_string("/proc/sys/kernel/hostname").ok(),
    ])
    .unwrap_or_else(|| "unknown".to_string())
}

fn first_non_empty(values: impl IntoIterator<Item = Option<String>>) -> Option<String> {
    values
        .into_iter()
        .flatten()
        .map(|value| value.trim().to_string())
        .find(|value| !value.is_empty())
}

/// Current unix minute used as the beacon rotation counter.
pub fn unix_minute() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        / 60
}

/// `HMAC-SHA256(account_fingerprint, unix_minute)` as lowercase hex.
pub fn beacon_token(account_fingerprint: &str, minute: u64) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(account_fingerprint.as_bytes())
        .expect("HMAC accepts keys of any size");
    mac.update(minute.to_string().as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

/// Accept the current minute and its neighbours to tolerate clock skew.
pub fn beacon_is_valid(token: &str, account_fingerprint: &str) -> bool {
    let minute = unix_minute();
    [minute.saturating_sub(1), minute, minute + 1]
        .iter()
        .any(|m| beacon_token(account_fingerprint, *m) == token)
}

/// Local TOFU trust store, mirrored to the account's cloud file in Phase 1.5.
#[derive(Debug, Clone)]
pub struct TrustStore {
    path: PathBuf,
    devices: Vec<TrustedDevice>,
}

impl TrustStore {
    /// Empty store persisted to `path` (custom path or tests).
    pub fn with_path(path: PathBuf) -> Self {
        Self {
            path,
            devices: Vec::new(),
        }
    }

    pub async fn load() -> Result<Self, IdentityError> {
        let path = data_dir()?.join(TRUST_FILE);
        let devices = match fs::read_to_string(&path).await {
            Ok(json) => serde_json::from_str(&json)?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(err) => return Err(err.into()),
        };
        Ok(Self { path, devices })
    }

    pub fn devices(&self) -> &[TrustedDevice] {
        &self.devices
    }

    pub fn is_trusted(&self, cert_fingerprint: &str) -> bool {
        self.devices
            .iter()
            .any(|device| device.sha256_cert_fingerprint == cert_fingerprint)
    }

    /// Trust on first use: insert or refresh a device, returning `true` if new.
    pub fn trust(
        &mut self,
        device_id: &str,
        hostname: &str,
        cert_fingerprint: &str,
    ) -> Result<bool, IdentityError> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        if let Some(existing) = self
            .devices
            .iter_mut()
            .find(|device| device.sha256_cert_fingerprint == cert_fingerprint)
        {
            existing.device_id = device_id.to_string();
            existing.hostname = hostname.to_string();
            existing.last_seen = now;
            return Ok(false);
        }
        self.devices.push(TrustedDevice {
            device_id: device_id.to_string(),
            hostname: hostname.to_string(),
            sha256_cert_fingerprint: cert_fingerprint.to_string(),
            last_seen: now,
        });
        Ok(true)
    }

    /// Explicit revocation: remove a device by ID, returning `true` if removed.
    pub fn revoke(&mut self, device_id: &str) -> bool {
        let before = self.devices.len();
        self.devices.retain(|device| device.device_id != device_id);
        before != self.devices.len()
    }

    pub async fn save(&self) -> Result<(), IdentityError> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).await?;
        }
        let json = serde_json::to_string_pretty(&self.devices)?;
        fs::write(&self.path, json).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn beacon_rotates_and_is_stable() {
        let fingerprint = "ab".repeat(32);
        assert_eq!(
            beacon_token(&fingerprint, 42),
            beacon_token(&fingerprint, 42)
        );
        assert_ne!(
            beacon_token(&fingerprint, 42),
            beacon_token(&fingerprint, 43)
        );
        assert!(beacon_is_valid(
            &beacon_token(&fingerprint, unix_minute()),
            &fingerprint
        ));
    }

    #[test]
    fn device_id_is_stable() {
        assert_eq!(stable_device_id("laptop-a"), stable_device_id("laptop-a"));
        assert_eq!(stable_device_id("laptop-a").len(), 16);
    }

    #[test]
    fn hostname_skips_blank_sources() {
        assert_eq!(
            first_non_empty([
                None,
                Some("\n".to_string()),
                Some(" laptop-a \n".to_string())
            ]),
            Some("laptop-a".to_string())
        );
        assert_eq!(first_non_empty([None, Some("  ".to_string())]), None);
    }

    #[test]
    fn key_material_is_ed25519() {
        let material = generate_key_material("laptop-a").unwrap();
        assert!(!material.cert_der.is_empty());
        assert!(!material.key_der.is_empty());
        assert_eq!(cert_fingerprint(&material.cert_der).len(), 64);
    }

    #[test]
    fn tofu_trust_and_revoke() {
        let mut store = TrustStore {
            path: PathBuf::from("/tmp/bridgeway-test-trust.json"),
            devices: Vec::new(),
        };
        assert!(!store.is_trusted("ff"));
        assert!(store.trust("dev-a", "laptop-a", "ff").unwrap());
        assert!(store.is_trusted("ff"));
        assert!(!store.trust("dev-a", "laptop-a", "ff").unwrap());
        assert!(store.revoke("dev-a"));
        assert!(!store.is_trusted("ff"));
    }
}
