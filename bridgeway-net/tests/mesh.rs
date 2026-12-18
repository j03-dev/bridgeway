//! End-to-end mesh smoke test: two local peers discover each other over mDNS,
//! complete the QUIC/mTLS handshake and TOFU-trust each other.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use bridgeway_identity::{DeviceIdentity, TrustStore, cert_fingerprint, generate_key_material};
use bridgeway_net::{Mesh, MeshConfig, MeshEvent, PeerInfo};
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

    let (mesh_a, mut rx_a) = Mesh::start(MeshConfig {
        account_fingerprint: fingerprint.clone(),
        identity: a,
        trust: trust_a.clone(),
    })
    .await
    .expect("mesh A starts");
    let (mesh_b, mut rx_b) = Mesh::start(MeshConfig {
        account_fingerprint: fingerprint,
        identity: b,
        trust: trust_b.clone(),
    })
    .await
    .expect("mesh B starts");

    let peer_b = wait_online(&mut rx_a, "bbbbbbbbbbbbbbbb").await;
    let peer_a = wait_online(&mut rx_b, "aaaaaaaaaaaaaaaa").await;
    assert_eq!(peer_b.hostname, "bridgeway-test-b");
    assert_eq!(peer_a.hostname, "bridgeway-test-a");

    assert!(trust_a.lock().await.is_trusted(&b_fp));
    assert!(trust_b.lock().await.is_trusted(&a_fp));

    mesh_a.shutdown();
    mesh_b.shutdown();
}
