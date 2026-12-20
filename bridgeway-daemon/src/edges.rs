//! Persisted local edge assignments for Universal Control.
//!
//! Maps a remote `device_id` to the edge of this device's screens assigned to
//! it (`left|right|top|bottom`). Stored as a small JSON object under
//! `~/.local/share/bridgeway/edges.json` (override with
//! `BRIDGEWAY_EDGES_FILE`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use tokio::sync::Mutex;

pub const VALID_EDGES: [&str; 5] = ["left", "right", "top", "bottom", "none"];
const EDGES_FILE: &str = "edges.json";

pub fn edges_path() -> PathBuf {
    if let Ok(path) = std::env::var("BRIDGEWAY_EDGES_FILE") {
        if !path.trim().is_empty() {
            return PathBuf::from(path);
        }
    }
    match bridgeway_identity::data_dir() {
        Ok(dir) => dir.join(EDGES_FILE),
        Err(_) => PathBuf::from(EDGES_FILE),
    }
}

async fn load_edges_from(path: &Path) -> HashMap<String, String> {
    let contents = match tokio::fs::read_to_string(path).await {
        Ok(contents) => contents,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return HashMap::new(),
        Err(err) => {
            tracing::warn!("cannot read edge assignments {}: {err}", path.display());
            return HashMap::new();
        }
    };
    match serde_json::from_str::<HashMap<String, String>>(&contents) {
        Ok(map) => map
            .into_iter()
            .filter(|(device_id, edge)| {
                !device_id.trim().is_empty()
                    && matches!(edge.as_str(), "left" | "right" | "top" | "bottom")
            })
            .collect(),
        Err(err) => {
            tracing::warn!(
                "ignoring malformed edge assignments {}: {err}",
                path.display()
            );
            HashMap::new()
        }
    }
}

async fn save_edges_to(path: &Path, edges: &HashMap<String, String>) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|err| format!("cannot create {}: {err}", parent.display()))?;
        }
    }
    let filtered: HashMap<&str, &str> = edges
        .iter()
        .filter(|(device_id, edge)| {
            !device_id.trim().is_empty()
                && matches!(edge.as_str(), "left" | "right" | "top" | "bottom")
        })
        .map(|(device_id, edge)| (device_id.as_str(), edge.as_str()))
        .collect();
    let json = serde_json::to_vec_pretty(&filtered)
        .map_err(|err| format!("cannot serialize edge assignments: {err}"))?;
    let tmp = path.with_extension("json.tmp");
    tokio::fs::write(&tmp, &json)
        .await
        .map_err(|err| format!("cannot write {}: {err}", tmp.display()))?;
    tokio::fs::rename(&tmp, path)
        .await
        .map_err(|err| format!("cannot replace {}: {err}", path.display()))
}

/// Load persisted non-`none` edge assignments. Missing or malformed files are
/// treated as an empty map (with a warning for malformed JSON).
pub async fn load_edges() -> HashMap<String, String> {
    load_edges_from(&edges_path()).await
}

/// Persist edge assignments atomically (temp file + rename).
pub async fn save_edges(edges: &HashMap<String, String>) -> Result<(), String> {
    save_edges_to(&edges_path(), edges).await
}

/// Persist a staged edge change before publishing it to the shared map.
pub async fn update_edge_assignment(
    shared_edges: &Mutex<HashMap<String, String>>,
    device_id: &str,
    edge: &str,
) -> Result<(), String> {
    update_edge_assignment_to(&edges_path(), shared_edges, device_id, edge).await
}

async fn update_edge_assignment_to(
    path: &Path,
    shared_edges: &Mutex<HashMap<String, String>>,
    device_id: &str,
    edge: &str,
) -> Result<(), String> {
    let mut edges = shared_edges.lock().await;
    let mut updated = edges.clone();
    if edge == "none" {
        updated.remove(device_id);
    } else {
        updated.insert(device_id.to_string(), edge.to_string());
    }
    save_edges_to(path, &updated).await?;
    *edges = updated;
    Ok(())
}

