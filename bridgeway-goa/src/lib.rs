//! GNOME Online Accounts discovery over the session D-Bus.
//!
//! The account is the trust anchor: we never ask the user for a new password.
//! Only provider type and immutable provider identity are needed to derive the
//! Bridgeway account fingerprint.

use std::collections::HashMap;

use sha2::{Digest, Sha256};
use zbus::{Connection, OwnedObjectPath, OwnedVariant};

const GOA_SERVICE: &str = "org.gnome.OnlineAccounts";
const GOA_ACCOUNTS_PATH: &str = "/org/gnome/OnlineAccounts";
const OBJECT_MANAGER_IFACE: &str = "org.freedesktop.DBus.ObjectManager";
const ACCOUNT_IFACE: &str = "org.gnome.OnlineAccounts.Account";
const OAUTH2_IFACE: &str = "org.gnome.OnlineAccounts.OAuth2Based";
const PASSWORD_IFACE: &str = "org.gnome.OnlineAccounts.PasswordBased";
const FILES_IFACE: &str = "org.gnome.OnlineAccounts.Files";

/// Provider preference order (highest priority first).
const PROVIDER_PRIORITY: [&str; 4] = ["google", "nextcloud", "owncloud", "ms_graph"];

/// A usable GOA account with its derived Bridgeway fingerprint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub object_path: String,
    pub provider_type: String,
    pub identity: String,
    pub label: String,
    pub attention_needed: bool,
    /// `SHA256("bridgeway-v1:" + provider_type + ":" + identity)` as lowercase hex.
    pub fingerprint: String,
    /// WebDAV root exposed by GOA's `Files` interface (Nextcloud/ownCloud/WebDAV).
    pub files_uri: Option<String>,
    pub files_enabled: bool,
    pub accept_ssl_errors: bool,
    pub has_password: bool,
    pub has_oauth2: bool,
}

/// An OAuth2 access token returned by GOA.
#[derive(Debug, Clone)]
pub struct AccessToken {
    pub token: String,
    /// Lifetime in seconds as reported by GOA.
    pub expires_in: i32,
}

#[derive(Debug, thiserror::Error)]
pub enum GoaError {
    #[error("D-Bus error: {0}")]
    DBus(#[from] zbus::Error),
    #[error("missing property {property} on {interface}")]
    MissingProperty {
        interface: &'static str,
        property: &'static str,
    },
    #[error("unexpected D-Bus value for {0}")]
    UnexpectedType(&'static str),
}

/// Compute the stable Bridgeway fingerprint for a provider identity.
pub fn account_fingerprint(provider_type: &str, identity: &str) -> String {
    let material = format!("bridgeway-v1:{provider_type}:{identity}");
    hex::encode(Sha256::digest(material.as_bytes()))
}

/// Find the active primary account: `AttentionNeeded == false`, with provider
/// priority `google` > `nextcloud` > `ms_graph`.
pub async fn active_account(conn: &Connection) -> Result<Option<Account>, GoaError> {
    let accounts = managed_accounts(conn).await?;
    let mut candidates: Vec<Account> = accounts
        .into_iter()
        .filter_map(|(path, interfaces)| parse_account(&path, &interfaces).ok())
        .filter(|account| !account.attention_needed)
        .collect();

    candidates.sort_by_key(|account| {
        PROVIDER_PRIORITY
            .iter()
            .position(|p| *p == account.provider_type)
            .unwrap_or(PROVIDER_PRIORITY.len())
    });
    Ok(candidates.into_iter().next())
}

/// Request an OAuth2 access token for the given account object path.
/// Cloud trust sync (Phase 1.5) uses this for Google Drive.
pub async fn access_token(conn: &Connection, object_path: &str) -> Result<AccessToken, GoaError> {
    let reply = conn
        .call_method(
            Some(GOA_SERVICE),
            object_path,
            Some(OAUTH2_IFACE),
            "GetAccessToken",
            &(),
        )
        .await?;
    let (token, expires_in): (String, i32) = reply.body().deserialize()?;
    Ok(AccessToken { token, expires_in })
}

/// Request the stored password/app-password for password-based accounts
/// (Nextcloud/ownCloud/WebDAV). Used for WebDAV cloud trust sync.
pub async fn password(conn: &Connection, object_path: &str) -> Result<String, GoaError> {
    let reply = conn
        .call_method(
            Some(GOA_SERVICE),
            object_path,
            Some(PASSWORD_IFACE),
            "GetPassword",
            &(),
        )
        .await?;
    Ok(reply.body().deserialize()?)
}

async fn managed_accounts(
    conn: &Connection,
) -> Result<HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedVariant>>>, GoaError> {
    let reply = conn
        .call_method(
            Some(GOA_SERVICE),
            GOA_ACCOUNTS_PATH,
            Some(OBJECT_MANAGER_IFACE),
            "GetManagedObjects",
            &(),
        )
        .await?;
    let objects = reply.body().deserialize()?;
    Ok(objects)
}

fn parse_account(
    path: &OwnedObjectPath,
    interfaces: &HashMap<String, HashMap<String, OwnedVariant>>,
) -> Result<Account, GoaError> {
    let props = interfaces
        .get(ACCOUNT_IFACE)
        .ok_or(GoaError::MissingProperty {
            interface: ACCOUNT_IFACE,
            property: "ProviderType",
        })?;

    let provider_type = string_prop(props, "ProviderType")?.to_string();
    let identity = string_prop(props, "Identity")?.to_string();
    let label = string_prop(props, "Label")
        .map(|s| s.to_string())
        .unwrap_or_else(|_| identity.clone());
    let attention_needed = bool_prop(props, "AttentionNeeded").unwrap_or(false);
    let files_enabled = !bool_prop(props, "FilesDisabled").unwrap_or(false);

    let files = interfaces.get(FILES_IFACE);
    let files_uri = files
        .and_then(|props| string_prop(props, "Uri").ok())
        .map(str::to_string);
    let accept_ssl_errors = files
        .and_then(|props| bool_prop(props, "AcceptSslErrors"))
        .unwrap_or(false);

    Ok(Account {
        object_path: path.as_str().to_string(),
        fingerprint: account_fingerprint(&provider_type, &identity),
        provider_type,
        identity,
        label,
        attention_needed,
        files_uri,
        files_enabled,
        accept_ssl_errors,
        has_password: interfaces.contains_key(PASSWORD_IFACE),
        has_oauth2: interfaces.contains_key(OAUTH2_IFACE),
    })
}

fn string_prop<'a>(
    props: &'a HashMap<String, OwnedVariant>,
    name: &'static str,
) -> Result<&'a str, GoaError> {
    props
        .get(name)
        .and_then(|value| value.downcast_ref::<&str>().ok())
        .ok_or(GoaError::MissingProperty {
            interface: ACCOUNT_IFACE,
            property: name,
        })
}

fn bool_prop(props: &HashMap<String, OwnedVariant>, name: &'static str) -> Option<bool> {
    props
        .get(name)
        .and_then(|value| value.downcast_ref::<bool>().ok())
}

/// Human-readable summary used by `bridgewayctl status`.
pub fn describe(account: &Account) -> String {
    format!(
        "{} ({}) — fingerprint {}",
        account.label, account.provider_type, account.fingerprint
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_is_stable_and_provider_scoped() {
        let a = account_fingerprint("google", "1234");
        let b = account_fingerprint("google", "1234");
        let c = account_fingerprint("nextcloud", "1234");
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(a.len(), 64);
    }
}
