//! Cloud synchronization of `trusted-devices.json` (Phase 1.5).
//!
//! The cloud file is a trust cache, not an authentication authority: it lets
//! devices signed into the same GOA account learn about each other without
//! relying on LAN discovery. Supported backends:
//!
//! - Google Drive private `appDataFolder` via GOA's OAuth2 token;
//! - Nextcloud/ownCloud/WebDAV `/Bridgeway/trusted-devices.json` via GOA's
//!   password-based account;
//! - any WebDAV server through `BRIDGEWAY_SYNC_URL` overrides (useful for
//!   tests or hosts where GOA's Google Drive scope is unavailable).
//!
//! Revocation tombstones are merged with the same document format as the local
//! trust store so deletions propagate and cannot be undone by stale entries.

use std::time::Duration;

use bridgeway_goa::{Account, access_token, password};
use bridgeway_identity::{TrustDocument, TrustStore, TrustedDevice};
use serde::Deserialize;
use tokio::sync::Mutex;

const REMOTE_FILE_NAME: &str = "trusted-devices.json";
const WEBDAV_FOLDER: &str = "Bridgeway";
const GOOGLE_FILES_URL: &str = "https://www.googleapis.com/drive/v3/files";
const GOOGLE_UPLOAD_URL: &str = "https://www.googleapis.com/upload/drive/v3/files";
const USER_AGENT: &str = concat!("bridgeway/", env!("CARGO_PKG_VERSION"));

#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    #[error("GOA credentials error: {0}")]
    Goa(#[from] bridgeway_goa::GoaError),
    #[error("identity/trust store error: {0}")]
    Identity(#[from] bridgeway_identity::IdentityError),
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("cloud backend returned HTTP {status}: {body}")]
    HttpStatus { status: u16, body: String },
    #[error(
        "GNOME Online Accounts token has no Google Drive scope (GOA built without google_files); \
         cloud sync unavailable, falling back to local-only trust"
    )]
    InsufficientScope,
    #[error("invalid WebDAV URI: {0}")]
    InvalidUri(String),
    #[error("cloud sync backend requires a session D-Bus connection")]
    MissingBus,
}

impl SyncError {
    /// Errors that will not succeed on retry with the same account setup.
    pub fn is_permanent(&self) -> bool {
        matches!(self, SyncError::InsufficientScope)
    }
}

#[derive(Debug, Clone)]
pub struct SyncReport {
    /// Number of entries in the local trust store after merging.
    pub device_count: usize,
    pub added: usize,
    pub updated: usize,
    pub revoked: usize,
    pub conflicts: usize,
    /// Local trust store was modified and persisted.
    pub local_changed: bool,
    /// Merged document was uploaded to the cloud backend.
    pub pushed: bool,
}

#[derive(Debug, Clone)]
enum Backend {
    GoogleDrive {
        object_path: String,
    },
    WebDavGoa {
        object_path: String,
        base_url: String,
        username: String,
        accept_ssl_errors: bool,
    },
    WebDavStatic {
        base_url: String,
        username: String,
        password: String,
        accept_ssl_errors: bool,
    },
}

pub struct SyncClient {
    bus: Option<zbus::Connection>,
    backend: Backend,
    client: reqwest::Client,
    insecure_client: reqwest::Client,
    run_lock: tokio::sync::Mutex<()>,
}

