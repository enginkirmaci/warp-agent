//! Read-only diagnostics for `warp-agent-cli doctor`.
//!
//! Every check has a stable id, `level`/`status` (`ok`/`warn`/`fail`), a
//! one-line message and a non-empty hint. The doctor never starts the host or a
//! GUI, never starts/kills a harness process and never creates/modifies a data
//! or log file. Any `fail` makes the command exit 1; warnings alone exit 0.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;
use warpui_kit_platform::config::{CURRENT_VERSION, VERSION_KEY};
use warpui_kit_platform::door;

use crate::client::{self, EndpointProbe};
use crate::paths::AppPaths;
use crate::runtime::{RuntimePaths, inspect_runtime_state, validate_settings_value};
use crate::settings::AppSettings;

const PROBE_TIMEOUT: Duration = Duration::from_millis(800);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DoctorLevel {
    Ok,
    Warn,
    Fail,
}

impl DoctorLevel {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Fail => "fail",
        }
    }
}

/// One diagnosis row. `level` and `status` carry the same stable value so
/// sibling-style (`level`) and status-oriented consumers both work.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DoctorCheck {
    pub id: &'static str,
    pub level: DoctorLevel,
    pub status: DoctorLevel,
    pub message: String,
    pub hint: String,
}

impl DoctorCheck {
    fn new(
        id: &'static str,
        level: DoctorLevel,
        message: impl Into<String>,
        hint: impl Into<String>,
    ) -> Self {
        Self {
            id,
            level,
            status: level,
            message: message.into(),
            hint: hint.into(),
        }
    }

    fn ok(id: &'static str, message: impl Into<String>, hint: impl Into<String>) -> Self {
        Self::new(id, DoctorLevel::Ok, message, hint)
    }

    fn warn(id: &'static str, message: impl Into<String>, hint: impl Into<String>) -> Self {
        Self::new(id, DoctorLevel::Warn, message, hint)
    }

    fn fail(id: &'static str, message: impl Into<String>, hint: impl Into<String>) -> Self {
        Self::new(id, DoctorLevel::Fail, message, hint)
    }

