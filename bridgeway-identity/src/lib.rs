//! Device identity, key storage and TOFU trust store.
//!
//! On first start we generate a self-signed Ed25519 certificate. Its private
//! key goes to GNOME Keyring when available, and to a `0600` file otherwise so
//! the daemon also works in sessions without a keyring daemon (bare niri,
//! minimal/headless).

use std::collections::HashSet;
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

/// Explicit revocation marker, retained so it can propagate through sync.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Revocation {
    pub device_id: String,
    pub revoked_at: u64,
}

/// Cloud/local trust registry document. The `devices` entries keep the
/// documented `{ device_id, hostname, sha256_cert_fingerprint, last_seen }`
/// shape; `revoked` carries tombstones so deletion wins over stale peers.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrustDocument {
    #[serde(default = "default_schema_version")]
    pub version: u32,
    #[serde(default)]
    pub devices: Vec<TrustedDevice>,
    #[serde(default)]
    pub revoked: Vec<Revocation>,
}

fn default_schema_version() -> u32 {
    1
}

impl Default for TrustDocument {
    fn default() -> Self {
        Self {
            version: default_schema_version(),
            devices: Vec::new(),
            revoked: Vec::new(),
        }
    }
}

/// Result of merging a remote trust document into the local store.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MergeStats {
    pub added: usize,
    pub updated: usize,
    pub revoked: usize,
    pub conflicts: usize,
    pub changed: bool,
}

