//! End-to-end mesh smoke test: two local peers discover each other over mDNS,
//! complete the QUIC/mTLS handshake and TOFU-trust each other.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use bridgeway_identity::{DeviceIdentity, TrustStore, cert_fingerprint, generate_key_material};
use bridgeway_net::{
    IncomingCastAnswer, IncomingCastInputEvent, IncomingCastOffer, IncomingClipboardFile,
    IncomingClipboardOffer, IncomingClipboardPayload, IncomingEdgeAssignment, IncomingInputHandoff,
    IncomingInputHandoffAnswer, IncomingInputRelay, IncomingInputRelease, IncomingMediaChunk,
    InputRelayEvent, Mesh, MeshConfig, MeshEvent, PeerInfo,
};
use bridgeway_proto::{CastKind, InputEventType, PointerAxis};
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

async fn wait_cast_offer(
    rx: &mut tokio::sync::mpsc::Receiver<MeshEvent>,
    expected_from: &str,
    expected_session: &str,
) -> IncomingCastOffer {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            match rx.recv().await {
                Some(MeshEvent::IncomingCastOffer(offer))
                    if offer.from_device == expected_from
                        && offer.session_id == expected_session =>
                {
                    return offer;
                }
                Some(_) => continue,
                None => panic!("mesh event channel closed"),
            }
        }
    })
    .await
    .expect("timed out waiting for cast offer")
}

async fn wait_cast_answer(
    rx: &mut tokio::sync::mpsc::Receiver<MeshEvent>,
    expected_from: &str,
    expected_session: &str,
) -> IncomingCastAnswer {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            match rx.recv().await {
                Some(MeshEvent::CastAnswer(answer))
                    if answer.from_device == expected_from
                        && answer.session_id == expected_session =>
                {
                    return answer;
                }
                Some(_) => continue,
                None => panic!("mesh event channel closed"),
            }
        }
    })
    .await
    .expect("timed out waiting for cast answer")
}

async fn wait_cast_input(
    rx: &mut tokio::sync::mpsc::Receiver<MeshEvent>,
    expected_from: &str,
    expected_session: &str,
) -> IncomingCastInputEvent {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            match rx.recv().await {
                Some(MeshEvent::CastInputEvent(event))
                    if event.from_device == expected_from
                        && event.session_id == expected_session =>
                {
                    return event;
                }
                Some(_) => continue,
                None => panic!("mesh event channel closed"),
            }
        }
    })
    .await
    .expect("timed out waiting for cast input")
}

async fn wait_media_chunk(
    rx: &mut tokio::sync::mpsc::Receiver<MeshEvent>,
    expected_from: &str,
    expected_session: &str,
) -> IncomingMediaChunk {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            match rx.recv().await {
                Some(MeshEvent::MediaChunk(chunk))
                    if chunk.from_device == expected_from
                        && chunk.session_id == expected_session =>
                {
                    return chunk;
                }
                Some(_) => continue,
                None => panic!("mesh event channel closed"),
            }
        }
    })
    .await
    .expect("timed out waiting for media chunk")
}

async fn wait_media_end(
    rx: &mut tokio::sync::mpsc::Receiver<MeshEvent>,
    expected_from: &str,
    expected_session: &str,
) {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            match rx.recv().await {
                Some(MeshEvent::MediaStreamEnded(ended))
                    if ended.from_device == expected_from
                        && ended.session_id == expected_session =>
                {
                    return;
                }
                Some(_) => continue,
                None => panic!("mesh event channel closed"),
            }
        }
    })
    .await
    .expect("timed out waiting for media stream end")
}

async fn wait_edge_assignment(
    rx: &mut tokio::sync::mpsc::Receiver<MeshEvent>,
    expected_from: &str,
    expected_edge: &str,
) -> IncomingEdgeAssignment {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            match rx.recv().await {
                Some(MeshEvent::EdgeAssignment(assignment))
                    if assignment.from_device == expected_from
                        && assignment.edge == expected_edge =>
                {
                    return assignment;
                }
                Some(_) => continue,
                None => panic!("mesh event channel closed"),
            }
        }
    })
    .await
    .expect("timed out waiting for edge assignment")
}