    pub fn is_fail(&self) -> bool {
        self.level == DoctorLevel::Fail
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct DoctorReport {
    pub checks: Vec<DoctorCheck>,
}

impl DoctorReport {
    pub fn get(&self, id: &str) -> Option<&DoctorCheck> {
        self.checks.iter().find(|check| check.id == id)
    }

    pub fn failed(&self) -> bool {
        self.checks.iter().any(DoctorCheck::is_fail)
    }

    pub fn exit_code(&self) -> u8 {
        u8::from(self.failed())
    }

    pub fn counts(&self) -> (usize, usize, usize) {
        let mut ok = 0;
        let mut warn = 0;
        let mut fail = 0;
        for check in &self.checks {
            match check.level {
                DoctorLevel::Ok => ok += 1,
                DoctorLevel::Warn => warn += 1,
                DoctorLevel::Fail => fail += 1,
            }
        }
        (ok, warn, fail)
    }

    /// Pretty JSON array of checks (one document, trailing newline).
    pub fn to_json(&self) -> String {
        let mut output =
            serde_json::to_string_pretty(&self.checks).unwrap_or_else(|_| "[]".to_string());
        output.push('\n');
        output
    }

    pub fn render(&self, json: bool) -> String {
        if json {
            return self.to_json();
        }
        let (ok, warn, fail) = self.counts();
        let mut lines = vec![format!(
            "warp-agent doctor: {fail} failure(s), {warn} warning(s), {ok} ok"
        )];
        for check in &self.checks {
            lines.push(format!(
                "{:<4}  {}: {}",
                check.level.as_str(),
                check.id,
                check.message
            ));
            if check.level != DoctorLevel::Ok {
                lines.push(format!("      hint: {}", check.hint));
            }
        }
        let mut output = lines.join("\n");
        output.push('\n');
        output
    }
}

/// Run the read-only doctor against the process's app paths.
pub fn run() -> DoctorReport {
    let agent_dir = AppPaths::config_dir();
    run_at(
        &agent_dir,
        &RuntimePaths::app_defaults(),
        &AppPaths::logs_dir(),
    )
}

/// Run against explicit paths (core tests and injected environments).
pub fn run_at(agent_dir: &Path, paths: &RuntimePaths, logs_dir: &Path) -> DoctorReport {
    let (settings_check, effective) = check_settings(paths);
    let mut checks = vec![settings_check];
    checks.extend(check_runtime(paths));
    checks.push(check_permissions(agent_dir, paths));
    checks.push(check_endpoint(agent_dir));
    checks.push(check_harness_executables(&effective));
    checks.push(check_harness_auth(agent_dir));
    checks.push(check_orphans(agent_dir, paths));
    checks.push(check_dir("data_dir", agent_dir, "agent data"));
    checks.push(check_dir("log_dir", logs_dir, "logs"));
    DoctorReport { checks }
}

fn check_settings(paths: &RuntimePaths) -> (DoctorCheck, AppSettings) {
    let path = &paths.settings_file;
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return (
                DoctorCheck::ok(
                    "settings",
                    "settings.json is not created yet; defaults apply",
                    "the host/UI writes settings.json on the first settings save",
                ),
                AppSettings::default(),
            );
        }
        Err(error) => {
            return (
                DoctorCheck::fail(
                    "settings",
                    format!("settings.json cannot be read: {error}"),
                    "fix the file permissions or remove the unreadable file",
                ),
                AppSettings::default(),
            );
        }
    };
    let value: Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(error) => {
            return (
                DoctorCheck::fail(
                    "settings",
                    format!("settings.json is not valid JSON: {error}"),
                    "fix or remove settings.json; the host will use defaults until then",
                ),
                AppSettings::default(),
            );
        }
    };
    let object = match value.as_object() {
        Some(object) => object,
        None => {
            return (
                DoctorCheck::fail(
                    "settings",
                    "settings.json is not a JSON object",
                    "restore a current-schema settings.json or remove it to use defaults",
                ),
                AppSettings::default(),
            );
        }
    };
    if object.get(VERSION_KEY).and_then(Value::as_u64) != Some(u64::from(CURRENT_VERSION)) {
        return (
            DoctorCheck::fail(
                "settings",
                format!("settings.json schema is missing or not current schema {CURRENT_VERSION}"),
                "restore a current-schema settings.json or remove it to use defaults",
            ),
            AppSettings::default(),
        );
    }
    match validate_settings_value(&value) {
        Ok(settings) => (
            DoctorCheck::ok(
                "settings",
                format!("settings.json parses and validates (schema {CURRENT_VERSION})"),
                "settings are owned by the runtime; edit them through the host/UI",
            ),
            settings,
        ),
        Err(error) => (
            DoctorCheck::fail(
                "settings",
                format!("settings.json is invalid: {error}"),
                "fix the reported setting value or remove settings.json to use defaults",
            ),
            AppSettings::default(),
        ),
    }
}

fn check_runtime(paths: &RuntimePaths) -> Vec<DoctorCheck> {
    let inspection = inspect_runtime_state(paths);
    let mut state_messages = Vec::new();
    let mut run_messages = Vec::new();
    for diagnostic in &inspection.diagnostics {
        if diagnostic.path == paths.runtime_state_file {
            state_messages.push(diagnostic.message.clone());
        } else {
            run_messages.push(format!(
                "{}: {}",
                diagnostic.path.display(),
                diagnostic.message
            ));
        }
    }
    let state = if state_messages.is_empty() {
        if paths.runtime_state_file.exists() {
            DoctorCheck::ok(
                "runtime_state",
                "runtime.json parses and is current schema",
                "runtime.json is rewritten by the host journal",
            )
        } else {
            DoctorCheck::ok(
                "runtime_state",
                "runtime.json is not created yet",
                "the host creates it after the first durable change",
            )
        }
    } else {
        DoctorCheck::fail(
            "runtime_state",
            format!("runtime.json is invalid: {}", state_messages.join("; ")),
            "restore/remove the invalid runtime.json; the host leaves it untouched and starts empty",
        )
    };
    let runs = if run_messages.is_empty() {
        if paths.runs_dir.exists() {
            DoctorCheck::ok(
                "run_files",
                "run files parse and are current schema",
                "run files are owned by the runtime journal",
            )
        } else {
            DoctorCheck::ok(
                "run_files",
                "no run files yet",
                "the host creates run files when a prompt is submitted",
            )
        }
    } else {
        DoctorCheck::fail(
            "run_files",
            format!("run file problem(s): {}", run_messages.join("; ")),
            "fix/remove the invalid run files; the host leaves them untouched",
        )
    };
    vec![state, runs]
}

