//! The flow-only opencode v2 profile: harness id `opencode-v2-flow`.
//!
//! `opencode-v2` attaches to the user's shared background service, which loads
//! the user's own `~/.config/opencode`. Flow sessions need their own
//! configuration (K03) without touching interactive sessions and without a
//! `.opencode/` directory in the repository. This profile therefore runs a
//! second, private `opencode serve` whose global config directory is
//! `~/.warp/agent/opencode-v2-flow/config` (`OPENCODE_CONFIG_DIR`) and whose
//! session database is `~/.warp/agent/opencode-v2-flow/opencode.db`
//! (`OPENCODE_DB`). Provider credentials stay in the shared data directory, so
//! the flow profile offers the same models.
//!
//! The profile defines the strict read-only reviewer agent `flow-review`
//! (K08): every tool is denied except `read`, `glob`, `grep` and `list`,
//! `edit` is allowed only under `.scratch/` (both the worktree copy and the
//! run's issue folder), and `shell` is limited to the read-only git commands
//! the review skill needs
//! (`rev-parse`, `branch --show-current`, `diff`, `status`, `log`, `show`).
//! `edit` is the permission action opencode 2.6.7 checks for the `edit`,
//! `write` and `patch` tools; every other shell command, the code-mode
//! `execute` tool, subagents, worktrees and automations fall under the
//! deny-all rule.
//!
//! Both agents may reach files outside the working directory: a per-task
//! session runs in its task worktree, while the issue folder, the repository
//! and any sibling project or kit it depends on live above it.
//! `external_directory` is therefore allowed without a resource restriction.
//! For `flow-review` the read-only shape still holds because its `read`,
//! `glob`, `grep` and `list` are read-only and its only `edit` target stays
//! `.scratch/`; for `flow`, `external_directory` opens the same `read`,
//! `edit` and `write` tools outside the worktree.
//!
//! The profile also isolates every flow session from the context the shared
//! service loads and flow never uses (K03): `mcp.servers` is empty and
//! `mcp.use` is denied, `skill.use` is denied so the native skill catalogue
//! stays out of the prompt, and `websearch.use` is denied. The default agent
//! `flow` allows only the base tools `shell`, `read`, `edit` and `write`;
//! everything else, the code-mode `execute` tool included, falls under its
//! deny-all rule. `tool_output` is capped so one large command output cannot
//! flood the session. The private server also ignores project configuration
//! (`OPENCODE_DISABLE_PROJECT_CONFIG`), so no repository can add MCP servers
//! or skills back, and no `.opencode/` directory is needed or written.
//!
//! The adapter itself is the ordinary v2 adapter, pointed at this profile's
//! registration file instead of the shared service's.

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::types::HarnessError;

/// The harness id the flow runner names for flow sessions.
pub const FLOW_HARNESS_ID: &str = "opencode-v2-flow";

/// The strict read-only reviewer agent defined by the flow profile.
#[cfg_attr(not(test), allow(dead_code))]
pub const FLOW_REVIEW_AGENT: &str = "flow-review";