impl SyncClient {
    /// Build a sync client for a GOA account, or `None` when the account has
    /// no usable cloud backend (development fallback, disabled Files, ...).
    ///
    /// `BRIDGEWAY_SYNC_URL` (with optional `BRIDGEWAY_SYNC_USER`,
    /// `BRIDGEWAY_SYNC_PASSWORD`, `BRIDGEWAY_SYNC_INSECURE`) overrides the GOA
    /// backend with a generic WebDAV server.
    pub fn for_account(
        bus: zbus::Connection,
        account: &Account,
    ) -> Result<Option<Self>, SyncError> {
        let backend = if let Some(url) = env_non_empty("BRIDGEWAY_SYNC_URL") {
            let base_url = normalize_webdav_base(&url)?;
            let accept_ssl_errors = env_flag("BRIDGEWAY_SYNC_INSECURE");
            tracing::info!("using WebDAV sync override at {base_url}");
            Backend::WebDavStatic {
                base_url,
                username: std::env::var("BRIDGEWAY_SYNC_USER").unwrap_or_default(),
                password: std::env::var("BRIDGEWAY_SYNC_PASSWORD").unwrap_or_default(),
                accept_ssl_errors,
            }
        } else {
            match account.provider_type.as_str() {
                "google" if account.has_oauth2 && !account.object_path.is_empty() => {
                    if !account.files_enabled {
                        tracing::debug!("GOA Files disabled; cloud sync skipped");
                        return Ok(None);
                    }
                    Backend::GoogleDrive {
                        object_path: account.object_path.clone(),
                    }
                }
                "nextcloud" | "owncloud" | "webdav"
                    if account.has_password && account.files_uri.is_some() =>
                {
                    let base_url =
                        normalize_webdav_base(account.files_uri.as_deref().unwrap_or_default())?;
                    Backend::WebDavGoa {
                        object_path: account.object_path.clone(),
                        base_url,
                        username: account.identity.clone(),
                        accept_ssl_errors: account.accept_ssl_errors,
                    }
                }
                _ => {
                    tracing::debug!(
                        "no cloud sync backend for provider {}",
                        account.provider_type
                    );
                    return Ok(None);
                }
            }
        };

        let client = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .timeout(Duration::from_secs(20))
            .build()?;
        let insecure_client = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .timeout(Duration::from_secs(20))
            .danger_accept_invalid_certs(true)
            .build()?;
        Ok(Some(Self {
            bus: Some(bus),
            backend,
            client,
            insecure_client,
            run_lock: tokio::sync::Mutex::new(()),
        }))
    }

    /// Direct WebDAV client with no GOA/session-bus access (tests/overrides).
    #[cfg(test)]
    fn webdav_without_bus(
        base_url: &str,
        username: &str,
        password: &str,
        accept_ssl_errors: bool,
    ) -> Result<Self, SyncError> {
        let base_url = normalize_webdav_base(base_url)?;
        let client = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .timeout(Duration::from_secs(20))
            .build()?;
        let insecure_client = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .timeout(Duration::from_secs(20))
            .danger_accept_invalid_certs(true)
            .build()?;
        Ok(Self {
            bus: None,
            backend: Backend::WebDavStatic {
                base_url,
                username: username.to_string(),
                password: password.to_string(),
                accept_ssl_errors,
            },
            client,
            insecure_client,
            run_lock: tokio::sync::Mutex::new(()),
        })
    }

