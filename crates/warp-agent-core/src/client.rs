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
    /// No endpoint files, no listener, or the connection ended before a reply.
    NotRunning,
    /// The door rejected the published token.
    AuthRefused,
    /// A live owner answered, but not as protocol 4 / the Warp Agent app.
    OldProtocol { version: Option<u32> },
    /// The connect/auth/request did not finish within the bound.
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
        let stream = TcpStream::connect_timeout(&address, remaining)
            .map_err(|error| connect_error(error, started, deadline))?;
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

fn connect_error(error: io::Error, started: Instant, deadline: Instant) -> DoorClientError {
    if matches!(
        error.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
    ) || Instant::now() >= deadline
    {
        DoorClientError::Timeout {
            waited: started.elapsed(),
        }
    } else if matches!(
        error.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::NotFound
            | io::ErrorKind::AddrNotAvailable
    ) {
        DoorClientError::NotRunning
    } else {
        DoorClientError::Transport(error.to_string())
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