/// The profile's opencode config, written on every start so an upgrade of
/// warp-agent upgrades the profile.
pub const FLOW_CONFIG: &str = r###"{
  "$schema": "https://opencode.ai/config.json",
  "mcp": { "servers": {} },
  "policies": [
    { "action": "mcp.use", "resource": "*", "effect": "deny" },
    { "action": "skill.use", "resource": "*", "effect": "deny" },
    { "action": "websearch.use", "resource": "*", "effect": "deny" }
  ],
  "default_agent": "flow",
  "tool_output": { "max_lines": 600, "max_bytes": 51200 },
  "agents": {
    "flow": {
      "mode": "primary",
      "description": "flow session: shell, read, edit and write only; no MCP, skills or code mode",
      "permissions": [
        { "action": "*", "resource": "*", "effect": "deny" },
        { "action": "shell", "resource": "*", "effect": "allow" },
        { "action": "read", "resource": "*", "effect": "allow" },
        { "action": "edit", "resource": "*", "effect": "allow" },
        { "action": "write", "resource": "*", "effect": "allow" },
        { "action": "external_directory", "resource": "*", "effect": "allow" }
      ]
    },
    "flow-review": {
      "mode": "primary",
      "description": "flow strict read-only reviewer: inspects the change, never modifies source, writes only its review artifact under .scratch/",
      "permissions": [
        { "action": "*", "resource": "*", "effect": "deny" },
        { "action": "read", "resource": "*", "effect": "allow" },
        { "action": "glob", "resource": "*", "effect": "allow" },
        { "action": "grep", "resource": "*", "effect": "allow" },
        { "action": "list", "resource": "*", "effect": "allow" },
        { "action": "edit", "resource": ".scratch/*", "effect": "allow" },
        { "action": "edit", "resource": "*/.scratch/*", "effect": "allow" },
        { "action": "external_directory", "resource": "*", "effect": "allow" },
        { "action": "shell", "resource": "git rev-parse *", "effect": "allow" },
        { "action": "shell", "resource": "git branch --show-current", "effect": "allow" },
        { "action": "shell", "resource": "git diff *", "effect": "allow" },
        { "action": "shell", "resource": "git status *", "effect": "allow" },
        { "action": "shell", "resource": "git log *", "effect": "allow" },
        { "action": "shell", "resource": "git show *", "effect": "allow" }
      ]
    }
  }
}
"###;

static START_LOCK: Mutex<()> = Mutex::new(());

/// `~/.warp/agent/opencode-v2-flow`: the profile's own folder.
pub fn profile_dir() -> PathBuf {
    crate::paths::AppPaths::config_dir().join(FLOW_HARNESS_ID)
}

/// The directory `OPENCODE_CONFIG_DIR` points at.
pub fn config_dir() -> PathBuf {
    profile_dir().join("config")
}

/// The profile's registration file: `{"url": ..., "password": ...}`, the
/// same shape as the shared service's `service.json`.
pub fn registration_path() -> PathBuf {
    profile_dir().join("service.json")
}

fn database_path() -> PathBuf {
    profile_dir().join("opencode.db")
}

fn unavailable(detail: impl Into<String>) -> HarnessError {
    HarnessError::Unavailable(detail.into())
}

/// Writes the profile config, reuses a live profile server or starts one, and
/// returns the profile's registration file.
pub fn ensure_started(executable: &str) -> Result<PathBuf, HarnessError> {
    let _guard = START_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let config = config_dir();
    std::fs::create_dir_all(&config)
        .map_err(|err| unavailable(format!("opencode-v2-flow profile directory: {err}")))?;
    let file = config.join("opencode.json");
    let current = std::fs::read_to_string(&file).unwrap_or_default();
    if current != FLOW_CONFIG {
        std::fs::write(&file, FLOW_CONFIG)
            .map_err(|err| unavailable(format!("opencode-v2-flow profile config: {err}")))?;
    }
    let registration = registration_path();
    if let Ok((url, password)) = super::opencode_v2::read_registration_file(&registration)
        && healthy(&url, &password)
    {
        return Ok(registration);
    }
    start_server(executable, &config, &registration)?;
    Ok(registration)
}

fn healthy(url: &str, password: &str) -> bool {
    use std::io::{Read, Write};
    use std::net::{TcpStream, ToSocketAddrs};
    let Some(authority) = url.trim_end_matches('/').strip_prefix("http://") else {
        return false;
    };
    let Ok(mut addrs) = authority.to_socket_addrs() else {
        return false;
    };
    let Some(addr) = addrs.next() else {
        return false;
    };
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_secs(3)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let auth = base64_encode(format!("opencode:{password}").as_bytes());
    let request = format!(
        "GET /api/info HTTP/1.1\r\nHost: {authority}\r\nAuthorization: Basic {auth}\r\nConnection: close\r\n\r\n"
    );
    if stream.write_all(request.as_bytes()).is_err() {
        return false;
    }
    let mut response = Vec::new();
    let _ = stream.read_to_end(&mut response);
    let head = String::from_utf8_lossy(&response);
    head.starts_with("HTTP/1.1 200") || head.starts_with("HTTP/1.0 200")
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

fn free_port() -> Result<u16, HarnessError> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|err| unavailable(format!("opencode-v2-flow port: {err}")))?;
    listener
        .local_addr()
        .map(|addr| addr.port())
        .map_err(|err| unavailable(format!("opencode-v2-flow port: {err}")))
}

