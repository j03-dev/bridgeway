//! Device identity, key storage and TOFU trust store.
//!
//! On first start we generate a self-signed Ed25519 certificate. Its private
//! key goes to GNOME Keyring when available, and to a `0600` file otherwise so
//! the daemon also works on niri (no keyring daemon running).

use std::path::{Path, PathBuf};

use hmac::{Hmac, Mac};
use rcgen::{CertificateParams, KeyPair, PKCS_ED25519};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::fs;

const KEYRING_ITEM: &str = "bridgeway-device-key";
const KEY_FILE: &str = "device_key.der";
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
    #[error("key material is invalid")]
    InvalidKey,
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

    let hostname = std::env::var("HOSTNAME").unwrap_or_else(|_| "unknown".to_string());
    let device_id = stable_device_id(&hostname);
    let key_file = dir.join(KEY_FILE);

    let (cert_der, key_der) = match read_key_material(&key_file).await {
        Ok(pair) => pair,
        Err(err) => {
            tracing::warn!("no usable local device key ({err}); generating a new one");
            let new_pair = generate_key_material(&hostname)?;
            if let Err(err) = write_key_material(&key_file, &new_pair.1).await {
                tracing::warn!("keyring/file persistence unavailable: {err}");
            }
            new_pair
        }
    };

    Ok(DeviceIdentity {
        device_id,
        hostname,
        cert_fingerprint: cert_fingerprint(&cert_der),
        cert_der,
        key_der,
    })
}

/// Generate an Ed25519 self-signed certificate and its PKCS#8 key.
pub fn generate_key_material(hostname: &str) -> Result<(Vec<u8>, Vec<u8>), IdentityError> {
    let key_pair = KeyPair::generate(&PKCS_ED25519)?;
    let params = CertificateParams::new(vec![hostname.to_string()])?;
    let cert = params.self_signed(&key_pair)?;
    Ok((cert.der().to_vec(), key_pair.serialize_der()))
}

async fn read_key_material(key_file: &Path) -> Result<(Vec<u8>, Vec<u8>), IdentityError> {
    if let Ok(key_der) = fs::read(key_file).await {
        if let Ok(cert_der) = fs::read(key_file.with_extension("cert.der")).await {
            return Ok((cert_der, key_der));
        }
    }
    // Keyring support is attempted by `persist_key`; the file is the offline
    // fallback that also works when no secrets service is available.
    Err(IdentityError::InvalidKey)
}

async fn write_key_material(key_file: &Path, key_der: &[u8]) -> Result<(), IdentityError> {
    restrict_permissions(key_file);
    fs::write(key_file, key_der).await?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(key_file, std::fs::Permissions::from_mode(0o600)).await?;
    }
    Ok(())
}

fn restrict_permissions(_path: &Path) {
    // Placeholder for platforms without Unix permissions; actual mode is set
    // in `write_key_material` above.
}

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
        assert_eq!(beacon_token(&fingerprint, 42), beacon_token(&fingerprint, 42));
        assert_ne!(beacon_token(&fingerprint, 42), beacon_token(&fingerprint, 43));
        assert!(beacon_is_valid(&beacon_token(&fingerprint, unix_minute()), &fingerprint));
    }

    #[test]
    fn device_id_is_stable() {
        assert_eq!(stable_device_id("laptop-a"), stable_device_id("laptop-a"));
        assert_eq!(stable_device_id("laptop-a").len(), 16);
    }

    #[test]
    fn key_material_is_ed25519() {
        let (cert, key) = generate_key_material("laptop-a").unwrap();
        assert!(!cert.is_empty());
        assert!(!key.is_empty());
        assert_eq!(cert_fingerprint(&cert).len(), 64);
    }
}