async fn wait_input_handoff(
    rx: &mut tokio::sync::mpsc::Receiver<MeshEvent>,
    expected_from: &str,
    expected_session: &str,
) -> IncomingInputHandoff {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            match rx.recv().await {
                Some(MeshEvent::InputHandoff(handoff))
                    if handoff.from_device == expected_from
                        && handoff.session_id == expected_session =>
                {
                    return handoff;
                }
                Some(_) => continue,
                None => panic!("mesh event channel closed"),
            }
        }
    })
    .await
    .expect("timed out waiting for input handoff")
}

async fn wait_input_handoff_answer(
    rx: &mut tokio::sync::mpsc::Receiver<MeshEvent>,
    expected_from: &str,
    expected_session: &str,
) -> IncomingInputHandoffAnswer {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            match rx.recv().await {
                Some(MeshEvent::InputHandoffAnswer(answer))
                    if answer.from_device == expected_from
                        && answer.session_id == expected_session =>
                {
                    return answer;
                }
                Some(_) => continue,
                None => panic!("mesh event channel closed"),
            }
        }
    })
    .await
    .expect("timed out waiting for input handoff answer")
}

async fn wait_input_release(
    rx: &mut tokio::sync::mpsc::Receiver<MeshEvent>,
    expected_from: &str,
    expected_session: &str,
) -> IncomingInputRelease {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            match rx.recv().await {
                Some(MeshEvent::InputReleased(release))
                    if release.from_device == expected_from
                        && release.session_id == expected_session =>
                {
                    return release;
                }
                Some(_) => continue,
                None => panic!("mesh event channel closed"),
            }
        }
    })
    .await
    .expect("timed out waiting for input release")
}

async fn wait_input_relay(
    rx: &mut tokio::sync::mpsc::Receiver<MeshEvent>,
    expected_from: &str,
    expected_session: &str,
) -> IncomingInputRelay {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            match rx.recv().await {
                Some(MeshEvent::InputRelay(relay))
                    if relay.from_device == expected_from
                        && relay.session_id == expected_session =>
                {
                    return relay;
                }
                Some(_) => continue,
                None => panic!("mesh event channel closed"),
            }
        }
    })
    .await
    .expect("timed out waiting for input relay")
}

