//! End-to-end mesh smoke test: two local peers discover each other over mDNS,
//! complete the QUIC/mTLS handshake and TOFU-trust each other.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use bridgeway_identity::{DeviceIdentity, TrustStore, cert_fingerprint, generate_key_material};
use bridgeway_net::{
    IncomingClipboardFile, IncomingClipboardOffer, IncomingClipboardPayload, Mesh, MeshConfig,
    MeshEvent, PeerInfo,
};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

fn make_identity(device_id: &str, hostname: &str) -> DeviceIdentity {
    let material = generate_key_material(hostname).unwrap();
    DeviceIdentity {
        device_id: device_id.to_string(),
        hostname: hostname.to_string(),
        cert_fingerprint: cert_fingerprint(&material.cert_der),
        cert_der: material.cert_der,
        key_der: material.key_der,
    }
}

async fn wait_online(
    rx: &mut tokio::sync::mpsc::Receiver<MeshEvent>,
    expected_device_id: &str,
) -> PeerInfo {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            match rx.recv().await {
                Some(MeshEvent::PeerStatus(peer))
                    if peer.device_id == expected_device_id && peer.online =>
                {
                    return peer;
                }
                Some(_) => continue,
                None => panic!("mesh event channel closed"),
            }
        }
    })
    .await
    .expect("timed out waiting for peer to come online")
}

async fn wait_incoming(
    rx: &mut tokio::sync::mpsc::Receiver<MeshEvent>,
    expected_from: &str,
) -> bridgeway_net::IncomingFile {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            match rx.recv().await {
                Some(MeshEvent::IncomingFile(file)) if file.from_device == expected_from => {
                    return file;
                }
                Some(_) => continue,
                None => panic!("mesh event channel closed"),
            }
        }
    })
    .await
    .expect("timed out waiting for incoming file")
}

async fn wait_clipboard_offer(
    rx: &mut tokio::sync::mpsc::Receiver<MeshEvent>,
    expected_from: &str,
) -> IncomingClipboardOffer {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            match rx.recv().await {
                Some(MeshEvent::ClipboardOffer(offer)) if offer.from_device == expected_from => {
                    return offer;
                }
                Some(_) => continue,
                None => panic!("mesh event channel closed"),
            }
        }
    })
    .await
    .expect("timed out waiting for clipboard offer")
}

async fn wait_clipboard_payload(
    rx: &mut tokio::sync::mpsc::Receiver<MeshEvent>,
    expected_from: &str,
    expected_offer: &str,
) -> IncomingClipboardPayload {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            match rx.recv().await {
                Some(MeshEvent::ClipboardPayload(payload))
                    if payload.from_device == expected_from
                        && payload.offer_id == expected_offer =>
                {
                    return payload;
                }
                Some(_) => continue,
                None => panic!("mesh event channel closed"),
            }
        }
    })
    .await
    .expect("timed out waiting for clipboard payload")
}

