//! Core surfaces behind the CLI: version_line, the blocking protocol-4 client,
//! single-owner host lock and passive endpoint admission.

use std::io::{BufRead as _, BufReader, Write as _};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use warp_agent_core::client::{self, DoorClient, DoorClientError, EndpointProbe};
use warp_agent_core::door::DoorServer;
use warp_agent_core::harness::HarnessRegistry;
use warp_agent_core::host::{HostLock, INSTANCE_LOCK_FILE, StartFlight, read_lock_info_in};
use warp_agent_core::runtime::{RuntimePaths, RuntimeService};
use warp_agent_core::version_line;

fn scratch(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "warp-agent-cli-core-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|time| time.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("scratch root");
    root
}

fn write_endpoint(dir: &Path, port: u16, token: &str) {
    std::fs::create_dir_all(dir).expect("endpoint dir");
    std::fs::write(dir.join("ipc.port"), format!("{port}\n")).expect("port file");
    std::fs::write(dir.join("ipc.token"), format!("{token}\n")).expect("token file");
}

#[test]
fn version_line_follows_the_family_contract() {
    let line = version_line();
    assert!(line.starts_with("Warp Agent "), "{line}");
    assert!(line.contains(" ("), "{line}");
    assert!(line.contains(") · "), "{line}");
    assert!(line.contains(warp_agent_core::VERSION), "{line}");
}