    /// Short backend identifier for logs and diagnostics.
    pub fn backend_name(&self) -> &'static str {
        match self.backend {
            Backend::GoogleDrive { .. } => "google-drive",
            Backend::WebDavGoa { .. } => "webdav-goa",
            Backend::WebDavStatic { .. } => "webdav-override",
        }
    }

    /// Fetch, merge and push the trust document.
    pub async fn sync(&self, trust: &Mutex<TrustStore>) -> Result<SyncReport, SyncError> {
        let _guard = self.run_lock.lock().await;

        let remote = self.fetch_remote().await?;
        let remote_doc = remote.document.clone().unwrap_or_default();

        let (merged, stats) = {
            let mut store = trust.lock().await;
            let stats = store.merge_remote(&remote_doc);
            if stats.changed {
                store.save().await?;
            }
            (store.document(), stats)
        };

        let is_empty = merged.devices.is_empty() && merged.revoked.is_empty();
        let needs_push =
            remote.document.as_ref() != Some(&merged) && !(remote.document.is_none() && is_empty);
        if needs_push {
            self.store_remote(&merged, remote.locator.as_deref())
                .await?;
        }

        Ok(SyncReport {
            device_count: merged.devices.len(),
            added: stats.added,
            updated: stats.updated,
            revoked: stats.revoked,
            conflicts: stats.conflicts,
            local_changed: stats.changed,
            pushed: needs_push,
        })
    }

    async fn fetch_remote(&self) -> Result<RemoteState, SyncError> {
        match &self.backend {
            Backend::GoogleDrive { object_path } => {
                let bus = self.goa_bus()?;
                let token = access_token(bus, object_path).await?;
                self.google_fetch(&token.token).await
            }
            Backend::WebDavGoa {
                object_path,
                base_url,
                username,
                accept_ssl_errors,
            } => {
                let bus = self.goa_bus()?;
                let secret = password(bus, object_path).await?;
                self.webdav_fetch(base_url, username, &secret, *accept_ssl_errors)
                    .await
            }
            Backend::WebDavStatic {
                base_url,
                username,
                password,
                accept_ssl_errors,
            } => {
                self.webdav_fetch(base_url, username, password, *accept_ssl_errors)
                    .await
            }
        }
    }

    async fn store_remote(
        &self,
        document: &TrustDocument,
        locator: Option<&str>,
    ) -> Result<(), SyncError> {
        match &self.backend {
            Backend::GoogleDrive { object_path } => {
                let bus = self.goa_bus()?;
                let token = access_token(bus, object_path).await?;
                match locator {
                    Some(file_id) => self.google_update(&token.token, file_id, document).await,
                    None => self.google_create(&token.token, document).await,
                }
            }
            Backend::WebDavGoa {
                object_path,
                base_url,
                username,
                accept_ssl_errors,
            } => {
                let bus = self.goa_bus()?;
                let secret = password(bus, object_path).await?;
                self.webdav_store(base_url, username, &secret, *accept_ssl_errors, document)
                    .await
            }
            Backend::WebDavStatic {
                base_url,
                username,
                password,
                accept_ssl_errors,
            } => {
                self.webdav_store(base_url, username, password, *accept_ssl_errors, document)
                    .await
            }
        }
    }

    async fn google_fetch(&self, token: &str) -> Result<RemoteState, SyncError> {
        let response = self
            .client
            .get(GOOGLE_FILES_URL)
            .query(&[
                ("spaces", "appDataFolder"),
                ("q", "name = 'trusted-devices.json' and trashed = false"),
                ("fields", "files(id,name)"),
            ])
            .bearer_auth(token)
            .send()
            .await?;
        let response = check_google_response(response).await?;
        let listing: DriveFileList = response.json().await?;
        let Some(file) = listing.files.into_iter().next() else {
            return Ok(RemoteState::default());
        };

        let response = self
            .client
            .get(format!("{GOOGLE_FILES_URL}/{}", file.id))
            .query(&[("alt", "media")])
            .bearer_auth(token)
            .send()
            .await?;
        let response = check_google_response(response).await?;
        let text = response.text().await?;
        Ok(RemoteState {
            document: Some(parse_trust_document(&text)?),
            locator: Some(file.id),
        })
    }

    async fn google_create(&self, token: &str, document: &TrustDocument) -> Result<(), SyncError> {
        let metadata = serde_json::json!({
            "name": REMOTE_FILE_NAME,
            "parents": ["appDataFolder"],
        });
        let boundary = "bridgeway_trusted_devices_boundary";
        let body_json = serde_json::to_string_pretty(document)?;
        let body = format!(
            "--{boundary}\r\n\
             Content-Type: application/json; charset=UTF-8\r\n\r\n\
             {metadata}\r\n\
             --{boundary}\r\n\
             Content-Type: application/json\r\n\r\n\
             {body_json}\r\n\
             --{boundary}--\r\n"
        );
        let response = self
            .client
            .post(GOOGLE_UPLOAD_URL)
            .query(&[("uploadType", "multipart"), ("fields", "id")])
            .bearer_auth(token)
            .header(
                reqwest::header::CONTENT_TYPE,
                format!("multipart/related; boundary={boundary}"),
            )
            .body(body)
            .send()
            .await?;
        check_google_response(response).await?;
        Ok(())
    }

    async fn google_update(
        &self,
        token: &str,
        file_id: &str,
        document: &TrustDocument,
    ) -> Result<(), SyncError> {
        let body = serde_json::to_string_pretty(document)?;
        let response = self
            .client
            .patch(format!("{GOOGLE_UPLOAD_URL}/{file_id}"))
            .query(&[("uploadType", "media"), ("fields", "id")])
            .bearer_auth(token)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body)
            .send()
            .await?;
        check_google_response(response).await?;
        Ok(())
    }

    async fn webdav_fetch(
        &self,
        base_url: &str,
        username: &str,
        password: &str,
        accept_ssl_errors: bool,
    ) -> Result<RemoteState, SyncError> {
        let client = self.webdav_http_client(accept_ssl_errors);
        let url = webdav_file_url(base_url)?;
        let response = client
            .get(url)
            .basic_auth(username, Some(password))
            .send()
            .await?;
        if response.status().as_u16() == 404 {
            return Ok(RemoteState::default());
        }
        let response = check_webdav_response(response).await?;
        let text = response.text().await?;
        Ok(RemoteState {
            document: Some(parse_trust_document(&text)?),
            locator: None,
        })
    }

    async fn webdav_store(
        &self,
        base_url: &str,
        username: &str,
        password: &str,
        accept_ssl_errors: bool,
        document: &TrustDocument,
    ) -> Result<(), SyncError> {
        let client = self.webdav_http_client(accept_ssl_errors);
        let url = webdav_file_url(base_url)?;
        let folder_url = webdav_folder_url(base_url)?;
        let body = serde_json::to_string_pretty(document)?;

        let mut response = client
            .put(&url)
            .basic_auth(username, Some(password))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body.clone())
            .send()
            .await?;
        if matches!(response.status().as_u16(), 404 | 409) {
            let mkcol = reqwest::Method::from_bytes(b"MKCOL")
                .map_err(|e| SyncError::InvalidUri(e.to_string()))?;
            let created = client
                .request(mkcol, folder_url)
                .basic_auth(username, Some(password))
                .send()
                .await?;
            let status = created.status().as_u16();
            if !created.status().is_success() && !matches!(status, 405) {
                check_webdav_response(created).await?;
            }
            response = client
                .put(&url)
                .basic_auth(username, Some(password))
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body)
                .send()
                .await?;
        }
        check_webdav_response(response).await?;
        Ok(())
    }

    fn webdav_http_client(&self, accept_ssl_errors: bool) -> &reqwest::Client {
        if accept_ssl_errors {
            &self.insecure_client
        } else {
            &self.client
        }
    }

    fn goa_bus(&self) -> Result<&zbus::Connection, SyncError> {
        self.bus.as_ref().ok_or(SyncError::MissingBus)
    }
}