/// Distinct non-`none` edges currently assigned to an online peer, sorted.
pub fn assigned_edges_for(
    edges: &HashMap<String, String>,
    online_peers: &HashSet<String>,
) -> Vec<String> {
    let mut assigned: Vec<String> = edges
        .iter()
        .filter(|(device_id, edge)| {
            online_peers.contains(*device_id)
                && matches!(edge.as_str(), "left" | "right" | "top" | "bottom")
        })
        .map(|(_, edge)| edge.clone())
        .collect();
    assigned.sort();
    assigned.dedup();
    assigned
}

#[cfg(test)]
mod tests {
    use super::{assigned_edges_for, load_edges_from, save_edges_to, update_edge_assignment_to};
    use std::collections::{HashMap, HashSet};
    use tokio::sync::Mutex;

    #[test]
    fn collects_distinct_edges_assigned_to_online_peers() {
        let mut edges = HashMap::new();
        edges.insert("a".to_string(), "right".to_string());
        edges.insert("b".to_string(), "right".to_string());
        edges.insert("c".to_string(), "top".to_string());
        edges.insert("d".to_string(), "bottom".to_string());
        edges.insert("e".to_string(), "none".to_string());
        let online: HashSet<String> = ["a", "b", "d", "e"]
            .into_iter()
            .map(str::to_string)
            .collect();
        assert_eq!(assigned_edges_for(&edges, &online), vec!["bottom", "right"]);
        assert!(assigned_edges_for(&HashMap::new(), &online).is_empty());
        assert!(assigned_edges_for(&edges, &HashSet::new()).is_empty());
    }

    #[tokio::test]
    async fn saves_and_loads_edges() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("edges.json");
        let mut edges = HashMap::new();
        edges.insert("peer".to_string(), "left".to_string());
        edges.insert("ignored".to_string(), "none".to_string());
        save_edges_to(&path, &edges).await.unwrap();
        let loaded = load_edges_from(&path).await;
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded.get("peer").map(String::as_str), Some("left"));
    }

    #[tokio::test]
    async fn loads_valid_assignments_from_a_mixed_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("edges.json");
        tokio::fs::write(
            &path,
            r#"{"pc-a":"left","pc-b":"top","pc-c":"none","pc-d":"diagonal"," ":"right"}"#,
        )
        .await
        .unwrap();

        assert_eq!(
            load_edges_from(&path).await,
            HashMap::from([
                ("pc-a".into(), "left".into()),
                ("pc-b".into(), "top".into()),
            ])
        );
    }

    #[tokio::test]
    async fn replacing_assignments_removes_cleared_peers_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config").join("edges.json");
        let mut edges = HashMap::from([
            ("pc-a".into(), "left".into()),
            ("pc-b".into(), "bottom".into()),
        ]);
        save_edges_to(&path, &edges).await.unwrap();
        edges.remove("pc-a");
        save_edges_to(&path, &edges).await.unwrap();

        let bytes = tokio::fs::read(&path).await.unwrap();
        let persisted: HashMap<String, String> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(persisted, edges);
    }

    #[tokio::test]
    async fn missing_or_malformed_files_load_empty() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            load_edges_from(&dir.path().join("missing.json"))
                .await
                .is_empty()
        );
        let bad = dir.path().join("bad.json");
        tokio::fs::write(&bad, "{not json").await.unwrap();
        assert!(load_edges_from(&bad).await.is_empty());
    }

    #[tokio::test]
    async fn failed_edge_persistence_keeps_the_shared_map_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("not-a-directory");
        tokio::fs::write(&blocker, b"blocker").await.unwrap();
        let path = blocker.join("edges.json");
        let shared = Mutex::new(HashMap::from([("peer".to_string(), "left".to_string())]));

        assert!(
            update_edge_assignment_to(&path, &shared, "peer", "right")
                .await
                .is_err()
        );
        assert_eq!(
            shared.lock().await.get("peer").map(String::as_str),
            Some("left")
        );

        assert!(
            update_edge_assignment_to(&path, &shared, "peer", "none")
                .await
                .is_err()
        );
        assert_eq!(
            shared.lock().await.get("peer").map(String::as_str),
            Some("left")
        );
    }
}