#[test]
fn host_lock_is_exclusive_and_reads_its_diagnostic_pid() {
    let dir = scratch("lock");
    let first = HostLock::acquire_in(&dir)
        .expect("acquire")
        .expect("first lock");
    assert_eq!(first.path(), dir.join(INSTANCE_LOCK_FILE));
    let info = read_lock_info_in(&dir).expect("lock info");
    assert_eq!(info.pid, std::process::id());
    assert_eq!(info.version, warp_agent_core::VERSION);
    assert!(
        HostLock::acquire_in(&dir).expect("attempt").is_none(),
        "a second owner must not take the live lock"
    );
    drop(first);
    let again = HostLock::acquire_in(&dir)
        .expect("reacquire")
        .expect("stale file is re-lockable");
    drop(again);

    // The short-lived start flight serializes concurrent starters too.
    let flight = StartFlight::try_acquire_in(&dir)
        .expect("flight")
        .expect("first starter");
    assert!(flight.path().ends_with("start.lock"));
    assert!(
        StartFlight::try_acquire_in(&dir)
            .expect("attempt")
            .is_none(),
        "a second starter must not join a live start flight"
    );
    drop(flight);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn client_connects_authenticates_pings_requests_pushes_and_shutdown() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("listener");
    let port = listener.local_addr().expect("addr").port();
    let dir = scratch("client");
    write_endpoint(&dir, port, "client-token");
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept");
        let mut writer = stream.try_clone().expect("clone");
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).expect("auth line");
        let auth: Value = serde_json::from_str(line.trim()).expect("auth frame");
        assert_eq!(auth["auth"], "client-token");
        writeln!(writer, "{}", json!({"ok": true})).expect("welcome");
        writer.flush().expect("flush");
        loop {
            line.clear();
            if reader.read_line(&mut line).expect("request line") == 0 {
                return;
            }
            let frame: Value = serde_json::from_str(line.trim()).expect("request frame");
            let id = frame["id"].as_u64().expect("id");
            match frame["cmd"].as_str().expect("cmd") {
                "ping" => {
                    // A push before the ping answer must not satisfy the ping.
                    writeln!(writer, "{}", json!({"event": "status", "data": {}})).expect("push");
                    writeln!(
                        writer,
                        "{}",
                        json!({"id": id, "ok": true, "version": 4, "app": "warp-agent"})
                    )
                    .expect("pong");
                }
                "status" => {
                    writeln!(writer, "{}", json!({"event": "focus", "reason": "test"}))
                        .expect("push");
                    writeln!(
                        writer,
                        "{}",
                        json!({"id": id, "ok": true, "status": "fake", "sentinel": [1, 2, 3]})
                    )
                    .expect("status answer");
                }
                "shutdown" => {
                    writeln!(
                        writer,
                        "{}",
                        json!({"id": id, "ok": true, "shutting_down": true})
                    )
                    .expect("shutdown answer");
                    writer.flush().expect("flush");
                    return;
                }
                other => panic!("unexpected command {other}"),
            }
            writer.flush().expect("flush");
        }
    });
    let mut client = DoorClient::connect_in(&dir, Duration::from_secs(2)).expect("connect");
    assert_eq!(client.port(), port);
    let started = Instant::now();
    let (answer, pushes) = client
        .request_with_pushes("status", json!({}), Duration::from_secs(2))
        .expect("status");
    assert_eq!(answer["sentinel"], json!([1, 2, 3]));
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "request push handling bounded"
    );
    assert!(
        pushes.iter().any(|frame| frame["event"] == "focus"),
        "pushes returned with the answer: {pushes:?}"
    );
    let shutdown = client.shutdown(Duration::from_secs(2)).expect("shutdown");
    assert_eq!(shutdown["shutting_down"], true);
    drop(client);
    server.join().expect("fake server");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn client_rejects_an_old_protocol_owner_without_stealing() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("listener");
    let port = listener.local_addr().expect("addr").port();
    let dir = scratch("old");
    write_endpoint(&dir, port, "old-token");
    let server = std::thread::spawn(move || {
        // Keep the old owner live for both the client connect and the passive
        // probe; each connection answers auth + a protocol-3 ping.
        for _ in 0..2 {
            let (stream, _) = listener.accept().expect("accept");
            let mut writer = stream.try_clone().expect("clone");
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).expect("auth");
            writeln!(writer, "{}", json!({"ok": true})).expect("welcome");
            line.clear();
            reader.read_line(&mut line).expect("ping");
            let ping: Value = serde_json::from_str(line.trim()).expect("ping frame");
            writeln!(
                writer,
                "{}",
                json!({"id": ping["id"], "ok": true, "version": 3, "app": "warp-agent"})
            )
            .expect("old pong");
            writer.flush().expect("flush");
        }
    });
    let error = match DoorClient::connect_in(&dir, Duration::from_secs(2)) {
        Ok(_) => panic!("a protocol-3 owner must not connect"),
        Err(error) => error,
    };
    assert_eq!(error, DoorClientError::OldProtocol { version: Some(3) });
    assert_eq!(
        client::probe_in(&dir, Duration::from_secs(2)),
        EndpointProbe::OldProtocol { version: Some(3) }
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("ipc.port"))
            .expect("port remains")
            .trim(),
        port.to_string(),
        "passive probe leaves the old endpoint untouched"
    );
    server.join().expect("old server");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn client_does_not_truncate_a_wide_ping_version_into_protocol_four() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("listener");
    let port = listener.local_addr().expect("addr").port();
    let dir = scratch("wide-version");
    write_endpoint(&dir, port, "wide-token");
    let server = std::thread::spawn(move || {
        for _ in 0..2 {
            let (stream, _) = listener.accept().expect("accept");
            let mut writer = stream.try_clone().expect("clone");
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).expect("auth");
            writeln!(writer, "{}", json!({"ok": true})).expect("welcome");
            line.clear();
            reader.read_line(&mut line).expect("ping");
            let ping: Value = serde_json::from_str(line.trim()).expect("ping frame");
            writeln!(
                writer,
                "{}",
                json!({"id": ping["id"], "ok": true, "version": 4_294_967_300u64, "app": "warp-agent"})
            )
            .expect("wide pong");
            writer.flush().expect("flush");
        }
    });
    let error = match DoorClient::connect_in(&dir, Duration::from_secs(2)) {
        Ok(_) => panic!("a wide version must not pass as protocol 4"),
        Err(error) => error,
    };
    assert_eq!(error, DoorClientError::OldProtocol { version: None });
    assert_eq!(
        client::probe_in(&dir, Duration::from_secs(2)),
        EndpointProbe::OldProtocol { version: None }
    );
    server.join().expect("wide server");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn door_server_endpoint_is_ready_then_absent_after_shutdown() {
    let root = scratch("door");
    let endpoint = root.join("agent");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    let service = RuntimeService::with_paths(
        HarnessRegistry::new(),
        RuntimePaths::under(root.join("state")),
    );
    let door = runtime
        .block_on(DoorServer::start(service, endpoint.clone()))
        .expect("door starts");
    let port = door.port();
    assert_eq!(
        client::probe_in(&endpoint, Duration::from_secs(2)),
        EndpointProbe::Ready { port }
    );
    let mut client = DoorClient::connect_in(&endpoint, Duration::from_secs(2)).expect("client");
    let status = client
        .request("status", json!({}), Duration::from_secs(2))
        .expect("status");
    assert_eq!(status["pid"], std::process::id());
    let shutdown = client.shutdown(Duration::from_secs(2)).expect("shutdown");
    assert_eq!(shutdown["shutting_down"], true);
    drop(client);
    runtime.block_on(door.wait()).expect("door exits");
    assert_eq!(
        client::probe_in(&endpoint, Duration::from_millis(300)),
        EndpointProbe::NotRunning
    );
    assert!(!endpoint.join("ipc.port").exists());
    assert!(!endpoint.join("ipc.token").exists());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn door_start_admission_refuses_to_overwrite_a_foreign_publication() {
    let root = scratch("admission");
    let endpoint = root.join("agent");
    std::fs::create_dir_all(&endpoint).expect("endpoint dir");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    let service = RuntimeService::with_paths(
        HarnessRegistry::new(),
        RuntimePaths::under(root.join("state")),
    );
    let admit_endpoint = endpoint.clone();
    let result = runtime.block_on(DoorServer::start_admitted(
        service,
        endpoint.clone(),
        move |_port| {
            // A foreign owner publishes at the exact admission boundary.
            std::fs::write(admit_endpoint.join("ipc.port"), "45000\n").expect("foreign port");
            std::fs::write(admit_endpoint.join("ipc.token"), "foreign-token\n")
                .expect("foreign token");
            Err("old Warp Agent window owns the door; close/update it".to_string())
        },
    ));
    assert!(result.is_err(), "admission refusal must fail door start");
    assert_eq!(
        std::fs::read_to_string(endpoint.join("ipc.port")).expect("foreign port remains"),
        "45000\n",
        "the door must not publish over the foreign owner"
    );
    assert_eq!(
        std::fs::read_to_string(endpoint.join("ipc.token")).expect("foreign token remains"),
        "foreign-token\n"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn door_start_admitted_allows_stale_endpoint_files_naming_its_own_bound_port() {
    let root = scratch("same-port-stale");
    let endpoint = root.join("agent");
    std::fs::create_dir_all(&endpoint).expect("endpoint dir");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    let service = RuntimeService::with_paths(
        HarnessRegistry::new(),
        RuntimePaths::under(root.join("state")),
    );
    let admit_endpoint = endpoint.clone();
    let result = runtime.block_on(DoorServer::start_admitted(
        service,
        endpoint.clone(),
        move |bound_port| {
            // Reproduce a stale publication that names the very loopback port
            // this door has just bound but is not accepting on yet.
            std::fs::write(admit_endpoint.join("ipc.port"), format!("{bound_port}\n"))
                .expect("stale port");
            std::fs::write(admit_endpoint.join("ipc.token"), "stale-token\n").expect("stale token");
            warp_agent_core::host::admit_endpoint_publication(&admit_endpoint, bound_port)
        },
    ));
    let door = result.expect("stale same-port files must be admitted and replaced");
    let port = door.port();
    assert_eq!(
        std::fs::read_to_string(endpoint.join("ipc.port")).expect("published port"),
        format!("{port}\n")
    );
    assert_ne!(
        std::fs::read_to_string(endpoint.join("ipc.token"))
            .expect("published token")
            .trim(),
        "stale-token",
        "the door replaced the stale token"
    );
    assert_eq!(
        client::probe_in(&endpoint, Duration::from_secs(3)),
        EndpointProbe::Ready { port }
    );
    runtime.block_on(door.shutdown()).expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}