#[derive(Debug, Default)]
struct RemoteState {
    document: Option<TrustDocument>,
    locator: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DriveFileList {
    #[serde(default)]
    files: Vec<DriveFile>,
}

#[derive(Debug, Deserialize)]
struct DriveFile {
    id: String,
}

/// Parse a local/cloud trust document, accepting the legacy plain-array format.
pub fn parse_trust_document(text: &str) -> Result<TrustDocument, SyncError> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(TrustDocument::default());
    }
    if trimmed.starts_with('[') {
        let devices: Vec<TrustedDevice> = serde_json::from_str(trimmed)?;
        return Ok(TrustDocument {
            devices,
            ..TrustDocument::default()
        });
    }
    Ok(serde_json::from_str(trimmed)?)
}

fn normalize_webdav_base(raw: &str) -> Result<String, SyncError> {
    let mut value = raw.trim().to_string();
    if let Some(rest) = value.strip_prefix("davs://") {
        value = format!("https://{rest}");
    } else if let Some(rest) = value.strip_prefix("dav://") {
        value = format!("http://{rest}");
    }
    let mut url = reqwest::Url::parse(&value).map_err(|e| SyncError::InvalidUri(e.to_string()))?;
    let _ = url.set_username("");
    let _ = url.set_password(None);
    let path = url.path().trim_end_matches('/').to_string();
    url.set_path(&path);
    Ok(url.to_string().trim_end_matches('/').to_string())
}