#[cfg(unix)]
fn check_permissions(agent_dir: &Path, paths: &RuntimePaths) -> DoctorCheck {
    use std::os::unix::fs::PermissionsExt as _;
    let mut files: Vec<PathBuf> = vec![
        agent_dir.join("ipc.token"),
        paths.runtime_state_file.clone(),
    ];
    if let Ok(entries) = std::fs::read_dir(&paths.runs_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path
                .extension()
                .is_some_and(|extension| extension == "json")
            {
                files.push(path);
            }
        }
    }
    let mut loose = Vec::new();
    for path in files {
        let Ok(metadata) = std::fs::metadata(&path) else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let mode = metadata.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            loose.push(format!("{} ({:o})", path.display(), mode));
        }
    }
    if loose.is_empty() {
        DoctorCheck::ok(
            "permissions",
            "endpoint token, runtime state and run files are private",
            "the host writes these files owner-only (0600)",
        )
    } else {
        DoctorCheck::fail(
            "permissions",
            format!(
                "private file(s) are accessible to group/other: {}",
                loose.join(", ")
            ),
            "chmod 600 the listed files; the host will create new private files with 0600",
        )
    }
}

#[cfg(not(unix))]
fn check_permissions(_agent_dir: &Path, _paths: &RuntimePaths) -> DoctorCheck {
    DoctorCheck::ok(
        "permissions",
        "private file permissions are owner-only on this platform",
        "Windows owner-only ACLs are applied by the suite store",
    )
}

fn check_endpoint(agent_dir: &Path) -> DoctorCheck {
    let port_path = door::port_file_in(agent_dir);
    let token_path = door::token_file_in(agent_dir);
    let port_exists = port_path.exists();
    let token_exists = token_path.exists();
    if !port_exists && !token_exists {
        return DoctorCheck::ok(
            "endpoint",
            "no door endpoint is published (host not running)",
            "run `warp-agent-cli start` or `warp-agent-cli serve` when a host is needed",
        );
    }
    if !port_exists || !token_exists {
        return DoctorCheck::fail(
            "endpoint",
            "door endpoint files are incomplete (need both ipc.port and ipc.token)",
            "remove the stale endpoint files and start the host again",
        );
    }
    if door::read_endpoint_in(agent_dir).is_none() {
        return DoctorCheck::fail(
            "endpoint",
            "door endpoint files do not contain a valid port and non-empty token",
            "remove the invalid endpoint files and start the host again",
        );
    }
    match client::probe_in(agent_dir, PROBE_TIMEOUT) {
        EndpointProbe::Ready { port } => DoctorCheck::ok(
            "endpoint",
            format!("live protocol-4 Warp Agent host on 127.0.0.1:{port}"),
            "the endpoint matches the running host",
        ),
        EndpointProbe::NotRunning => DoctorCheck::warn(
            "endpoint",
            "stale door endpoint files; no live listener answers",
            "the next host start replaces the stale files safely",
        ),
        EndpointProbe::OldProtocol { version } => DoctorCheck::fail(
            "endpoint",
            match version {
                Some(version) => format!(
                    "an old Warp Agent window owns the door (protocol {version}); close/update it"
                ),
                None => {
                    "an old or unknown process owns the Warp Agent door; close/update it".into()
                }
            },
            "old Warp Agent windows are not replaced or killed; close them and retry",
        ),
        EndpointProbe::AuthRefused => DoctorCheck::fail(
            "endpoint",
            "old Warp Agent window owns the door; close/update it (endpoint token refused)",
            "close/update the old owner or restart the current host; the doctor never steals it",
        ),
        EndpointProbe::Timeout => DoctorCheck::fail(
            "endpoint",
            "old Warp Agent window owns the door; close/update it (no protocol-4 ping answer in time)",
            "close/update the unresponsive owner; the doctor never steals it",
        ),
    }
}

