//! Reusable blocking protocol-4 door client for the CLI and other headless
//! clients. It reads the published endpoint files, authenticates once, verifies
//! the exact protocol-4 ping, and handles request/answer frames while skipping
//! (and optionally returning) unsolicited pushes. No UI, legacy net thread or
//! async runtime is involved.

use std::io::{self, BufRead as _, Read as _, Write as _};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use warpui_kit_platform::door::{self, MAX_LINE, PROTOCOL, cmd};

use crate::paths::AppPaths;
use crate::protocol::APP;

const MAX_SKIPPED_PUSHES: usize = 256;

/// Named failures from the blocking protocol-4 client and passive probe.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DoorClientError {
    /// No endpoint files, no loopback listener accepted the connection (a
    /// closed port that times out instead of refusing counts here), or the
    /// connection ended before a reply.
    NotRunning,
    /// The door rejected the published token.
    AuthRefused,
    /// A live owner answered, but not as protocol 4 / the Warp Agent app.
    OldProtocol { version: Option<u32> },
    /// A live listener accepted the TCP connection but the auth/ping/request
    /// handshake did not finish within the bound. A connect that never
    /// completes on loopback is a dead endpoint ([`Self::NotRunning`]), not an
    /// unresponsive owner.
    Timeout { waited: Duration },
    /// The host answered a request with a named error.
    Door(String),
    /// Socket/protocol failure on an otherwise connected door.
    Transport(String),
}

impl std::fmt::Display for DoorClientError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotRunning => formatter.write_str("Warp Agent host is not running"),
            Self::AuthRefused => {
                formatter.write_str("the Warp Agent door rejected the endpoint token")
            }
            Self::OldProtocol {
                version: Some(version),
            } => write!(
                formatter,
                "an old Warp Agent window owns the door (protocol {version}); close/update it"
            ),
            Self::OldProtocol { version: None } => formatter
                .write_str("an old or unknown process owns the Warp Agent door; close/update it"),
            Self::Timeout { waited } => {
                write!(
                    formatter,
                    "the Warp Agent door did not answer within {waited:?}"
                )
            }
            Self::Door(error) => formatter.write_str(error),
            Self::Transport(error) => {
                write!(formatter, "Warp Agent door transport failed: {error}")
            }
        }
    }
}

impl std::error::Error for DoorClientError {}

/// Result of a passive endpoint probe. Never starts a host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndpointProbe {
    Ready { port: u16 },
    NotRunning,
    AuthRefused,
    OldProtocol { version: Option<u32> },
    Timeout,
}

impl EndpointProbe {
    pub fn is_ready(self) -> bool {
        matches!(self, Self::Ready { .. })
    }
}

/// One authenticated, protocol-4-verified blocking door connection.
pub struct DoorClient {
    reader: std::io::BufReader<TcpStream>,
    port: u16,
    next_id: u64,
}

impl DoorClient {
    /// Connect passively to the default app endpoint (`~/.warp/agent`).
    pub fn connect_default(timeout: Duration) -> Result<Self, DoorClientError> {
        Self::connect_in(&AppPaths::config_dir(), timeout)
    }

    /// Connect to an endpoint directory, reading `ipc.port`/`ipc.token`,
    /// authenticating, and verifying `ping` answers protocol 4 / `warp-agent`.
    pub fn connect_in(dir: &Path, timeout: Duration) -> Result<Self, DoorClientError> {
        let proxy = door::read_endpoint_in(dir).ok_or(DoorClientError::NotRunning)?;
        Self::connect_endpoint(proxy.0, &proxy.1, timeout)
    }