fn start_server(executable: &str, config: &Path, registration: &Path) -> Result<(), HarnessError> {
    let port = free_port()?;
    // Chosen here rather than read back from the server: `opencode serve`
    // prints its password only when none is set in the environment.
    let password = new_password()?;
    let log_path = profile_dir().join("serve.log");
    // Truncated per start, so the log holds this server's own output.
    let log = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&log_path)
        .map_err(|err| unavailable(format!("opencode-v2-flow log: {err}")))?;
    let log_err = log
        .try_clone()
        .map_err(|err| unavailable(format!("opencode-v2-flow log: {err}")))?;
    let mut command = Command::new(executable);
    command
        .args([
            "serve",
            "--hostname",
            "127.0.0.1",
            "--port",
            &port.to_string(),
        ])
        .env("OPENCODE_CONFIG_DIR", config)
        // Project configuration is scanned upwards from the session's
        // directory; a repository's own config could bring MCP servers or
        // skills back into a flow session (K03).
        .env("OPENCODE_DISABLE_PROJECT_CONFIG", "1")
        .env("OPENCODE_DB", database_path())
        .env("OPENCODE_PASSWORD", &password)
        .env_remove("OPENCODE_SERVER_PASSWORD")
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err));
    // The server outlives the adapter instance that started it: it is found
    // again through the registration file, like the shared service.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000 | 0x0000_0200); // CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP
    }
    let mut child = command.spawn().map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            unavailable("opencode CLI not found")
        } else {
            unavailable(format!("opencode-v2-flow server failed to start: {err}"))
        }
    })?;
    let deadline = Instant::now() + Duration::from_secs(30);
    let url = format!("http://127.0.0.1:{port}");
    loop {
        if healthy(&url, &password) {
            break;
        }
        if let Ok(Some(status)) = child.try_wait() {
            return Err(unavailable(format!(
                "opencode-v2-flow server exited during start: {status}"
            )));
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            return Err(unavailable(
                "opencode-v2-flow server did not become ready within 30 s",
            ));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    // Reap the child when it eventually exits so it does not linger as a zombie.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    let document = serde_json::json!({ "url": url, "password": password });
    write_private(registration, &document.to_string())
        .map_err(|err| unavailable(format!("opencode-v2-flow registration: {err}")))?;
    Ok(())
}

/// A random URL-safe password for the private profile server.
fn new_password() -> Result<String, HarnessError> {
    let mut bytes = [0u8; 24];
    getrandom(&mut bytes)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

#[cfg(unix)]
fn getrandom(bytes: &mut [u8]) -> Result<(), HarnessError> {
    use std::io::Read;
    std::fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(bytes))
        .map_err(|err| unavailable(format!("opencode-v2-flow password: {err}")))
}

#[cfg(not(unix))]
fn getrandom(bytes: &mut [u8]) -> Result<(), HarnessError> {
    // No /dev/urandom: mix OS-seeded hasher keys with time and process id.
    use std::hash::{BuildHasher, Hasher};
    let mut filled = 0;
    while filled < bytes.len() {
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        hasher.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default(),
        );
        hasher.write_u32(std::process::id());
        hasher.write_usize(filled);
        let value = hasher.finish().to_le_bytes();
        let take = value.len().min(bytes.len() - filled);
        bytes[filled..filled + take].copy_from_slice(&value[..take]);
        filled += take;
    }
    Ok(())
}

fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    std::fs::write(path, text)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_flow_review_agent_is_strict_read_only_except_the_scratch_artifact() {
        let config: serde_json::Value = serde_json::from_str(FLOW_CONFIG).expect("profile JSON");
        let rules = config["agents"][FLOW_REVIEW_AGENT]["permissions"]
            .as_array()
            .expect("permissions")
            .clone();
        assert_eq!(rules[0]["action"], "*");
        assert_eq!(rules[0]["effect"], "deny");
        for rule in &rules[1..] {
            let action = rule["action"].as_str().unwrap_or_default();
            if rule["effect"] == "allow" {
                assert!(
                    [
                        "read",
                        "glob",
                        "grep",
                        "list",
                        "edit",
                        "external_directory",
                        "shell"
                    ]
                    .contains(&action),
                    "unexpected allow for {action}"
                );
                if action == "edit" {
                    assert!(
                        rule["resource"] == ".scratch/*" || rule["resource"] == "*/.scratch/*",
                        "an edit allow only writes the scratch artifact: {rule}"
                    );
                }
                if action == "external_directory" {
                    assert_eq!(rule["resource"], "*");
                }
                if action == "shell" {
                    let resource = rule["resource"].as_str().unwrap_or_default();
                    assert!(
                        resource.starts_with("git "),
                        "only read-only git commands may use shell: {resource}"
                    );
                }
            }
        }
        assert!(!FLOW_CONFIG.contains(".opencode"));
    }

    fn profile() -> serde_json::Value {
        serde_json::from_str(FLOW_CONFIG).expect("profile JSON")
    }

    fn allows(rules: &[serde_json::Value]) -> Vec<String> {
        rules
            .iter()
            .filter(|rule| rule["effect"] == "allow")
            .map(|rule| rule["action"].as_str().unwrap_or_default().to_owned())
            .collect()
    }

    #[test]
    fn the_flow_profile_configures_no_mcp_server_and_denies_mcp_skills_and_websearch() {
        let config = profile();
        assert_eq!(
            config["mcp"]["servers"]
                .as_object()
                .map(serde_json::Map::len),
            Some(0),
            "mcp.servers is present and empty"
        );
        let policies = config["policies"].as_array().expect("policies");
        for action in ["mcp.use", "skill.use", "websearch.use"] {
            assert!(
                policies.iter().any(|policy| policy["action"] == action
                    && policy["resource"] == "*"
                    && policy["effect"] == "deny"),
                "{action} is denied for every resource"
            );
        }
        assert!(
            policies.iter().all(|policy| policy["effect"] != "allow"),
            "no policy re-allows anything"
        );
    }

    #[test]
    fn the_default_flow_agent_allows_only_the_base_tools_so_code_mode_is_denied() {
        let config = profile();
        assert_eq!(config["default_agent"], "flow");
        let rules = config["agents"]["flow"]["permissions"]
            .as_array()
            .expect("flow permissions");
        assert_eq!(rules[0]["action"], "*");
        assert_eq!(rules[0]["resource"], "*");
        assert_eq!(rules[0]["effect"], "deny");
        let mut allowed = allows(&rules[1..]);
        allowed.sort();
        assert_eq!(
            allowed,
            ["edit", "external_directory", "read", "shell", "write"]
        );
        assert!(
            !allowed
                .iter()
                .any(|action| action == "execute" || action == "skill")
        );
    }

    #[test]
    fn the_flow_profile_caps_tool_output_and_never_names_a_project_config_directory() {
        let config = profile();
        assert_eq!(config["tool_output"]["max_lines"], 600);
        assert_eq!(config["tool_output"]["max_bytes"], 51200);
        assert!(!FLOW_CONFIG.contains(".opencode"));
        assert!(
            !FLOW_CONFIG.contains("warp-"),
            "no product name in the profile"
        );
    }

    #[test]
    fn the_read_only_reviewer_keeps_its_rules_under_the_isolated_profile() {
        let config = profile();
        let rules = config["agents"][FLOW_REVIEW_AGENT]["permissions"]
            .as_array()
            .expect("review permissions");
        assert_eq!(rules[0]["effect"], "deny");
        let allowed: std::collections::BTreeSet<String> = allows(&rules[1..]).into_iter().collect();
        assert_eq!(
            allowed.into_iter().collect::<Vec<_>>(),
            [
                "edit",
                "external_directory",
                "glob",
                "grep",
                "list",
                "read",
                "shell"
            ]
        );
    }
}