fn webdav_folder_url(base_url: &str) -> Result<String, SyncError> {
    let base = normalize_webdav_base(base_url)?;
    Ok(format!("{base}/{WEBDAV_FOLDER}/"))
}

fn webdav_file_url(base_url: &str) -> Result<String, SyncError> {
    let base = normalize_webdav_base(base_url)?;
    Ok(format!("{base}/{WEBDAV_FOLDER}/{REMOTE_FILE_NAME}"))
}

fn env_non_empty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn env_flag(name: &str) -> bool {
    matches!(
        std::env::var(name).ok().as_deref(),
        Some("1" | "true" | "TRUE" | "yes" | "YES")
    )
}

async fn check_google_response(
    response: reqwest::Response,
) -> Result<reqwest::Response, SyncError> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let code = status.as_u16();
    let body = response.text().await.unwrap_or_default();
    if code == 403
        && (body.contains("ACCESS_TOKEN_SCOPE_INSUFFICIENT")
            || body.contains("insufficientPermissions"))
    {
        return Err(SyncError::InsufficientScope);
    }
    Err(SyncError::HttpStatus {
        status: code,
        body: truncate(body, 300),
    })
}

async fn check_webdav_response(
    response: reqwest::Response,
) -> Result<reqwest::Response, SyncError> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let code = status.as_u16();
    let body = response.text().await.unwrap_or_default();
    Err(SyncError::HttpStatus {
        status: code,
        body: truncate(body, 300),
    })
}