    /// Connect to an explicit port/token (used by tests and already-read
    /// endpoints).
    pub fn connect_endpoint(
        port: u16,
        token: &str,
        timeout: Duration,
    ) -> Result<Self, DoorClientError> {
        let started = Instant::now();
        let deadline = started + timeout.max(Duration::from_millis(1));
        let address = SocketAddr::from(([127, 0, 0, 1], port));
        let remaining = remaining(deadline, started)?;
        let stream = TcpStream::connect_timeout(&address, remaining).map_err(connect_error)?;
        let _ = stream.set_nodelay(true);
        let mut client = Self {
            reader: std::io::BufReader::new(stream),
            port,
            next_id: 1,
        };

        let auth = json!({"auth": token});
        client.write_frame(&auth, deadline, started, timeout)?;
        let welcome = client.read_frame(deadline, started, timeout)?;
        match welcome.get("ok").and_then(Value::as_bool) {
            Some(true) => {}
            Some(false) => return Err(DoorClientError::AuthRefused),
            None => return Err(DoorClientError::OldProtocol { version: None }),
        }

        let ping = door::request_frame(1, cmd::PING, json!({}));
        client.next_id = 2;
        client.write_frame(&ping, deadline, started, timeout)?;
        loop {
            let frame = client.read_frame(deadline, started, timeout)?;
            if frame.get("id").and_then(Value::as_u64) != Some(1) {
                continue;
            }
            if frame.get("ok").and_then(Value::as_bool) != Some(true) {
                return Err(DoorClientError::OldProtocol { version: None });
            }
            let version = frame.get("version").and_then(Value::as_u64);
            let app = frame.get("app").and_then(Value::as_str);
            if version == Some(u64::from(PROTOCOL)) && app == Some(APP) {
                return Ok(client);
            }
            // A value wider than u32 (for example 4294967300) must never be
            // truncated into protocol 4; report it as unknown rather than 4.
            return Err(DoorClientError::OldProtocol {
                version: version.and_then(|value| u32::try_from(value).ok()),
            });
        }
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Send one request and return its answer payload, skipping pushes.
    pub fn request(
        &mut self,
        command: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, DoorClientError> {
        self.request_with_pushes(command, params, timeout)
            .map(|(answer, _)| answer)
    }

    /// Send one request and return `(answer, skipped_push_frames)`. Pushes
    /// never satisfy the answer; only a frame whose `id` matches the request is
    /// accepted. A server error (`ok:false`) becomes `Door(error)`.
    pub fn request_with_pushes(
        &mut self,
        command: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<(Value, Vec<Value>), DoorClientError> {
        let started = Instant::now();
        let deadline = started + timeout.max(Duration::from_millis(1));
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        let frame = door::request_frame(id, command, params);
        self.write_frame(&frame, deadline, started, timeout)?;
        let mut pushes = Vec::new();
        loop {
            let answer = self.read_frame(deadline, started, timeout)?;
            if answer.get("id").and_then(Value::as_u64) == Some(id) {
                match answer.get("ok").and_then(Value::as_bool) {
                    Some(true) => return Ok((answer, pushes)),
                    Some(false) => {
                        return Err(DoorClientError::Door(
                            answer
                                .get("error")
                                .and_then(Value::as_str)
                                .unwrap_or("request failed")
                                .to_string(),
                        ));
                    }
                    None => {
                        return Err(DoorClientError::Transport(
                            "answer frame has no boolean ok".into(),
                        ));
                    }
                }
            }
            if pushes.len() < MAX_SKIPPED_PUSHES {
                pushes.push(answer);
            }
        }
    }

    /// Ask the host to shut down gracefully.
    pub fn shutdown(&mut self, timeout: Duration) -> Result<Value, DoorClientError> {
        self.request("shutdown", json!({}), timeout)
    }

    fn write_frame(
        &mut self,
        value: &Value,
        deadline: Instant,
        started: Instant,
        timeout: Duration,
    ) -> Result<(), DoorClientError> {
        let remaining = remaining(deadline, started)?;
        let stream = self.reader.get_mut();
        stream
            .set_write_timeout(Some(remaining))
            .map_err(|error| DoorClientError::Transport(error.to_string()))?;
        let mut line = value.to_string();
        line.push('\n');
        // The host drops the connection over a longer line without a word.
        if line.len() > MAX_LINE {
            return Err(DoorClientError::Door(oversize_request(line.len())));
        }
        stream
            .write_all(line.as_bytes())
            .and_then(|()| stream.flush())
            .map_err(|error| io_error(error, started, deadline, timeout))
    }

    fn read_frame(
        &mut self,
        deadline: Instant,
        started: Instant,
        timeout: Duration,
    ) -> Result<Value, DoorClientError> {
        let remaining = remaining(deadline, started)?;
        self.reader
            .get_mut()
            .set_read_timeout(Some(remaining))
            .map_err(|error| DoorClientError::Transport(error.to_string()))?;
        let mut bytes = Vec::new();
        let read = self
            .reader
            .by_ref()
            .take(MAX_LINE as u64 + 1)
            .read_until(b'\n', &mut bytes)
            .map_err(|error| io_error(error, started, deadline, timeout))?;
        if read == 0 {
            return Err(DoorClientError::NotRunning);
        }
        if bytes.len() > MAX_LINE {
            return Err(DoorClientError::Transport(
                "door frame exceeds the protocol line limit".into(),
            ));
        }
        let text = String::from_utf8(bytes)
            .map_err(|_| DoorClientError::Transport("door frame is not UTF-8".into()))?;
        serde_json::from_str(text.trim()).map_err(|error| {
            DoorClientError::Transport(format!("door sent malformed JSON: {error}"))
        })
    }
}

/// The refusal both clients give a request the host would hang up on.
pub fn oversize_request(bytes: usize) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    format!(
        "invalid: the message is {:.1} MB with its attachments; the limit is {} MB",
        bytes as f64 / MB,
        MAX_LINE / (1024 * 1024)
    )
}

/// Passive probe: never starts a host or writes anything.
pub fn probe_in(dir: &Path, timeout: Duration) -> EndpointProbe {
    match DoorClient::connect_in(dir, timeout) {
        Ok(client) => EndpointProbe::Ready {
            port: client.port(),
        },
        Err(DoorClientError::NotRunning) => EndpointProbe::NotRunning,
        Err(DoorClientError::AuthRefused) => EndpointProbe::AuthRefused,
        Err(DoorClientError::OldProtocol { version }) => EndpointProbe::OldProtocol { version },
        Err(DoorClientError::Timeout { .. }) => EndpointProbe::Timeout,
        // A listener that answered our socket but not the protocol-4
        // handshake is an unknown live owner, not an absent host. Never let
        // admission overwrite its endpoint.
        Err(DoorClientError::Door(_) | DoorClientError::Transport(_)) => {
            EndpointProbe::OldProtocol { version: None }
        }
    }
}

fn remaining(deadline: Instant, started: Instant) -> Result<Duration, DoorClientError> {
    let now = Instant::now();
    if now >= deadline {
        return Err(DoorClientError::Timeout {
            waited: started.elapsed(),
        });
    }
    Ok(deadline
        .saturating_duration_since(now)
        .max(Duration::from_millis(1)))
}

fn connect_error(error: io::Error) -> DoorClientError {
    // A connect error means the TCP connection was never established. On
    // Windows, connecting to a closed loopback port does not fail promptly:
    // the kernel waits out its SYN retry budget (~2 s) before reporting
    // WSAETIMEDOUT. The probe's shorter bound therefore expires first, and
    // that connect-phase timeout names a dead endpoint (the force-killed host
    // whose stale ipc.port/ipc.token files were left behind) rather than a
    // live, unresponsive owner. A live loopback listener accepts at the
    // kernel before its application answers anything; an owner that accepts
    // the connection but stalls in auth/ping times out in the read/write
    // phase, which still surfaces as [`DoorClientError::Timeout`].
    match error.kind() {
        io::ErrorKind::TimedOut
        | io::ErrorKind::WouldBlock
        | io::ErrorKind::ConnectionRefused
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::ConnectionAborted
        | io::ErrorKind::NotFound
        | io::ErrorKind::AddrNotAvailable => DoorClientError::NotRunning,
        _ => DoorClientError::Transport(error.to_string()),
    }
}

fn io_error(
    error: io::Error,
    started: Instant,
    deadline: Instant,
    timeout: Duration,
) -> DoorClientError {
    match error.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => DoorClientError::Timeout {
            waited: started.elapsed().min(timeout),
        },
        io::ErrorKind::UnexpectedEof
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::BrokenPipe
        | io::ErrorKind::ConnectionAborted => DoorClientError::NotRunning,
        _ if Instant::now() >= deadline => DoorClientError::Timeout {
            waited: started.elapsed(),
        },
        _ => DoorClientError::Transport(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufReader;
    use std::net::TcpListener;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc;

    static SCRATCH_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn scratch(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "warp-agent-client-{tag}-{}-{}",
            std::process::id(),
            SCRATCH_COUNTER.fetch_add(1, Ordering::Relaxed)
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

    /// A live loopback owner that completes the TCP handshake (the kernel does
    /// that even before `accept`) but never finishes the protocol-4 handshake:
    /// either it stays silent before the welcome, or it welcomes and then
    /// never answers the ping.
    fn spawn_stalled_owner(welcome: bool) -> (u16, mpsc::Sender<()>, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("stalled listener");
        let port = listener.local_addr().expect("stalled addr").port();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept probe");
            let mut writer = stream.try_clone().expect("clone probe stream");
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            if welcome {
                writeln!(writer, "{}", json!({"ok": true})).expect("welcome");
                writer.flush().expect("flush welcome");
                line.clear();
                let _ = reader.read_line(&mut line);
            }
            // Hold the accepted connection open without answering until the
            // probing thread has observed its own bounded timeout.
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
        });
        (port, release_tx, server)
    }

    #[test]
    fn connect_phase_failures_never_name_a_live_owner() {
        // A closed loopback port is a stale endpoint on every platform. On
        // Windows the connect is not refused promptly, so the bounded connect
        // times out (TimedOut/WouldBlock) before the kernel gives up.
        for kind in [
            io::ErrorKind::TimedOut,
            io::ErrorKind::WouldBlock,
            io::ErrorKind::ConnectionRefused,
            io::ErrorKind::ConnectionReset,
            io::ErrorKind::ConnectionAborted,
            io::ErrorKind::NotFound,
            io::ErrorKind::AddrNotAvailable,
        ] {
            assert_eq!(
                connect_error(io::Error::from(kind)),
                DoorClientError::NotRunning,
                "connect-phase {kind:?} must be a dead endpoint, not an unresponsive owner"
            );
        }
        assert!(matches!(
            connect_error(io::Error::from(io::ErrorKind::PermissionDenied)),
            DoorClientError::Transport(_)
        ));
    }

    #[test]
    fn dead_loopback_endpoint_probes_not_running_within_bound() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("ephemeral listener");
        let stale_port = listener.local_addr().expect("ephemeral addr").port();
        drop(listener);
        let dir = scratch("dead-endpoint");
        write_endpoint(&dir, stale_port, "stale-token");
        let started = Instant::now();
        let probe = probe_in(&dir, Duration::from_millis(150));
        let elapsed = started.elapsed();
        assert_eq!(
            probe,
            EndpointProbe::NotRunning,
            "a dead loopback port (even one whose bounded connect times out) is a stale endpoint"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "probe stayed bounded: {elapsed:?}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("ipc.port")).expect("stale port remains"),
            format!("{stale_port}\n"),
            "a passive probe never edits endpoint files"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("ipc.token")).expect("stale token remains"),
            "stale-token\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_owner_stalling_before_the_welcome_is_still_timeout() {
        let (port, release, server) = spawn_stalled_owner(false);
        let dir = scratch("stalled-welcome");
        write_endpoint(&dir, port, "silent-token");
        let started = Instant::now();
        let probe = probe_in(&dir, Duration::from_millis(200));
        let elapsed = started.elapsed();
        assert_eq!(
            probe,
            EndpointProbe::Timeout,
            "an accepted connection that never finishes the handshake is a live unknown owner"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "probe stayed bounded: {elapsed:?}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("ipc.port")).expect("foreign port remains"),
            format!("{port}\n")
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("ipc.token")).expect("foreign token remains"),
            "silent-token\n"
        );
        let _ = release.send(());
        server.join().expect("stalled server");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_owner_stalling_after_the_welcome_is_still_timeout() {
        let (port, release, server) = spawn_stalled_owner(true);
        let dir = scratch("stalled-ping");
        write_endpoint(&dir, port, "ping-stalled-token");
        assert_eq!(
            probe_in(&dir, Duration::from_millis(200)),
            EndpointProbe::Timeout,
            "a peer that welcomes and then ignores the ping is a live unresponsive owner"
        );
        let _ = release.send(());
        server.join().expect("stalled server");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