/// Outcome of TOFU trust on a peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustOutcome {
    Added,
    Updated,
    RejectedRevoked,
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
    // Prefer the machine's configured local name over a possibly network-derived
    // shell HOSTNAME value, and ignore blank sources.
    first_non_empty([
        std::fs::read_to_string("/etc/hostname").ok(),
        std::fs::read_to_string("/proc/sys/kernel/hostname").ok(),
        std::env::var("HOSTNAME").ok(),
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
    revoked: Vec<Revocation>,
}

impl TrustStore {
    /// Empty store persisted to `path` (custom path or tests).
    pub fn with_path(path: PathBuf) -> Self {
        Self {
            path,
            devices: Vec::new(),
            revoked: Vec::new(),
        }
    }

    /// Build a store from an explicit document (tests and migration).
    pub fn with_document(path: PathBuf, document: TrustDocument) -> Self {
        Self {
            path,
            devices: document.devices,
            revoked: document.revoked,
        }
    }

    pub async fn load() -> Result<Self, IdentityError> {
        let path = data_dir()?.join(TRUST_FILE);
        let contents = match fs::read_to_string(&path).await {
            Ok(contents) => contents,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::with_path(path));
            }
            Err(err) => return Err(err.into()),
        };
        let document: TrustDocument = if contents.trim_start().starts_with('[') {
            // Backward compatibility with the Phase 1 plain array format.
            TrustDocument {
                devices: serde_json::from_str(&contents)?,
                ..TrustDocument::default()
            }
        } else {
            serde_json::from_str(&contents)?
        };
        Ok(Self::with_document(path, document))
    }

    pub fn devices(&self) -> &[TrustedDevice] {
        &self.devices
    }

    pub fn revocations(&self) -> &[Revocation] {
        &self.revoked
    }

    /// Full document used for local persistence and cloud sync.
    pub fn document(&self) -> TrustDocument {
        TrustDocument {
            version: default_schema_version(),
            devices: self.devices.clone(),
            revoked: self.revoked.clone(),
        }
    }

    pub fn is_trusted(&self, cert_fingerprint: &str) -> bool {
        self.devices
            .iter()
            .any(|device| device.sha256_cert_fingerprint == cert_fingerprint)
    }

    pub fn is_revoked(&self, device_id: &str) -> bool {
        self.revoked
            .iter()
            .any(|entry| entry.device_id == device_id)
    }

    /// Trust on first use: insert or refresh a device.
    pub fn trust(
        &mut self,
        device_id: &str,
        hostname: &str,
        cert_fingerprint: &str,
    ) -> Result<TrustOutcome, IdentityError> {
        if self.is_revoked(device_id) {
            return Ok(TrustOutcome::RejectedRevoked);
        }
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
            return Ok(TrustOutcome::Updated);
        }
        self.devices.push(TrustedDevice {
            device_id: device_id.to_string(),
            hostname: hostname.to_string(),
            sha256_cert_fingerprint: cert_fingerprint.to_string(),
            last_seen: now,
        });
        Ok(TrustOutcome::Added)
    }

    /// Explicit revocation: remove a device by ID and retain a tombstone.
    pub fn revoke(&mut self, device_id: &str) -> bool {
        let before = self.devices.len();
        self.devices.retain(|device| device.device_id != device_id);
        if before == self.devices.len() {
            return false;
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        match self
            .revoked
            .iter_mut()
            .find(|entry| entry.device_id == device_id)
        {
            Some(existing) => existing.revoked_at = existing.revoked_at.max(now),
            None => self.revoked.push(Revocation {
                device_id: device_id.to_string(),
                revoked_at: now,
            }),
        }
        true
    }

    /// Merge a remote trust document into this store.
    ///
    /// Conflict rules:
    /// - revocations are sticky and always win over device entries;
    /// - devices are keyed by `device_id`; a certificate fingerprint mismatch
    ///   is reported as a conflict and the local (already-trusted) entry wins;
    /// - same fingerprint entries keep the highest `last_seen`.
    pub fn merge_remote(&mut self, remote: &TrustDocument) -> MergeStats {
        let mut stats = MergeStats::default();

        for revocation in &remote.revoked {
            match self
                .revoked
                .iter_mut()
                .find(|entry| entry.device_id == revocation.device_id)
            {
                Some(existing) if revocation.revoked_at > existing.revoked_at => {
                    existing.revoked_at = revocation.revoked_at;
                    stats.changed = true;
                }
                Some(_) => {}
                None => {
                    self.revoked.push(revocation.clone());
                    stats.changed = true;
                }
            }
        }

        let revoked_ids: HashSet<&str> = self
            .revoked
            .iter()
            .map(|entry| entry.device_id.as_str())
            .collect();
        let before = self.devices.len();
        self.devices
            .retain(|device| !revoked_ids.contains(device.device_id.as_str()));
        let removed = before - self.devices.len();
        if removed > 0 {
            stats.revoked += removed;
            stats.changed = true;
        }

        for device in &remote.devices {
            if revoked_ids.contains(device.device_id.as_str()) {
                continue;
            }
            if let Some(local) = self
                .devices
                .iter_mut()
                .find(|entry| entry.device_id == device.device_id)
            {
                if local.sha256_cert_fingerprint != device.sha256_cert_fingerprint {
                    stats.conflicts += 1;
                    tracing::warn!(
                        "trust conflict for device {}: keeping local certificate fingerprint",
                        device.device_id
                    );
                    continue;
                }
                if device.last_seen > local.last_seen {
                    local.hostname = device.hostname.clone();
                    local.last_seen = device.last_seen;
                    stats.updated += 1;
                    stats.changed = true;
                } else if local.hostname.is_empty() && !device.hostname.is_empty() {
                    local.hostname = device.hostname.clone();
                    stats.updated += 1;
                    stats.changed = true;
                }
            } else if self
                .devices
                .iter()
                .any(|entry| entry.sha256_cert_fingerprint == device.sha256_cert_fingerprint)
            {
                stats.conflicts += 1;
                tracing::warn!(
                    "trust conflict for device {}: certificate already trusted under another ID",
                    device.device_id
                );
            } else {
                self.devices.push(device.clone());
                stats.added += 1;
                stats.changed = true;
            }
        }

        stats
    }

    pub async fn save(&self) -> Result<(), IdentityError> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).await?;
        }
        let document = self.document();
        let json = serde_json::to_string_pretty(&document)?;
        let tmp = self.path.with_extension("json.tmp");
        fs::write(&tmp, json).await?;
        fs::rename(&tmp, &self.path).await?;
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
    fn local_hostname_is_preferred_over_environment_hostname() {
        assert_eq!(
            first_non_empty([
                Some("workstation-a".to_string()),
                Some("kernel-name".to_string()),
                Some("customer.isp.example".to_string()),
            ]),
            Some("workstation-a".to_string())
        );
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
            revoked: Vec::new(),
        };
        assert!(!store.is_trusted("ff"));
        assert_eq!(
            store.trust("dev-a", "laptop-a", "ff").unwrap(),
            TrustOutcome::Added
        );
        assert!(store.is_trusted("ff"));
        assert_eq!(
            store.trust("dev-a", "laptop-a", "ff").unwrap(),
            TrustOutcome::Updated
        );
        assert!(store.revoke("dev-a"));
        assert!(!store.is_trusted("ff"));
        assert!(store.is_revoked("dev-a"));
        assert_eq!(
            store.trust("dev-a", "laptop-a", "ff").unwrap(),
            TrustOutcome::RejectedRevoked
        );
        assert!(!store.is_trusted("ff"));
        assert!(!store.revoke("unknown"));
    }

    #[test]
    fn merge_unions_devices_and_propagates_revocations() {
        let mut store = TrustStore::with_path(PathBuf::from("/tmp/bridgeway-merge-test.json"));
        assert_eq!(
            store.trust("dev-a", "laptop-a", "aa").unwrap(),
            TrustOutcome::Added
        );

        let remote = TrustDocument {
            version: 1,
            devices: vec![
                TrustedDevice {
                    device_id: "dev-b".into(),
                    hostname: "laptop-b".into(),
                    sha256_cert_fingerprint: "bb".into(),
                    last_seen: 200,
                },
                TrustedDevice {
                    device_id: "dev-a".into(),
                    hostname: "laptop-a-renamed".into(),
                    sha256_cert_fingerprint: "aa".into(),
                    last_seen: u64::MAX,
                },
            ],
            revoked: vec![Revocation {
                device_id: "dev-c".into(),
                revoked_at: 150,
            }],
        };
        let stats = store.merge_remote(&remote);
        assert_eq!(stats.added, 1);
        assert_eq!(stats.updated, 1);
        assert_eq!(stats.conflicts, 0);
        assert!(stats.changed);
        assert_eq!(store.devices().len(), 2);
        assert_eq!(store.devices()[0].hostname, "laptop-a-renamed");
        assert!(store.is_revoked("dev-c"));

        // Revocation tombstone wins over a stale device entry and blocks retrust.
        let mut store = TrustStore::with_path(PathBuf::from("/tmp/bridgeway-merge-test.json"));
        store.trust("dev-a", "laptop-a", "aa").unwrap();
        store.revoke("dev-a");
        let stale = TrustDocument {
            version: 1,
            devices: vec![TrustedDevice {
                device_id: "dev-a".into(),
                hostname: "laptop-a".into(),
                sha256_cert_fingerprint: "aa".into(),
                last_seen: u64::MAX,
            }],
            revoked: Vec::new(),
        };
        let stats = store.merge_remote(&stale);
        assert_eq!(stats.revoked, 0);
        assert!(!store.is_trusted("aa"));
        assert!(store.is_revoked("dev-a"));

        // Conflicting certificate for an existing device ID keeps the local pin.
        let mut store = TrustStore::with_path(PathBuf::from("/tmp/bridgeway-merge-test.json"));
        store.trust("dev-a", "laptop-a", "aa").unwrap();
        let conflicting = TrustDocument {
            version: 1,
            devices: vec![TrustedDevice {
                device_id: "dev-a".into(),
                hostname: "evil".into(),
                sha256_cert_fingerprint: "cc".into(),
                last_seen: u64::MAX,
            }],
            revoked: Vec::new(),
        };
        let stats = store.merge_remote(&conflicting);
        assert_eq!(stats.conflicts, 1);
        assert_eq!(store.devices().len(), 1);
        assert_eq!(store.devices()[0].sha256_cert_fingerprint, "aa");
    }

    #[test]
    fn trust_document_roundtrip_and_legacy_array() {
        let legacy: Vec<TrustedDevice> = serde_json::from_str(
            r#"[{"device_id":"dev-a","hostname":"a","sha256_cert_fingerprint":"aa","last_seen":1}]"#,
        )
        .unwrap();
        let doc = TrustDocument {
            devices: legacy,
            ..TrustDocument::default()
        };
        let json = serde_json::to_string(&doc).unwrap();
        let parsed: TrustDocument = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, doc);
    }
}