fn check_harness_executables(settings: &AppSettings) -> DoctorCheck {
    let enabled = settings.enabled_harness_ids();
    if enabled.is_empty() {
        return DoctorCheck::ok(
            "harness_executables",
            "no harnesses are enabled",
            "enable a harness in settings when the host should run one",
        );
    }
    let mut missing = Vec::new();
    let mut found = Vec::new();
    for id in &enabled {
        let executable = settings.harness_executable(id);
        if resolve_executable(&executable).is_some() {
            found.push(format!("{id}={executable}"));
        } else {
            missing.push(format!("{id}={executable}"));
        }
    }
    if missing.is_empty() {
        DoctorCheck::ok(
            "harness_executables",
            format!("enabled harness executable(s) found: {}", found.join(", ")),
            "the host starts these on demand",
        )
    } else {
        DoctorCheck::fail(
            "harness_executables",
            format!(
                "missing or non-executable harness path(s): {}",
                missing.join(", ")
            ),
            "install the harness or set its executable in settings; the doctor never starts one",
        )
    }
}

/// The login record a harness start writes when it ended at an interactive
/// authentication page: `<agent_dir>/auth-required-<harness>.json`.
///
/// The doctor stays read-only: it reports records the host wrote, never
/// probes a harness process or opens a browser. No record means "no harness is
/// waiting for a login", which is the normal case.
fn check_harness_auth(agent_dir: &Path) -> DoctorCheck {
    let mut waiting: Vec<String> = Vec::new();
    let mut broken: Vec<String> = Vec::new();
    let entries = match std::fs::read_dir(agent_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return DoctorCheck::ok(
                "harness_auth",
                "no harness is waiting for an interactive login",
                "a managed harness records this only after it stops at a login page",
            );
        }
        Err(error) => {
            return DoctorCheck::warn(
                "harness_auth",
                format!("cannot read {}: {error}", agent_dir.display()),
                "check the Warp data folder permissions",
            );
        }
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !(name.starts_with("auth-required-") && name.ends_with(".json")) {
            continue;
        }
        match std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        {
            Some(value) => {
                let harness = value.get("harness").and_then(Value::as_str).unwrap_or(
                    name.trim_start_matches("auth-required-")
                        .trim_end_matches(".json"),
                );
                let detail = value
                    .get("detail")
                    .and_then(Value::as_str)
                    .unwrap_or("it requires an interactive login");
                waiting.push(format!("{harness}: {detail}"));
            }
            None => broken.push(name.to_string()),
        }
    }
    if !waiting.is_empty() {
        return DoctorCheck::warn(
            "harness_auth",
            format!(
                "harness waiting for an interactive login: {}",
                waiting.join("; ")
            ),
            "finish the harness login page in a browser, then start that harness again",
        );
    }
    if !broken.is_empty() {
        return DoctorCheck::warn(
            "harness_auth",
            format!(
                "unreadable login record(s) under {}: {}",
                agent_dir.display(),
                broken.join(", ")
            ),
            "delete the unreadable auth-required record and start the harness again",
        );
    }
    DoctorCheck::ok(
        "harness_auth",
        "no harness is waiting for an interactive login",
        "a managed harness records this only after it stops at a login page",
    )
}

/// The runtime-owned login record path for one harness.
pub fn auth_required_file(agent_dir: &Path, harness: &str) -> PathBuf {
    agent_dir.join(format!("auth-required-{harness}.json"))
}