fn truncate(mut value: String, max: usize) -> String {
    if value.len() > max {
        value.truncate(max);
        value.push('…');
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};
    use std::path::PathBuf;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::Mutex as TokioMutex;

    #[test]
    fn parses_legacy_array_and_document() {
        let legacy = r#"[{"device_id":"dev-a","hostname":"a","sha256_cert_fingerprint":"aa","last_seen":1}]"#;
        let doc = parse_trust_document(legacy).unwrap();
        assert_eq!(doc.devices.len(), 1);
        assert!(doc.revoked.is_empty());

        let empty = parse_trust_document("  ").unwrap();
        assert!(empty.devices.is_empty());
    }

    #[test]
    fn normalizes_davs_uri_and_strips_userinfo() {
        let base =
            normalize_webdav_base("davs://alice@cloud.example.com/remote.php/webdav/").unwrap();
        assert_eq!(base, "https://cloud.example.com/remote.php/webdav");
        assert_eq!(
            webdav_file_url(&base).unwrap(),
            "https://cloud.example.com/remote.php/webdav/Bridgeway/trusted-devices.json"
        );
    }

    struct MockWebDav {
        files: Arc<TokioMutex<HashMap<String, Vec<u8>>>>,
    }

    async fn spawn_mock_webdav() -> (String, MockWebDav) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let files: Arc<TokioMutex<HashMap<String, Vec<u8>>>> =
            Arc::new(TokioMutex::new(HashMap::new()));
        let collections: Arc<TokioMutex<HashSet<String>>> =
            Arc::new(TokioMutex::new(HashSet::new()));
        let files_bg = files.clone();
        let collections_bg = collections.clone();
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = match listener.accept().await {
                    Ok(pair) => pair,
                    Err(_) => break,
                };
                let files = files_bg.clone();
                let collections = collections_bg.clone();
                tokio::spawn(async move {
                    let mut buffer = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let header_end;
                    loop {
                        let n = match stream.read(&mut chunk).await {
                            Ok(0) => return,
                            Ok(n) => n,
                            Err(_) => return,
                        };
                        buffer.extend_from_slice(&chunk[..n]);
                        if let Some(pos) = find_subslice(&buffer, b"\r\n\r\n") {
                            header_end = pos + 4;
                            break;
                        }
                    }
                    let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
                    let mut lines = head.lines();
                    let request_line = lines.next().unwrap_or_default();
                    let mut parts = request_line.split_whitespace();
                    let method = parts.next().unwrap_or_default().to_string();
                    let raw_path = parts.next().unwrap_or("/").to_string();
                    let path = raw_path.split('?').next().unwrap_or("/").to_string();
                    let mut content_length = 0usize;
                    let mut authorized = false;
                    for line in lines {
                        if let Some((name, value)) = line.split_once(':') {
                            let name = name.trim().to_ascii_lowercase();
                            let value = value.trim();
                            if name == "content-length" {
                                content_length = value.parse().unwrap_or(0);
                            } else if name == "authorization" && value == "Basic dXNlcjpwYXNz" {
                                authorized = true;
                            }
                        }
                    }
                    while buffer.len() < header_end + content_length {
                        let n = match stream.read(&mut chunk).await {
                            Ok(0) => break,
                            Ok(n) => n,
                            Err(_) => return,
                        };
                        buffer.extend_from_slice(&chunk[..n]);
                    }
                    let body = buffer[header_end..].to_vec();

                    let (status, reason, response_body) = if !authorized {
                        (401, "Unauthorized", b"auth required".to_vec())
                    } else if method == "GET" {
                        let files = files.lock().await;
                        match files.get(&path) {
                            Some(data) => (200, "OK", data.clone()),
                            None => (404, "Not Found", Vec::new()),
                        }
                    } else if method == "MKCOL" {
                        let mut collections = collections.lock().await;
                        if collections.insert(path.clone()) {
                            (201, "Created", Vec::new())
                        } else {
                            (405, "Method Not Allowed", Vec::new())
                        }
                    } else if method == "PUT" {
                        let parent = path
                            .rsplit_once('/')
                            .map(|(parent, _)| format!("{parent}/"))
                            .unwrap_or_default();
                        let collections = collections.lock().await;
                        if !collections.contains(&parent) {
                            (409, "Conflict", b"parent collection missing".to_vec())
                        } else {
                            drop(collections);
                            files.lock().await.insert(path, body);
                            (201, "Created", Vec::new())
                        }
                    } else {
                        (405, "Method Not Allowed", Vec::new())
                    };

                    let response = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        response_body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.write_all(&response_body).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        (
            format!("http://{addr}/remote.php/webdav/"),
            MockWebDav { files },
        )
    }

    fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack
            .windows(needle.len())
            .position(|window| window == needle)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn webdav_sync_merges_and_propagates_revocation() {
        let (url, mock) = spawn_mock_webdav().await;
        let client = SyncClient::webdav_without_bus(&url, "user", "pass", false).unwrap();
        let _ = &mock;

        let store_a = TokioMutex::new(TrustStore::with_path(PathBuf::from(
            "/tmp/bridgeway-sync-test-a.json",
        )));
        let store_b = TokioMutex::new(TrustStore::with_path(PathBuf::from(
            "/tmp/bridgeway-sync-test-b.json",
        )));

        {
            let mut a = store_a.lock().await;
            a.trust("dev-b", "laptop-b", "bb").unwrap();
        }
        let report_a = client.sync(&store_a).await.unwrap();
        assert!(report_a.pushed);
        assert_eq!(report_a.device_count, 1);

        let report_b = client.sync(&store_b).await.unwrap();
        assert!(report_b.local_changed);
        assert_eq!(report_b.added, 1);
        assert!(!report_b.pushed);
        assert!(store_b.lock().await.is_trusted("bb"));

        {
            let mut b = store_b.lock().await;
            assert!(b.revoke("dev-b"));
        }
        let report_b = client.sync(&store_b).await.unwrap();
        assert!(report_b.pushed);
        assert_eq!(report_b.device_count, 0);

        let report_a = client.sync(&store_a).await.unwrap();
        assert!(report_a.local_changed);
        assert_eq!(report_a.revoked, 1);
        let a = store_a.lock().await;
        assert!(!a.is_trusted("bb"));
        assert!(a.is_revoked("dev-b"));
        drop(a);

        let files = mock.files.lock().await;
        assert!(files.contains_key("/remote.php/webdav/Bridgeway/trusted-devices.json"));
    }
}