async fn wait_clipboard_files(
    rx: &mut tokio::sync::mpsc::Receiver<MeshEvent>,
    expected_from: &str,
    expected_offer: &str,
    expected_count: usize,
) -> Vec<IncomingClipboardFile> {
    tokio::time::timeout(Duration::from_secs(15), async {
        let mut files = Vec::with_capacity(expected_count);
        while files.len() < expected_count {
            match rx.recv().await {
                Some(MeshEvent::IncomingClipboardFile(file))
                    if file.from_device == expected_from && file.offer_id == expected_offer =>
                {
                    files.push(file);
                }
                Some(_) => continue,
                None => panic!("mesh event channel closed"),
            }
        }
        files.sort_by_key(|file| file.file_index);
        files
    })
    .await
    .expect("timed out waiting for clipboard files")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires multicast DNS on the local network"]
async fn two_peers_discover_and_connect() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("bridgeway_net=debug,bridgeway=debug")
        .try_init();
    let fingerprint = "ab".repeat(32);
    let a = make_identity("aaaaaaaaaaaaaaaa", "bridgeway-test-a");
    let b = make_identity("bbbbbbbbbbbbbbbb", "bridgeway-test-b");
    let b_fp = b.cert_fingerprint.clone();
    let a_fp = a.cert_fingerprint.clone();

    let trust_a = Arc::new(Mutex::new(TrustStore::with_path(PathBuf::from(
        "/tmp/opencode/bridgeway-test-a.json",
    ))));
    let trust_b = Arc::new(Mutex::new(TrustStore::with_path(PathBuf::from(
        "/tmp/opencode/bridgeway-test-b.json",
    ))));

    let download_a = tempfile::tempdir().unwrap();
    let download_b = tempfile::tempdir().unwrap();
    let (mesh_a, mut rx_a) = Mesh::start(MeshConfig {
        account_fingerprint: fingerprint.clone(),
        identity: a,
        trust: trust_a.clone(),
        download_dir: Some(download_a.path().to_path_buf()),
    })
    .await
    .expect("mesh A starts");
    let (mesh_b, mut rx_b) = Mesh::start(MeshConfig {
        account_fingerprint: fingerprint,
        identity: b,
        trust: trust_b.clone(),
        download_dir: Some(download_b.path().to_path_buf()),
    })
    .await
    .expect("mesh B starts");

    let peer_b = wait_online(&mut rx_a, "bbbbbbbbbbbbbbbb").await;
    let peer_a = wait_online(&mut rx_b, "aaaaaaaaaaaaaaaa").await;
    assert_eq!(peer_b.hostname, "bridgeway-test-b");
    assert_eq!(peer_a.hostname, "bridgeway-test-a");

    assert!(trust_a.lock().await.is_trusted(&b_fp));
    assert!(trust_b.lock().await.is_trusted(&a_fp));

    let source_dir = tempfile::tempdir().unwrap();
    let source_path = source_dir.path().join("hello.txt");
    let payload = b"bridgeway file transfer\n".repeat(500);
    tokio::fs::write(&source_path, &payload).await.unwrap();
    let transfer_id = mesh_a
        .send_file("bbbbbbbbbbbbbbbb", &source_path, true)
        .await
        .expect("send file");
    let incoming = wait_incoming(&mut rx_b, "aaaaaaaaaaaaaaaa").await;
    assert_eq!(incoming.transfer_id, transfer_id);
    assert!(incoming.auto_open);
    assert_eq!(incoming.mime_type, "text/plain");
    assert_eq!(incoming.local_path, download_b.path().join("hello.txt"));
    assert_eq!(incoming.total_bytes, payload.len() as u64);
    assert_eq!(
        tokio::fs::read(&incoming.local_path).await.unwrap(),
        payload
    );

    // Universal Clipboard: announce an offer, request a MIME type lazily, and
    // receive the payload over a unidirectional stream.
    let clipboard_data = b"hello from bridgeway clipboard\n".to_vec();
    let digest = hex::encode(Sha256::digest(&clipboard_data));
    let mut payloads = std::collections::HashMap::new();
    payloads.insert(
        "text/plain;charset=utf-8".to_string(),
        clipboard_data.clone(),
    );
    let delivered = mesh_a
        .publish_clipboard_offer(
            "offer-1".to_string(),
            vec!["text/plain;charset=utf-8".to_string()],
            payloads,
            clipboard_data.len() as u64,
            digest.clone(),
        )
        .await
        .expect("publish clipboard offer");
    assert_eq!(delivered, 1);
    let offer = wait_clipboard_offer(&mut rx_b, "aaaaaaaaaaaaaaaa").await;
    assert_eq!(offer.offer_id, "offer-1");
    assert_eq!(offer.mime_types, vec!["text/plain;charset=utf-8"]);
    assert_eq!(offer.byte_size, clipboard_data.len() as u64);
    assert_eq!(offer.sha256, digest);

    mesh_b
        .request_clipboard(
            "aaaaaaaaaaaaaaaa",
            &offer.offer_id,
            "text/plain;charset=utf-8",
        )
        .await
        .expect("request clipboard payload");
    let received = wait_clipboard_payload(&mut rx_b, "aaaaaaaaaaaaaaaa", "offer-1").await;
    assert_eq!(received.mime_type, "text/plain;charset=utf-8");
    assert_eq!(received.total_bytes, clipboard_data.len() as u64);
    assert_eq!(received.data, clipboard_data);

    let clipboard_file_dir = tempfile::tempdir().unwrap();
    let first_path = clipboard_file_dir.path().join("first.txt");
    let second_path = clipboard_file_dir.path().join("second.png");
    let first_data = b"first clipboard file".to_vec();
    let second_data = b"second clipboard file".to_vec();
    tokio::fs::write(&first_path, &first_data).await.unwrap();
    tokio::fs::write(&second_path, &second_data).await.unwrap();
    let delivered = mesh_a
        .publish_clipboard_files("file-offer-1".to_string(), vec![first_path, second_path])
        .await
        .expect("publish clipboard files");
    assert_eq!(delivered, 1);
    let eager_transfer = tokio::time::timeout(
        Duration::from_millis(250),
        wait_clipboard_files(&mut rx_b, "aaaaaaaaaaaaaaaa", "file-offer-1", 2),
    )
    .await;
    assert!(
        eager_transfer.is_err(),
        "files must wait for a paste request"
    );

    mesh_b
        .request_clipboard_files("aaaaaaaaaaaaaaaa", "file-offer-1")
        .await
        .expect("request clipboard files on paste");
    let files = wait_clipboard_files(&mut rx_b, "aaaaaaaaaaaaaaaa", "file-offer-1", 2).await;
    assert_eq!(files[0].file_index, 0);
    assert_eq!(files[1].file_index, 1);
    assert_eq!(files[0].file_count, 2);
    assert_eq!(files[0].filename, "first.txt");
    assert_eq!(files[1].filename, "second.png");
    assert_eq!(
        tokio::fs::read(&files[0].local_path).await.unwrap(),
        first_data
    );
    assert_eq!(
        tokio::fs::read(&files[1].local_path).await.unwrap(),
        second_data
    );

    mesh_a.shutdown();
    mesh_b.shutdown();
}