fn resolve_executable(executable: &str) -> Option<PathBuf> {
    let executable = executable.trim();
    if executable.is_empty() {
        return None;
    }
    let direct = Path::new(executable);
    let has_separator = executable.contains('/') || executable.contains('\\');
    if direct.is_absolute() || has_separator {
        return is_executable_file(direct).then(|| direct.to_path_buf());
    }
    let paths = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&paths) {
        let candidate = dir.join(executable);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            let with_exe = dir.join(format!("{executable}.exe"));
            if is_executable_file(&with_exe) {
                return Some(with_exe);
            }
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn check_orphans(agent_dir: &Path, paths: &RuntimePaths) -> DoctorCheck {
    let stale = crate::oc::report_stale_children();
    let recorded = inspect_runtime_state(paths).managed_children;
    let live_host = matches!(
        client::probe_in(agent_dir, PROBE_TIMEOUT),
        EndpointProbe::Ready { .. }
    );
    if stale.is_empty() {
        if recorded == 0 {
            return DoctorCheck::ok(
                "orphaned_children",
                "no orphaned managed harness children reported",
                "the host adopts verified children and reaps exact-shape orphans on start",
            );
        }
        if live_host {
            return DoctorCheck::ok(
                "orphaned_children",
                format!("live host owns {recorded} recorded managed child(ren)"),
                "the running host owns these children; doctor signals nothing",
            );
        }
    }
    let mut parts = Vec::new();
    if !stale.is_empty() {
        parts.push(format!(
            "orphan process(es): {}",
            stale
                .iter()
                .map(|(pid, harness)| format!("{harness}={pid}"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if recorded > 0 && !live_host {
        parts.push(format!(
            "runtime.json records {recorded} managed child(ren)"
        ));
    }
    DoctorCheck::warn(
        "orphaned_children",
        format!("managed child report: {}", parts.join("; ")),
        "start the host to adopt verified children and reap exact-shape orphans; doctor signals nothing",
    )
}

fn check_dir(id: &'static str, path: &Path, label: &str) -> DoctorCheck {
    match std::fs::metadata(path) {
        Ok(metadata) => {
            if !metadata.is_dir() {
                return DoctorCheck::fail(
                    id,
                    format!("{label} path is not a directory: {}", path.display()),
                    "move the file away and let the host create the directory",
                );
            }
            if directory_usable(&metadata) {
                DoctorCheck::ok(
                    id,
                    format!("{label} directory is usable: {}", path.display()),
                    "the host may write its own files here",
                )
            } else {
                DoctorCheck::fail(
                    id,
                    format!("{label} directory is not writable: {}", path.display()),
                    "fix directory permissions or point the app at a writable home",
                )
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut ancestor = path.parent();
            while let Some(parent) = ancestor {
                match std::fs::metadata(parent) {
                    Ok(metadata) if metadata.is_dir() => {
                        if directory_usable(&metadata) {
                            return DoctorCheck::ok(
                                id,
                                format!(
                                    "{label} directory is not created yet; {} is usable",
                                    parent.display()
                                ),
                                "the host creates it on first use; doctor creates nothing",
                            );
                        }
                        return DoctorCheck::fail(
                            id,
                            format!(
                                "{label} parent directory is not writable: {}",
                                parent.display()
                            ),
                            "fix directory permissions or point the app at a writable home",
                        );
                    }
                    Ok(_) => {
                        return DoctorCheck::fail(
                            id,
                            format!("{label} parent is not a directory: {}", parent.display()),
                            "move the conflicting file away",
                        );
                    }
                    Err(_) => ancestor = parent.parent(),
                }
            }
            DoctorCheck::fail(
                id,
                format!(
                    "{label} directory path has no existing usable parent: {}",
                    path.display()
                ),
                "choose a home whose parent directory exists and is writable",
            )
        }
        Err(error) => DoctorCheck::fail(
            id,
            format!(
                "{label} directory cannot be inspected: {} ({error})",
                path.display()
            ),
            "fix directory permissions",
        ),
    }
}

fn directory_usable(metadata: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = metadata.permissions().mode();
        mode & 0o200 != 0 || mode & 0o020 != 0 || mode & 0o002 != 0
    }
    #[cfg(not(unix))]
    {
        !metadata.permissions().readonly()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_json_is_a_check_array_with_ids_statuses_hints() {
        let report = DoctorReport {
            checks: vec![DoctorCheck::warn(
                "endpoint",
                "stale endpoint",
                "start the host",
            )],
        };
        let value: Value = serde_json::from_str(&report.to_json()).expect("json");
        let array = value.as_array().expect("array");
        assert_eq!(array[0]["id"], "endpoint");
        assert_eq!(array[0]["level"], "warn");
        assert_eq!(array[0]["status"], "warn");
        assert!(!array[0]["hint"].as_str().unwrap().is_empty());
        assert_eq!(report.exit_code(), 0);
        let failing = DoctorReport {
            checks: vec![DoctorCheck::fail("settings", "bad", "fix")],
        };
        assert_eq!(failing.exit_code(), 1);
    }
}