async fn wait_cast_stopped(
    rx: &mut tokio::sync::mpsc::Receiver<MeshEvent>,
    expected_from: &str,
    expected_session: &str,
) {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            match rx.recv().await {
                Some(MeshEvent::CastStopped(stopped))
                    if stopped.from_device == expected_from
                        && stopped.session_id == expected_session =>
                {
                    return;
                }
                Some(_) => continue,
                None => panic!("mesh event channel closed"),
            }
        }
    })
    .await
    .expect("timed out waiting for cast stop")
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

    tokio::time::sleep(Duration::from_secs(35)).await;
    assert!(
        mesh_a
            .peers()
            .await
            .iter()
            .any(|peer| peer.device_id == "bbbbbbbbbbbbbbbb" && peer.online),
        "peer A marked peer B offline after an idle period"
    );
    assert!(
        mesh_b
            .peers()
            .await
            .iter()
            .any(|peer| peer.device_id == "aaaaaaaaaaaaaaaa" && peer.online),
        "peer B marked peer A offline after an idle period"
    );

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

    mesh_a
        .offer_cast(
            "bbbbbbbbbbbbbbbb",
            "cast-rejected".to_string(),
            CastKind::Window,
            "Editor".to_string(),
            1280,
            720,
            "video/x-h264".to_string(),
        )
        .await
        .expect("offer rejected cast");
    let rejected_offer = wait_cast_offer(&mut rx_b, "aaaaaaaaaaaaaaaa", "cast-rejected").await;
    assert_eq!(rejected_offer.kind, CastKind::Window);
    mesh_b
        .answer_cast("aaaaaaaaaaaaaaaa", "cast-rejected", false)
        .await
        .expect("reject cast");
    let rejected = wait_cast_answer(&mut rx_a, "bbbbbbbbbbbbbbbb", "cast-rejected").await;
    assert!(!rejected.accepted);
    assert!(
        mesh_b
            .send_cast_input(
                "aaaaaaaaaaaaaaaa",
                "cast-rejected",
                InputEventType::Key,
                0.5,
                0.5,
                0x61,
                1,
            )
            .await
            .is_err(),
        "rejected casts must not relay input"
    );

    mesh_a
        .offer_cast(
            "bbbbbbbbbbbbbbbb",
            "cast-active".to_string(),
            CastKind::Window,
            "Editor".to_string(),
            1280,
            720,
            "video/x-h264".to_string(),
        )
        .await
        .expect("offer active cast");
    let _ = wait_cast_offer(&mut rx_b, "aaaaaaaaaaaaaaaa", "cast-active").await;
    assert!(
        mesh_a
            .open_media_stream("bbbbbbbbbbbbbbbb", "cast-active")
            .await
            .is_err(),
        "media must not start before receiver acceptance"
    );
    mesh_b
        .answer_cast("aaaaaaaaaaaaaaaa", "cast-active", true)
        .await
        .expect("accept cast");
    let accepted = wait_cast_answer(&mut rx_a, "bbbbbbbbbbbbbbbb", "cast-active").await;
    assert!(accepted.accepted);

    assert!(
        mesh_a
            .send_cast_input(
                "bbbbbbbbbbbbbbbb",
                "cast-active",
                InputEventType::Key,
                0.5,
                0.5,
                0x61,
                1,
            )
            .await
            .is_err(),
        "the source side must not originate viewer input"
    );
    mesh_b
        .send_cast_input(
            "aaaaaaaaaaaaaaaa",
            "cast-active",
            InputEventType::Key,
            0.5,
            0.5,
            0x61,
            1,
        )
        .await
        .expect("send viewer input to source");
    let input = wait_cast_input(&mut rx_a, "bbbbbbbbbbbbbbbb", "cast-active").await;
    assert_eq!(input.event_type, InputEventType::Key);
    assert_eq!(input.button_or_key, 0x61);
    assert_eq!(input.state, 1);
    assert!(
        mesh_b
            .send_cast_input(
                "aaaaaaaaaaaaaaaa",
                "cast-active",
                InputEventType::Motion,
                1.5,
                0.5,
                0,
                0,
            )
            .await
            .is_err(),
        "input coordinates outside [0, 1] must be rejected"
    );

    let mut media = mesh_a
        .open_media_stream("bbbbbbbbbbbbbbbb", "cast-active")
        .await
        .expect("open accepted cast media stream");
    media
        .write_chunk(b"h264-packet-1")
        .await
        .expect("write packet 1");
    media
        .write_chunk(b"h264-packet-2")
        .await
        .expect("write packet 2");
    media.finish().expect("finish media stream");
    let packet_1 = wait_media_chunk(&mut rx_b, "aaaaaaaaaaaaaaaa", "cast-active").await;
    let packet_2 = wait_media_chunk(&mut rx_b, "aaaaaaaaaaaaaaaa", "cast-active").await;
    assert_eq!(packet_1.data, b"h264-packet-1");
    assert_eq!(packet_2.data, b"h264-packet-2");
    wait_media_end(&mut rx_b, "aaaaaaaaaaaaaaaa", "cast-active").await;

    mesh_b
        .stop_cast("aaaaaaaaaaaaaaaa", "cast-active")
        .await
        .expect("stop cast from receiver");
    wait_cast_stopped(&mut rx_a, "bbbbbbbbbbbbbbbb", "cast-active").await;
    assert!(
        mesh_b
            .send_cast_input(
                "aaaaaaaaaaaaaaaa",
                "cast-active",
                InputEventType::Key,
                0.5,
                0.5,
                0x61,
                1,
            )
            .await
            .is_err(),
        "stopped casts must not relay input"
    );

    mesh_a
        .offer_cast(
            "bbbbbbbbbbbbbbbb",
            "cast-cancel".to_string(),
            CastKind::Window,
            "Editor".to_string(),
            1280,
            720,
            "video/x-h264".to_string(),
        )
        .await
        .expect("offer cancellable cast");
    let _ = wait_cast_offer(&mut rx_b, "aaaaaaaaaaaaaaaa", "cast-cancel").await;
    mesh_b
        .answer_cast("aaaaaaaaaaaaaaaa", "cast-cancel", true)
        .await
        .expect("accept cancellable cast");
    let accepted = wait_cast_answer(&mut rx_a, "bbbbbbbbbbbbbbbb", "cast-cancel").await;
    assert!(accepted.accepted);
    let mut media = mesh_a
        .open_media_stream("bbbbbbbbbbbbbbbb", "cast-cancel")
        .await
        .expect("open cancellable media stream");
    mesh_b
        .stop_cast("aaaaaaaaaaaaaaaa", "cast-cancel")
        .await
        .expect("stop cast during media stream");
    wait_cast_stopped(&mut rx_a, "bbbbbbbbbbbbbbbb", "cast-cancel").await;
    assert!(
        media.write_chunk(b"after stop").await.is_err(),
        "stopping a cast must cancel its media writer"
    );

    // Universal Control: assign screen edges, negotiate a handoff, relay
    // pointer/button/scroll/keyboard input, and release the session.
    mesh_a
        .set_edge("bbbbbbbbbbbbbbbb", "right")
        .await
        .expect("assign A right edge to B");
    wait_edge_assignment(&mut rx_b, "aaaaaaaaaaaaaaaa", "right").await;
    mesh_b
        .set_edge("aaaaaaaaaaaaaaaa", "left")
        .await
        .expect("assign B left edge to A");
    wait_edge_assignment(&mut rx_a, "bbbbbbbbbbbbbbbb", "left").await;

    mesh_a
        .offer_input_handoff("bbbbbbbbbbbbbbbb", "uc-1".to_string(), "right", 1920, 1080)
        .await
        .expect("offer input handoff");
    let handoff = wait_input_handoff(&mut rx_b, "aaaaaaaaaaaaaaaa", "uc-1").await;
    assert_eq!(handoff.edge, "right");
    assert_eq!((handoff.width, handoff.height), (1920, 1080));
    assert!(
        mesh_a
            .send_input_relay(
                "bbbbbbbbbbbbbbbb",
                "uc-1",
                InputRelayEvent::Motion { dx: 1.0, dy: 2.0 },
            )
            .await
            .is_err(),
        "input must not relay before the receiver accepts the handoff"
    );
    mesh_b
        .answer_input_handoff("aaaaaaaaaaaaaaaa", "uc-1", true)
        .await
        .expect("accept input handoff");
    let answer = wait_input_handoff_answer(&mut rx_a, "bbbbbbbbbbbbbbbb", "uc-1").await;
    assert!(answer.accepted);
    assert!(
        mesh_b
            .answer_input_handoff("aaaaaaaaaaaaaaaa", "uc-1", true)
            .await
            .is_err(),
        "an incoming handoff can only be answered once"
    );

    mesh_a
        .send_input_relay(
            "bbbbbbbbbbbbbbbb",
            "uc-1",
            InputRelayEvent::Motion { dx: 1.5, dy: -2.0 },
        )
        .await
        .expect("relay pointer motion");
    let relayed = wait_input_relay(&mut rx_b, "aaaaaaaaaaaaaaaa", "uc-1").await;
    assert_eq!(relayed.event, InputRelayEvent::Motion { dx: 1.5, dy: -2.0 });
    mesh_a
        .send_input_relay(
            "bbbbbbbbbbbbbbbb",
            "uc-1",
            InputRelayEvent::Button {
                button: 0x110,
                pressed: true,
            },
        )
        .await
        .expect("relay pointer button");
    let relayed = wait_input_relay(&mut rx_b, "aaaaaaaaaaaaaaaa", "uc-1").await;
    assert_eq!(
        relayed.event,
        InputRelayEvent::Button {
            button: 0x110,
            pressed: true
        }
    );
    mesh_a
        .send_input_relay(
            "bbbbbbbbbbbbbbbb",
            "uc-1",
            InputRelayEvent::Axis {
                axis: PointerAxis::Vertical,
                steps: -2,
            },
        )
        .await
        .expect("relay scroll axis");
    let relayed = wait_input_relay(&mut rx_b, "aaaaaaaaaaaaaaaa", "uc-1").await;
    assert_eq!(
        relayed.event,
        InputRelayEvent::Axis {
            axis: PointerAxis::Vertical,
            steps: -2
        }
    );
    mesh_a
        .send_input_relay(
            "bbbbbbbbbbbbbbbb",
            "uc-1",
            InputRelayEvent::Key {
                keycode: 30,
                pressed: true,
            },
        )
        .await
        .expect("relay keyboard key");
    let relayed = wait_input_relay(&mut rx_b, "aaaaaaaaaaaaaaaa", "uc-1").await;
    assert_eq!(
        relayed.event,
        InputRelayEvent::Key {
            keycode: 30,
            pressed: true
        }
    );

    mesh_a
        .send_input_release("bbbbbbbbbbbbbbbb", "uc-1")
        .await
        .expect("release input session");
    wait_input_release(&mut rx_b, "aaaaaaaaaaaaaaaa", "uc-1").await;
    assert!(
        mesh_a
            .send_input_relay(
                "bbbbbbbbbbbbbbbb",
                "uc-1",
                InputRelayEvent::Motion { dx: 1.0, dy: 1.0 },
            )
            .await
            .is_err(),
        "released input sessions must not relay input"
    );

    // Rejecting a handoff, and rejecting a handoff whose edge no longer matches.
    mesh_a
        .set_edge("bbbbbbbbbbbbbbbb", "bottom")
        .await
        .expect("reassign A edge to B");
    wait_edge_assignment(&mut rx_b, "aaaaaaaaaaaaaaaa", "bottom").await;
    mesh_a
        .offer_input_handoff(
            "bbbbbbbbbbbbbbbb",
            "uc-rejected".to_string(),
            "bottom",
            1280,
            720,
        )
        .await
        .expect("offer rejected handoff");
    wait_input_handoff(&mut rx_b, "aaaaaaaaaaaaaaaa", "uc-rejected").await;
    mesh_b
        .answer_input_handoff("aaaaaaaaaaaaaaaa", "uc-rejected", false)
        .await
        .expect("reject handoff");
    let rejected = wait_input_handoff_answer(&mut rx_a, "bbbbbbbbbbbbbbbb", "uc-rejected").await;
    assert!(!rejected.accepted);
    assert!(
        mesh_a
            .send_input_relay(
                "bbbbbbbbbbbbbbbb",
                "uc-rejected",
                InputRelayEvent::Motion { dx: 1.0, dy: 1.0 },
            )
            .await
            .is_err(),
        "rejected handoffs must not relay input"
    );

    mesh_b
        .set_edge("aaaaaaaaaaaaaaaa", "none")
        .await
        .expect("clear B edge assignment to A");
    wait_edge_assignment(&mut rx_a, "bbbbbbbbbbbbbbbb", "none").await;
    mesh_a
        .set_edge("bbbbbbbbbbbbbbbb", "none")
        .await
        .expect("clear A edge assignment to B");
    wait_edge_assignment(&mut rx_b, "aaaaaaaaaaaaaaaa", "none").await;
    assert!(
        mesh_a
            .offer_input_handoff(
                "bbbbbbbbbbbbbbbb",
                "uc-unassigned".to_string(),
                "bottom",
                1280,
                720
            )
            .await
            .is_err(),
        "handoffs require an assigned edge"
    );

    mesh_a
        .offer_cast(
            "bbbbbbbbbbbbbbbb",
            "cast-disconnect".to_string(),
            CastKind::Window,
            "Editor".to_string(),
            1280,
            720,
            "video/x-h264".to_string(),
        )
        .await
        .expect("offer disconnect cast");
    let _ = wait_cast_offer(&mut rx_b, "aaaaaaaaaaaaaaaa", "cast-disconnect").await;
    mesh_b
        .answer_cast("aaaaaaaaaaaaaaaa", "cast-disconnect", true)
        .await
        .expect("accept disconnect cast");
    let accepted = wait_cast_answer(&mut rx_a, "bbbbbbbbbbbbbbbb", "cast-disconnect").await;
    assert!(accepted.accepted);

    mesh_a
        .set_edge("bbbbbbbbbbbbbbbb", "right")
        .await
        .expect("assign A edge for disconnect test");
    wait_edge_assignment(&mut rx_b, "aaaaaaaaaaaaaaaa", "right").await;
    mesh_a
        .offer_input_handoff(
            "bbbbbbbbbbbbbbbb",
            "uc-disconnect".to_string(),
            "right",
            1920,
            1080,
        )
        .await
        .expect("offer handoff before disconnect");
    wait_input_handoff(&mut rx_b, "aaaaaaaaaaaaaaaa", "uc-disconnect").await;
    mesh_b
        .answer_input_handoff("aaaaaaaaaaaaaaaa", "uc-disconnect", true)
        .await
        .expect("accept handoff before disconnect");
    let accepted = wait_input_handoff_answer(&mut rx_a, "bbbbbbbbbbbbbbbb", "uc-disconnect").await;
    assert!(accepted.accepted);
    mesh_b.shutdown();
    wait_cast_stopped(&mut rx_a, "bbbbbbbbbbbbbbbb", "cast-disconnect").await;
    wait_input_release(&mut rx_a, "bbbbbbbbbbbbbbbb", "uc-disconnect").await;

    mesh_a.shutdown();
}
