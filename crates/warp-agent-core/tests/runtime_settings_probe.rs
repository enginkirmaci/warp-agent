//! T08 probe: runtime-owned settings and model cache, headless and without
//! touching the real `~/.warp`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use async_channel::Sender;
use serde_json::Value;

use warp_agent_core::harness::test_support::FakeHarness;
use warp_agent_core::harness::{
    ConnectionKind, Harness, HarnessCapabilities, HarnessConfig, HarnessDescriptor, HarnessError,
    HarnessEvent, HarnessId, HarnessRegistry, InstanceScope, Model, PermissionRequest, SessionId,
    SessionSummary,
};
use warp_agent_core::runtime::{
    AskRecord, AutoAllowClock, AutoAllowPolicy, HarnessAvailability, RuntimePaths, RuntimeService,
    RuntimeServiceConfig, ServiceError,
};
use warp_agent_core::settings::{AppSettings, HarnessEntry, ModelInfo, PromptOptimizerSettings};

const WORKSPACE: &str = "fake-settings";
const CUSTOM: &str = "settings-harness";

fn captured_executables() -> &'static Mutex<BTreeMap<PathBuf, Vec<String>>> {
    static CAPTURE: OnceLock<Mutex<BTreeMap<PathBuf, Vec<String>>>> = OnceLock::new();
    CAPTURE.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn clear_captured_executables(directory: &Path) {
    captured_executables()
        .lock()
        .expect("executable log")
        .remove(directory);
}

fn captured_executable_list(directory: &Path) -> Vec<String> {
    captured_executables()
        .lock()
        .expect("executable log")
        .get(directory)
        .cloned()
        .unwrap_or_default()
}

fn settings_factory(config: HarnessConfig) -> Box<dyn Harness> {
    captured_executables()
        .lock()
        .expect("executable log")
        .entry(config.directory.clone().unwrap_or_default())
        .or_default()
        .push(config.executable);
    let mut fake = FakeHarness::new(CUSTOM);
    if let Some(directory) = config.directory {
        fake = fake.scoped(directory);
    }
    Box::new(fake)
}

fn custom_registry() -> (HarnessRegistry, HarnessId) {
    let mut registry = HarnessRegistry::new();
    registry
        .register(HarnessDescriptor {
            id: HarnessId::new(CUSTOM),
            label: "Custom settings harness",
            default_executable: "fallback-bin",
            connection: ConnectionKind::Managed,
            scope: InstanceScope::Workspace,
            capabilities: HarnessCapabilities::OPENCODE_V1,
            launch: None,
            factory: Some(settings_factory),
        })
        .expect("custom descriptor registers");
    (registry, HarnessId::new(CUSTOM))
}

fn custom_default_executable() -> String {
    AppSettings::default().harness_executable(CUSTOM)
}

fn workspace_registry() -> (HarnessRegistry, HarnessId) {
    let mut registry = HarnessRegistry::new();
    registry
        .register(HarnessDescriptor {
            id: HarnessId::new(WORKSPACE),
            label: "Fake settings workspace",
            default_executable: "fake",
            connection: ConnectionKind::Managed,
            scope: InstanceScope::Workspace,
            capabilities: HarnessCapabilities::OPENCODE_V1,
            launch: None,
            factory: Some(|config: HarnessConfig| -> Box<dyn Harness> {
                let mut fake = FakeHarness::new(WORKSPACE);
                if let Some(directory) = config.directory {
                    fake = fake.scoped(directory);
                }
                Box::new(fake)
            }),
        })
        .expect("workspace descriptor registers");
    (registry, HarnessId::new(WORKSPACE))
}

fn scratch(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "warp-agent-runtime-settings-{}-{tag}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    root
}

fn summary(id: &str, directory: &Path) -> SessionSummary {
    SessionSummary {
        id: SessionId::new(id),
        title: "Settings chat".into(),
        parent: None,
        directory: Some(directory.to_path_buf()),
        updated_ms: 10,
        created_ms: 5,
        running: false,
        origin: None,
    }
}

fn permission_ask(session: &str, id: &str) -> HarnessEvent {
    HarnessEvent::PermissionAsked {
        request: PermissionRequest {
            id: id.into(),
            session: SessionId::new(session),
            action: "bash".into(),
            resources: vec!["ls".into()],
            message: Some("run ls".into()),
            diff: None,
        },
    }
}

fn send(sender: &Sender<HarnessEvent>, event: HarnessEvent) {
    sender.try_send(event).expect("fake event sends");
}

async fn wait_pending_len(service: &RuntimeService, len: usize) {
    for _ in 0..300 {
        if service.pending_asks().await.expect("pending asks").len() == len {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("pending asks did not reach {len}");
}

async fn wait_ask(service: &RuntimeService, id: &str, countdown: Option<i64>) -> AskRecord {
    for _ in 0..300 {
        if let Some(ask) = service
            .pending_asks()
            .await
            .expect("pending asks")
            .into_iter()
            .find(|ask| ask.id == id)
            && ask.auto_countdown == countdown
        {
            return ask;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("ask {id} did not reach countdown {countdown:?}");
}

struct TestClock {
    hour: AtomicI64,
    roll: AtomicI64,
}

impl TestClock {
    fn new(hour: i64, roll: i64) -> Self {
        Self {
            hour: AtomicI64::new(hour),
            roll: AtomicI64::new(roll),
        }
    }

    fn set_hour(&self, hour: i64) {
        self.hour.store(hour, Ordering::SeqCst);
    }
}

impl AutoAllowClock for TestClock {
    fn hour(&self) -> i64 {
        self.hour.load(Ordering::SeqCst)
    }

    fn roll(&self, max_inclusive: i64) -> i64 {
        self.roll
            .load(Ordering::SeqCst)
            .clamp(0, max_inclusive.max(0))
    }
}

fn model(key: &str, harness: &str, variants: &[&str], context_limit: i64) -> ModelInfo {
    ModelInfo {
        key: key.into(),
        harness: HarnessId::new(harness),
        variants: variants.iter().map(|value| (*value).to_string()).collect(),
        context_limit,
    }
}

fn harness_model(key: &str, variants: &[&str], context_limit: i64) -> Model {
    Model {
        key: key.into(),
        provider: "fake".into(),
        variants: variants.iter().map(|value| (*value).to_string()).collect(),
        context_limit,
    }
}

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).expect("document reads"))
        .expect("valid JSON")
}

#[tokio::test]
async fn settings_round_trip_and_live_defaults() {
    let root = scratch("roundtrip");
    let paths = RuntimePaths::under(&root);
    let (registry, _workspace) = workspace_registry();
    let service = RuntimeService::with_paths(registry, paths.clone());

    assert_eq!(
        service.settings().await.expect("settings load"),
        AppSettings::default(),
        "a missing settings file reads defaults"
    );
    assert!(
        !paths.settings_file.exists(),
        "reading does not create the file"
    );
    assert_eq!(
        service.runtime_defaults().harness,
        AppSettings::default().default_harness_id()
    );

    let mut candidate = AppSettings {
        default_harness: HarnessId::new("opencode-v2"),
        default_model: Some("opencode/big".into()),
        default_variant: Some("high".into()),
        default_variant_highest: true,
        default_agent: Some("build".into()),
        auto_allow_always: Some(false),
        auto_allow_instant: true,
        auto_allow_default_min_seconds: 3,
        auto_allow_default_max_seconds: 7,
        auto_allow_away_min_seconds: 11,
        auto_allow_away_max_seconds: 13,
        workday_start_hour: 7,
        lunch_start_hour: 12,
        lunch_end_hour: 13,
        off_hours_start_hour: 19,
        show_tooltips: false,
        sidebar_chats_per_workspace: 7,
        server_idle_stop_minutes: 9,
        prompt_optimizer: PromptOptimizerSettings {
            enabled: false,
            harness: HarnessId::new("opencode-v2"),
            model: Some("opencode-v2/deepseek-v4.1-flash".into()),
        },
        ..AppSettings::default()
    };
    candidate
        .harnesses
        .get_mut("opencode-v2")
        .expect("default v2 row")
        .enabled = true;
    candidate.notifications.sound_volume = 42;

    let saved = service
        .set_settings(candidate.clone())
        .await
        .expect("settings save");
    assert_eq!(saved, candidate);
    assert_eq!(service.settings().await.expect("settings"), candidate);
    assert!(paths.settings_file.exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(&paths.settings_file)
                .expect("settings metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600,
            "settings.json is owner-only"
        );
    }
    let document = read_json(&paths.settings_file);
    assert_eq!(document["schema_version"], 1);
    assert_eq!(document["default_harness"], "opencode-v2");
    assert_eq!(document["default_model"], "opencode/big");
    assert_eq!(document["default_variant"], "high");
    assert_eq!(document["default_agent"], "build");
    assert_eq!(document["auto_allow_always"], false);
    assert_eq!(document["auto_allow_instant"], true);
    assert_eq!(document["auto_allow_default_min_seconds"], 3);
    assert_eq!(document["notifications"]["sound_volume"], 42);
    assert_eq!(document["prompt_optimizer"]["enabled"], false);
    assert_eq!(document["prompt_optimizer"]["harness"], "opencode-v2");
    assert_eq!(
        document["prompt_optimizer"]["model"],
        "opencode-v2/deepseek-v4.1-flash"
    );
    assert!(
        !root.join("ui.json").exists(),
        "runtime settings never create or touch ui.json"
    );

    assert_eq!(
        service.auto_allow_policy(),
        AutoAllowPolicy::from_settings(&candidate),
        "set_settings applies the auto-allow policy live"
    );
    let defaults = service.runtime_defaults();
    assert_eq!(defaults.harness, HarnessId::new("opencode-v2"));
    assert_eq!(defaults.model.as_deref(), Some("opencode/big"));
    assert_eq!(defaults.variant.as_deref(), Some("high"));
    assert!(defaults.variant_highest);
    assert_eq!(defaults.agent.as_deref(), Some("build"));

    let mut second = candidate.clone();
    second.default_model = Some("opencode/other".into());
    second.default_variant = Some("low".into());
    second.default_variant_highest = false;
    second.default_agent = Some("plan".into());
    service
        .set_settings(second.clone())
        .await
        .expect("second settings save");
    let defaults = service.runtime_defaults();
    assert_eq!(defaults.harness, HarnessId::new("opencode-v2"));
    assert_eq!(defaults.model.as_deref(), Some("opencode/other"));
    assert_eq!(defaults.variant.as_deref(), Some("low"));
    assert!(!defaults.variant_highest);
    assert_eq!(defaults.agent.as_deref(), Some("plan"));

    let before_fresh_load = std::fs::read(&paths.settings_file).expect("settings bytes");
    let (registry, _workspace) = workspace_registry();
    let fresh = RuntimeService::with_paths(registry, paths.clone());
    assert_eq!(
        fresh.settings().await.expect("fresh settings load"),
        second,
        "a fresh runtime loads the current-schema saved document"
    );
    assert_eq!(
        fresh.auto_allow_policy(),
        AutoAllowPolicy::from_settings(&second)
    );
    assert_eq!(
        std::fs::read(&paths.settings_file).expect("settings bytes"),
        before_fresh_load,
        "loading a current-schema file does not rewrite it"
    );
    assert!(!root.join("ui.json").exists());
}

#[tokio::test]
async fn current_schema_with_unknown_keys_and_partial_rows_normalizes_in_memory_then_preserves_unknown()
 {
    let root = scratch("unknown-keys");
    std::fs::create_dir_all(&root).expect("root");
    let paths = RuntimePaths::under(&root);
    let original = r#"{
        "schema_version": 1,
        "harnesses": {"opencode-v2": {"enabled": true}},
        "default_harness": "opencode-v2",
        "show_tooltips": false,
        "future_flag": true,
        "notifications": {"enabled": true, "future_notification_flag": 7}
    }"#;
    std::fs::write(&paths.settings_file, original).expect("write settings");
    let (registry, _workspace) = workspace_registry();
    let service = RuntimeService::with_paths(registry, paths.clone());

    let loaded = service.settings().await.expect("settings load");
    assert_eq!(loaded.default_harness, HarnessId::new("opencode-v2"));
    assert!(!loaded.show_tooltips);
    assert!(
        loaded.harnesses.contains_key("opencode") && loaded.harnesses.contains_key("opencode-v2"),
        "current-schema harness rows are normalized in memory"
    );
    assert_eq!(
        std::fs::read_to_string(&paths.settings_file).expect("settings bytes"),
        original,
        "loading leaves the file untouched, including unknown keys"
    );

    let mut changed = loaded.clone();
    changed.default_model = Some("opencode/after".into());
    service
        .set_settings(changed.clone())
        .await
        .expect("settings save");
    let document = read_json(&paths.settings_file);
    assert_eq!(document["schema_version"], 1);
    assert_eq!(document["default_model"], "opencode/after");
    assert_eq!(
        document["future_flag"], true,
        "unknown top-level keys survive a current-schema save"
    );
    assert_eq!(
        document["notifications"]["future_notification_flag"], 7,
        "unknown nested keys survive a current-schema save"
    );
    assert!(document["harnesses"]["opencode-v2"].is_object());
}

#[tokio::test]
async fn set_settings_normalizes_harness_rows_before_saving() {
    let root = scratch("normalize-harness");
    let paths = RuntimePaths::under(&root);
    let (registry, _workspace) = workspace_registry();
    let service = RuntimeService::with_paths(registry, paths.clone());

    let mut candidate = AppSettings::default();
    candidate.harnesses.clear();
    candidate.harnesses.insert(
        "retired-harness".into(),
        warp_agent_core::settings::HarnessEntry::new(false, "  "),
    );
    candidate.default_harness = HarnessId::new("retired-harness");
    let saved = service
        .set_settings(candidate)
        .await
        .expect("normalized candidate is saved");
    assert!(saved.harnesses.contains_key("opencode"));
    assert!(saved.harnesses.contains_key("opencode-v2"));
    assert!(
        !saved.harnesses.contains_key("retired-harness"),
        "an unregistered harness row is retired"
    );
    assert_eq!(saved.harnesses["opencode-v2"].executable, "opencode");
    assert!(
        saved.harness_enabled("opencode"),
        "the one-enabled-harness invariant is restored"
    );
    assert_eq!(
        saved.default_harness,
        HarnessId::new("opencode"),
        "a disabled default harness falls back to the first enabled one"
    );
    assert_eq!(service.settings().await.expect("settings"), saved);
}

#[tokio::test]
async fn missing_unsupported_newer_corrupt_and_invalid_files_read_defaults_untouched() {
    let defaults = AppSettings::default();
    let missing_root = scratch("missing-settings");
    let missing_paths = RuntimePaths::under(&missing_root);
    let (registry, _workspace) = workspace_registry();
    let missing_service = RuntimeService::with_paths(registry, missing_paths.clone());
    assert_eq!(
        missing_service.settings().await.expect("settings load"),
        defaults
    );
    assert!(!missing_paths.settings_file.exists());

    let documents = [
        (
            "unversioned",
            r#"{"default_harness":"opencode-v2","show_tooltips":false}"#,
        ),
        (
            "older",
            r#"{"schema_version":0,"default_harness":"opencode-v2","show_tooltips":false}"#,
        ),
        (
            "newer",
            r#"{"schema_version":99,"default_harness":"opencode-v2","future":true}"#,
        ),
        ("corrupt", "{not json"),
        ("non-object", "[]"),
        (
            "semantic-invalid",
            r#"{"schema_version":1,"auto_allow_default_min_seconds":-1}"#,
        ),
    ];
    for (tag, document) in documents {
        let root = scratch(&format!("unsupported-settings-{tag}"));
        std::fs::create_dir_all(&root).expect("root");
        let paths = RuntimePaths::under(&root);
        std::fs::write(&paths.settings_file, document).expect("write settings");
        let (registry, _workspace) = workspace_registry();
        let service = RuntimeService::with_paths(registry, paths.clone());
        assert_eq!(
            service.settings().await.expect("settings load"),
            defaults,
            "{tag}: an unusable document reads defaults"
        );
        assert_eq!(
            std::fs::read_to_string(&paths.settings_file).expect("settings bytes"),
            document,
            "{tag}: the file is left exactly as it was"
        );
        assert!(
            !paths.settings_file.with_extension("json.bad").exists(),
            "{tag}: the runtime does not move the file aside"
        );
    }
}

#[tokio::test]
async fn explicit_settings_save_replaces_unsupported_but_never_a_newer_document() {
    let documents = [
        (
            "unversioned",
            r#"{"default_harness":"opencode-v2","show_tooltips":false}"#,
        ),
        (
            "older",
            r#"{"schema_version":0,"default_harness":"opencode-v2","show_tooltips":false}"#,
        ),
        ("corrupt", "{not json"),
        ("non-object", "[]"),
    ];
    for (tag, document) in documents {
        let root = scratch(&format!("settings-replace-{tag}"));
        std::fs::create_dir_all(&root).expect("root");
        let paths = RuntimePaths::under(&root);
        std::fs::write(&paths.settings_file, document).expect("write settings");
        let (registry, _workspace) = workspace_registry();
        let service = RuntimeService::with_paths(registry, paths.clone());
        assert_eq!(
            service.settings().await.expect("settings load"),
            AppSettings::default()
        );
        let candidate = AppSettings {
            show_tooltips: false,
            ..AppSettings::default()
        };
        service
            .set_settings(candidate.clone())
            .await
            .unwrap_or_else(|error| panic!("{tag}: explicit save succeeds: {error}"));
        let written = read_json(&paths.settings_file);
        assert_eq!(written["schema_version"], 1, "{tag}");
        assert_eq!(written["show_tooltips"], false, "{tag}");
        assert_eq!(service.settings().await.expect("settings"), candidate);
    }

    let root = scratch("settings-replace-newer");
    std::fs::create_dir_all(&root).expect("root");
    let paths = RuntimePaths::under(&root);
    let newer = r#"{"schema_version":99,"default_harness":"opencode-v2","future":true}"#;
    std::fs::write(&paths.settings_file, newer).expect("write newer settings");
    let (registry, _workspace) = workspace_registry();
    let service = RuntimeService::with_paths(registry, paths.clone());
    let candidate = AppSettings {
        show_tooltips: false,
        ..AppSettings::default()
    };
    let error = service
        .set_settings(candidate)
        .await
        .expect_err("a newer settings document is never replaced");
    assert!(matches!(error, ServiceError::Unavailable(_)), "{error:?}");
    assert!(error.to_string().starts_with("unavailable:"), "{error}");
    assert_eq!(
        std::fs::read_to_string(&paths.settings_file).expect("settings bytes"),
        newer,
        "the newer document is left untouched"
    );
    assert_eq!(
        service.settings().await.expect("settings"),
        AppSettings::default(),
        "a failed save leaves the defaults snapshot in place"
    );
}

#[tokio::test]
async fn invalid_candidate_and_save_failure_change_nothing() {
    let root = scratch("invalid-candidate");
    let paths = RuntimePaths::under(&root);
    let (registry, _workspace) = workspace_registry();
    let service = RuntimeService::with_paths(registry, paths.clone());
    let baseline = AppSettings {
        default_harness: HarnessId::new("opencode"),
        show_tooltips: false,
        ..AppSettings::default()
    };
    service
        .set_settings(baseline.clone())
        .await
        .expect("baseline saved");
    let file_before = std::fs::read(&paths.settings_file).expect("settings bytes");

    let mut invalid = baseline.clone();
    invalid.auto_allow_default_min_seconds = -1;
    let error = service
        .set_settings(invalid)
        .await
        .expect_err("negative auto-allow seconds are invalid");
    assert!(matches!(error, ServiceError::Invalid(_)), "{error:?}");
    assert!(error.to_string().starts_with("invalid:"), "{error}");
    assert!(
        error.to_string().contains("auto_allow_default_min_seconds"),
        "{error}"
    );
    assert_eq!(service.settings().await.expect("settings"), baseline);
    assert_eq!(
        std::fs::read(&paths.settings_file).expect("settings bytes"),
        file_before,
        "an invalid candidate does not touch the file"
    );
    assert_eq!(
        service.runtime_defaults().harness,
        HarnessId::new("opencode"),
        "live defaults are unchanged"
    );

    let blocked_root = scratch("settings-save-failure");
    std::fs::create_dir_all(&blocked_root).expect("root");
    let blocker = blocked_root.join("blocker");
    std::fs::write(&blocker, "not a directory").expect("blocker file");
    let blocked_paths = RuntimePaths {
        settings_file: blocker.join("settings.json"),
        models_cache_file: blocked_root.join("cache").join("models.json"),
        ..RuntimePaths::under(&blocked_root)
    };
    let (registry, _workspace) = workspace_registry();
    let blocked = RuntimeService::with_paths(registry, blocked_paths.clone());
    assert_eq!(
        blocked.settings().await.expect("settings load"),
        AppSettings::default()
    );
    let candidate = AppSettings {
        show_tooltips: false,
        ..AppSettings::default()
    };
    let error = blocked
        .set_settings(candidate)
        .await
        .expect_err("a path under a regular file cannot be written");
    assert!(matches!(error, ServiceError::Unavailable(_)), "{error:?}");
    assert!(error.to_string().starts_with("unavailable:"), "{error}");
    assert_eq!(
        blocked.settings().await.expect("settings"),
        AppSettings::default(),
        "a failed save leaves the in-memory snapshot unchanged"
    );
    assert!(!blocked_paths.settings_file.exists());
    assert_eq!(
        std::fs::read_to_string(&blocker).expect("blocker bytes"),
        "not a directory"
    );
}

#[tokio::test]
async fn live_auto_allow_policy_follows_settings_and_clock() {
    let root = scratch("live-auto-allow");
    let paths = RuntimePaths::under(&root);
    let (registry, workspace) = workspace_registry();
    let directory = root.join("project");
    std::fs::create_dir_all(&directory).expect("project dir");
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-live", &directory));
    let sender = fake.event_sender();
    let service = RuntimeService::with_paths(registry, paths.clone());
    service
        .register_instance(Box::new(fake))
        .expect("fake registers");
    service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("session indexed");
    let clock = Arc::new(TestClock::new(9, 1));
    service.set_auto_allow_clock(Arc::clone(&clock) as Arc<dyn AutoAllowClock>);

    send(&sender, permission_ask("s-live", "p-default"));
    wait_pending_len(&service, 1).await;
    wait_ask(&service, "p-default", Some(2)).await;

    let mut candidate = service.settings().await.expect("settings");
    candidate.auto_allow_always = Some(false);
    service
        .set_settings(candidate.clone())
        .await
        .expect("auto-allow off saves");
    assert!(!service.auto_allow_policy().enabled);
    wait_ask(&service, "p-default", None).await;
    assert!(
        service
            .pending_asks()
            .await
            .expect("pending asks")
            .iter()
            .all(|ask| ask.auto_countdown.is_none()),
        "turning auto-allow off clears the armed countdown"
    );
    send(&sender, permission_ask("s-live", "p-off"));
    wait_pending_len(&service, 2).await;
    wait_ask(&service, "p-off", None).await;

    candidate.auto_allow_always = Some(true);
    service
        .set_settings(candidate.clone())
        .await
        .expect("auto-allow on saves");
    wait_ask(&service, "p-default", None).await;
    wait_ask(&service, "p-off", None).await;
    let tick = service.tick_auto_allow().await.expect("tick");
    assert!(
        tick.resolved.is_empty(),
        "enabling again does not retroactively arm parked asks"
    );

    candidate.auto_allow_instant = true;
    service
        .set_settings(candidate.clone())
        .await
        .expect("auto-allow instant saves");
    assert!(service.auto_allow_policy().instant);
    send(&sender, permission_ask("s-live", "p-instant"));
    wait_pending_len(&service, 3).await;
    wait_ask(&service, "p-instant", Some(0)).await;
    let tick = service.tick_auto_allow().await.expect("tick");
    assert_eq!(tick.resolved.len(), 1);
    assert_eq!(tick.resolved[0].id, "p-instant");

    candidate.auto_allow_instant = false;
    candidate.auto_allow_default_min_seconds = 5;
    candidate.auto_allow_default_max_seconds = 5;
    candidate.auto_allow_away_min_seconds = 9;
    candidate.auto_allow_away_max_seconds = 9;
    clock.set_hour(12);
    service
        .set_settings(candidate.clone())
        .await
        .expect("range settings save");
    assert_eq!(
        service.auto_allow_policy(),
        AutoAllowPolicy::from_settings(&candidate)
    );
    send(&sender, permission_ask("s-live", "p-away"));
    wait_pending_len(&service, 3).await;
    wait_ask(&service, "p-away", Some(9)).await;

    clock.set_hour(15);
    send(&sender, permission_ask("s-live", "p-work"));
    wait_pending_len(&service, 4).await;
    wait_ask(&service, "p-work", Some(5)).await;

    assert_eq!(
        service.settings().await.expect("settings"),
        candidate,
        "the live snapshot reflects the last saved settings"
    );
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn model_cache_round_trips_normalizes_and_regenerates() {
    let root = scratch("model-cache-roundtrip");
    let paths = RuntimePaths::under(&root);
    let (registry, _workspace) = workspace_registry();
    let service = RuntimeService::with_paths(registry, paths.clone());
    assert!(service.model_cache().await.expect("cache read").is_empty());
    assert!(!paths.models_cache_file.exists());

    let workspace_model = model("workspace/model-a", WORKSPACE, &["high", "low"], 500);
    let other = model("other/model", "other", &["fast"], 100);
    let saved = service
        .save_model_cache(&[
            workspace_model.clone(),
            model("workspace/model-b", WORKSPACE, &[], 700),
            workspace_model.clone(),
            model("", WORKSPACE, &[], 1),
            model("(parser)", WORKSPACE, &[], 1),
            other.clone(),
        ])
        .await
        .expect("cache save");
    assert_eq!(
        saved,
        vec![
            workspace_model.clone(),
            model("workspace/model-b", WORKSPACE, &[], 700),
            other.clone()
        ]
    );
    assert_eq!(service.model_cache().await.expect("cache read"), saved);
    assert!(paths.models_cache_file.exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(&paths.models_cache_file)
                .expect("cache metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600,
            "models.json is owner-only"
        );
    }
    let document = read_json(&paths.models_cache_file);
    assert_eq!(document["schema_version"], 1);
    assert_eq!(document["models"].as_array().map(Vec::len), Some(3));
    assert_eq!(document["models"][0]["key"], "workspace/model-a");
    assert_eq!(document["models"][0]["harness"], WORKSPACE);

    let (registry, _workspace) = workspace_registry();
    let fresh = RuntimeService::with_paths(registry, paths.clone());
    assert_eq!(fresh.model_cache().await.expect("cache read"), saved);
    assert!(!root.join("ui.json").exists());

    let regenerate_root = scratch("model-cache-regenerate");
    let regenerate_paths = RuntimePaths::under(&regenerate_root);
    let directory = regenerate_root.join("project");
    std::fs::create_dir_all(&directory).expect("project dir");
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_models(vec![
            harness_model("workspace/model-a", &["high", "low"], 500),
            harness_model("workspace/model-b", &[], 700),
        ]);
    let (registry, workspace) = workspace_registry();
    let service = RuntimeService::with_paths(registry, regenerate_paths.clone());
    service
        .register_instance(Box::new(fake))
        .expect("fake registers");
    let seeded = service
        .save_model_cache(std::slice::from_ref(&other))
        .await
        .expect("other harness cache saved");
    assert_eq!(seeded, vec![other.clone()]);
    let refreshed = service
        .refresh_model_cache(&workspace, Some(&directory))
        .await
        .expect("catalog refresh regenerates the cache");
    assert_eq!(refreshed.len(), 3);
    assert_eq!(refreshed[0], other, "other harness rows survive a refresh");
    assert_eq!(refreshed[1], workspace_model);
    assert_eq!(
        refreshed[2],
        model("workspace/model-b", WORKSPACE, &[], 700)
    );
    assert_eq!(
        service.model_cache().await.expect("cache read"),
        refreshed,
        "the in-memory snapshot matches the regenerated cache"
    );
    let document = read_json(&regenerate_paths.models_cache_file);
    assert_eq!(document["schema_version"], 1);
    assert_eq!(document["models"].as_array().map(Vec::len), Some(3));
    let (registry, _workspace) = workspace_registry();
    let fresh = RuntimeService::with_paths(registry, regenerate_paths.clone());
    assert_eq!(fresh.model_cache().await.expect("cache read"), refreshed);
}

#[tokio::test]
async fn unsupported_model_cache_reads_empty_untouched_until_explicit_save() {
    let valid = model("opencode/x", "opencode", &["fast"], 1000);
    let documents = [
        ("unversioned", r#"["a/x"]"#),
        ("older", r#"{"schema_version":0,"models":[]}"#),
        (
            "newer",
            r#"{"schema_version":99,"models":[{"key":"future/x"}]}"#,
        ),
        ("corrupt", "{not json"),
        ("non-object", "[]"),
    ];
    for (tag, document) in documents {
        let root = scratch(&format!("cache-unsupported-{tag}"));
        std::fs::create_dir_all(root.join("cache")).expect("cache root");
        let paths = RuntimePaths::under(&root);
        std::fs::write(&paths.models_cache_file, document).expect("write cache");
        let (registry, _workspace) = workspace_registry();
        let service = RuntimeService::with_paths(registry, paths.clone());
        assert!(
            service.model_cache().await.expect("cache read").is_empty(),
            "{tag}: unsupported cache reads empty"
        );
        assert_eq!(
            std::fs::read_to_string(&paths.models_cache_file).expect("cache bytes"),
            document,
            "{tag}: reading leaves the cache untouched"
        );
        assert!(
            !paths.models_cache_file.with_extension("json.bad").exists(),
            "{tag}: the runtime does not move the cache aside"
        );
        if tag == "newer" {
            let error = service
                .save_model_cache(std::slice::from_ref(&valid))
                .await
                .expect_err("the runtime never replaces a newer cache");
            assert!(matches!(error, ServiceError::Unavailable(_)), "{error:?}");
            assert!(error.to_string().starts_with("unavailable:"), "{error}");
            assert_eq!(
                std::fs::read_to_string(&paths.models_cache_file).expect("cache bytes"),
                document
            );
            assert!(service.model_cache().await.expect("cache read").is_empty());
        } else {
            let saved = service
                .save_model_cache(std::slice::from_ref(&valid))
                .await
                .expect("explicit save replaces an unsupported/corrupt cache");
            assert_eq!(saved, vec![valid.clone()]);
            let written = read_json(&paths.models_cache_file);
            assert_eq!(written["schema_version"], 1);
            assert_eq!(written["models"][0]["key"], "opencode/x");
        }
    }
}

#[tokio::test]
async fn a_model_cache_save_failure_changes_nothing() {
    let root = scratch("cache-save-failure");
    std::fs::create_dir_all(&root).expect("root");
    let blocker = root.join("blocker");
    std::fs::write(&blocker, "not a directory").expect("blocker file");
    let paths = RuntimePaths {
        settings_file: root.join("settings.json"),
        models_cache_file: blocker.join("cache").join("models.json"),
        ..RuntimePaths::under(&root)
    };
    let (registry, _workspace) = workspace_registry();
    let service = RuntimeService::with_paths(registry, paths.clone());
    let valid = model("opencode/x", "opencode", &["fast"], 1000);
    let error = service
        .save_model_cache(std::slice::from_ref(&valid))
        .await
        .expect_err("a cache path under a regular file cannot be written");
    assert!(matches!(error, ServiceError::Unavailable(_)), "{error:?}");
    assert!(error.to_string().starts_with("unavailable:"), "{error}");
    assert!(
        service.model_cache().await.expect("cache read").is_empty(),
        "a failed cache save leaves the in-memory cache unchanged"
    );
    assert_eq!(
        std::fs::read_to_string(&blocker).expect("blocker bytes"),
        "not a directory"
    );
}

#[tokio::test]
async fn default_disabled_settings_harness_cannot_start() {
    let root = scratch("default-disabled");
    let paths = RuntimePaths::under(&root);
    let service = RuntimeService::with_paths(HarnessRegistry::builtin(), paths);
    let id = HarnessId::new("opencode-v2");
    let metadata = |harnesses: Vec<warp_agent_core::runtime::HarnessMetadata>| {
        harnesses
            .into_iter()
            .find(|metadata| metadata.id == id)
            .expect("opencode-v2 descriptor")
            .availability
    };
    assert_eq!(
        metadata(service.harnesses().await.expect("harnesses")),
        HarnessAvailability::Disabled,
        "opencode-v2 is disabled by the default normalized settings"
    );
    let started = service.start_harness(&id, None).await;
    assert!(
        matches!(
            started,
            Err(ServiceError::Harness(HarnessError::Disabled(_)))
        ),
        "{started:?}"
    );

    let mut candidate = service.settings().await.expect("settings");
    candidate
        .harnesses
        .get_mut("opencode-v2")
        .expect("default row")
        .enabled = true;
    service
        .set_settings(candidate.clone())
        .await
        .expect("live enable saves");
    assert_eq!(
        metadata(service.harnesses().await.expect("harnesses")),
        HarnessAvailability::Available,
        "a successful set_settings makes the harness available live"
    );
    candidate
        .harnesses
        .get_mut("opencode-v2")
        .expect("row")
        .enabled = false;
    service
        .set_settings(candidate)
        .await
        .expect("live disable saves");
    assert_eq!(
        metadata(service.harnesses().await.expect("harnesses")),
        HarnessAvailability::Disabled
    );
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn live_settings_control_custom_harness_availability_and_executable() {
    let root = scratch("harness-availability");
    let paths = RuntimePaths::under(&root);
    let directory = root.join("project");
    std::fs::create_dir_all(&directory).expect("project dir");
    clear_captured_executables(&directory);
    let (registry, id) = custom_registry();
    let service = RuntimeService::with_paths(registry, paths.clone());

    let metadata = service
        .harness_metadata(&id, Some(&directory))
        .await
        .expect("metadata");
    assert_eq!(
        metadata.availability,
        HarnessAvailability::Available,
        "a descriptor absent from settings stays enabled"
    );
    let started = service
        .start_harness(&id, Some(&directory))
        .await
        .expect("custom harness starts");
    assert_eq!(started.availability, HarnessAvailability::Available);
    assert_eq!(
        captured_executable_list(&directory),
        vec![custom_default_executable()],
        "a descriptor absent from settings launches with settings.harness_executable"
    );
    service
        .stop_harness(&id, Some(&directory))
        .await
        .expect("stop");

    let mut candidate = service.settings().await.expect("settings");
    candidate
        .harnesses
        .insert(CUSTOM.into(), HarnessEntry::new(false, "disabled-bin"));
    service
        .set_settings(candidate.clone())
        .await
        .expect("disabled custom harness saved");
    assert_eq!(
        service
            .harness_metadata(&id, Some(&directory))
            .await
            .expect("metadata")
            .availability,
        HarnessAvailability::Disabled,
        "set_settings disabling a harness changes availability live"
    );
    let started = service.start_harness(&id, Some(&directory)).await;
    assert!(
        matches!(
            started,
            Err(ServiceError::Harness(HarnessError::Disabled(_)))
        ),
        "{started:?}"
    );
    assert_eq!(
        captured_executable_list(&directory).len(),
        1,
        "a disabled harness never reaches its factory"
    );

    candidate
        .harnesses
        .insert(CUSTOM.into(), HarnessEntry::new(true, "custom-bin"));
    service
        .set_settings(candidate.clone())
        .await
        .expect("enabled custom harness saved");
    assert_eq!(
        service
            .harness_metadata(&id, Some(&directory))
            .await
            .expect("metadata")
            .availability,
        HarnessAvailability::Available
    );
    service
        .start_harness(&id, Some(&directory))
        .await
        .expect("enabled custom harness starts");
    assert_eq!(
        captured_executable_list(&directory),
        vec![custom_default_executable(), "custom-bin".to_string()],
        "the factory receives settings.harness_executable, not the descriptor default"
    );
    service
        .stop_harness(&id, Some(&directory))
        .await
        .expect("stop");

    candidate
        .harnesses
        .insert(CUSTOM.into(), HarnessEntry::new(true, "second-bin"));
    service
        .set_settings(candidate.clone())
        .await
        .expect("changed executable saved");
    service
        .start_harness(&id, Some(&directory))
        .await
        .expect("custom harness restarts");
    assert_eq!(
        captured_executable_list(&directory)
            .last()
            .map(String::as_str),
        Some("second-bin"),
        "a live executable change is used by the next launch"
    );
    service
        .stop_harness(&id, Some(&directory))
        .await
        .expect("stop");

    let mut invalid = candidate.clone();
    invalid
        .harnesses
        .insert(CUSTOM.into(), HarnessEntry::new(false, "bad-bin"));
    invalid.auto_allow_default_min_seconds = -1;
    let error = service
        .set_settings(invalid)
        .await
        .expect_err("invalid candidate is rejected");
    assert!(matches!(error, ServiceError::Invalid(_)), "{error:?}");
    assert_eq!(
        service.settings().await.expect("settings"),
        candidate,
        "an invalid candidate leaves settings unchanged"
    );
    assert_eq!(
        service
            .harness_metadata(&id, Some(&directory))
            .await
            .expect("metadata")
            .availability,
        HarnessAvailability::Available
    );
    service
        .start_harness(&id, Some(&directory))
        .await
        .expect("still enabled after invalid save");
    assert_eq!(
        captured_executable_list(&directory),
        vec![
            custom_default_executable(),
            "custom-bin".to_string(),
            "second-bin".to_string(),
            "second-bin".to_string()
        ],
        "an invalid set_settings leaves availability and executable unchanged"
    );
    service
        .stop_harness(&id, Some(&directory))
        .await
        .expect("stop");
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn explicit_config_disabled_set_unions_with_settings() {
    let root = scratch("config-union");
    let paths = RuntimePaths::under(&root);
    let directory = root.join("project");
    std::fs::create_dir_all(&directory).expect("project dir");
    let (registry, id) = custom_registry();
    let mut config = RuntimeServiceConfig {
        paths,
        ..Default::default()
    };
    config.disabled_harnesses.insert(id.clone());
    let service = RuntimeService::with_config(registry, config);
    let mut candidate = AppSettings::default();
    candidate
        .harnesses
        .insert(CUSTOM.into(), HarnessEntry::new(true, "custom-bin"));
    service
        .set_settings(candidate)
        .await
        .expect("settings enable custom harness");
    assert_eq!(
        service
            .harness_metadata(&id, Some(&directory))
            .await
            .expect("metadata")
            .availability,
        HarnessAvailability::Disabled,
        "an explicit config disable still wins over settings"
    );
    let started = service.start_harness(&id, Some(&directory)).await;
    assert!(
        matches!(
            started,
            Err(ServiceError::Harness(HarnessError::Disabled(_)))
        ),
        "{started:?}"
    );
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn save_failed_settings_leave_harness_availability_and_executable_unchanged() {
    let root = scratch("harness-save-failure");
    std::fs::create_dir_all(&root).expect("root");
    let directory = root.join("project");
    std::fs::create_dir_all(&directory).expect("project dir");
    let blocker = root.join("blocker");
    std::fs::write(&blocker, "not a directory").expect("blocker file");
    let paths = RuntimePaths {
        settings_file: blocker.join("settings.json"),
        models_cache_file: root.join("cache").join("models.json"),
        ..RuntimePaths::under(&root)
    };
    clear_captured_executables(&directory);
    let (registry, id) = custom_registry();
    let service = RuntimeService::with_paths(registry, paths);
    assert_eq!(
        service
            .harness_metadata(&id, Some(&directory))
            .await
            .expect("metadata")
            .availability,
        HarnessAvailability::Available
    );
    service
        .start_harness(&id, Some(&directory))
        .await
        .expect("default custom harness starts");
    service
        .stop_harness(&id, Some(&directory))
        .await
        .expect("stop");

    let mut candidate = service.settings().await.expect("settings");
    candidate
        .harnesses
        .insert(CUSTOM.into(), HarnessEntry::new(false, "blocked-bin"));
    let error = service
        .set_settings(candidate)
        .await
        .expect_err("blocked settings save fails");
    assert!(matches!(error, ServiceError::Unavailable(_)), "{error:?}");
    assert_eq!(
        service.settings().await.expect("settings"),
        AppSettings::default()
    );
    assert_eq!(
        service
            .harness_metadata(&id, Some(&directory))
            .await
            .expect("metadata")
            .availability,
        HarnessAvailability::Available,
        "a failed save leaves availability unchanged"
    );
    service
        .start_harness(&id, Some(&directory))
        .await
        .expect("still launches");
    assert_eq!(
        captured_executable_list(&directory),
        vec![custom_default_executable(), custom_default_executable()],
        "a failed save leaves the executable unchanged"
    );
    service
        .stop_harness(&id, Some(&directory))
        .await
        .expect("stop");
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn range_and_hour_changes_do_not_retime_an_armed_countdown() {
    let root = scratch("range-retime");
    let paths = RuntimePaths::under(&root);
    let (registry, workspace) = workspace_registry();
    let directory = root.join("project");
    std::fs::create_dir_all(&directory).expect("project dir");
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-retime", &directory));
    let sender = fake.event_sender();
    let service = RuntimeService::with_paths(registry, paths);
    service
        .register_instance(Box::new(fake))
        .expect("fake registers");
    service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("session indexed");
    let clock = Arc::new(TestClock::new(9, 1));
    service.set_auto_allow_clock(Arc::clone(&clock) as Arc<dyn AutoAllowClock>);

    send(&sender, permission_ask("s-retime", "p-armed"));
    wait_pending_len(&service, 1).await;
    wait_ask(&service, "p-armed", Some(2)).await;

    let mut candidate = service.settings().await.expect("settings");
    candidate.auto_allow_default_min_seconds = 5;
    candidate.auto_allow_default_max_seconds = 5;
    candidate.auto_allow_away_min_seconds = 9;
    candidate.auto_allow_away_max_seconds = 9;
    candidate.workday_start_hour = 7;
    candidate.lunch_start_hour = 11;
    candidate.lunch_end_hour = 13;
    candidate.off_hours_start_hour = 19;
    service
        .set_settings(candidate.clone())
        .await
        .expect("range/hours update saves");
    assert!(
        service.auto_allow_policy().enabled,
        "the update keeps auto-allow enabled"
    );
    wait_ask(&service, "p-armed", Some(2)).await;
    let tick = service.tick_auto_allow().await.expect("tick");
    assert!(tick.resolved.is_empty());
    wait_ask(&service, "p-armed", Some(1)).await;
    let tick = service.tick_auto_allow().await.expect("tick");
    assert_eq!(tick.resolved.len(), 1);
    assert_eq!(tick.resolved[0].id, "p-armed");

    send(&sender, permission_ask("s-retime", "p-fresh"));
    wait_pending_len(&service, 1).await;
    wait_ask(&service, "p-fresh", Some(5)).await;
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn empty_model_cache_regeneration_is_deliberate_and_consistent() {
    let root = scratch("cache-empty");
    let paths = RuntimePaths::under(&root);
    let directory = root.join("project");
    std::fs::create_dir_all(&directory).expect("project dir");
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_models(Vec::new());
    let (registry, workspace) = workspace_registry();
    let service = RuntimeService::with_paths(registry, paths.clone());
    service
        .register_instance(Box::new(fake))
        .expect("fake registers");
    let workspace_model = model("workspace/model-a", WORKSPACE, &["high"], 500);
    let other = model("other/model", "other", &["fast"], 100);
    service
        .save_model_cache(&[workspace_model.clone(), other.clone()])
        .await
        .expect("initial cache saved");

    let models = service
        .refresh_models(&workspace, Some(&directory))
        .await
        .expect("empty catalog refresh succeeds");
    assert!(models.is_empty());
    assert_eq!(
        service.model_cache().await.expect("cache read"),
        vec![other.clone()],
        "an empty catalog removes that harness's rows but keeps other harnesses"
    );
    let document = read_json(&paths.models_cache_file);
    assert_eq!(document["schema_version"], 1);
    assert_eq!(document["models"].as_array().map(Vec::len), Some(1));
    assert_eq!(document["models"][0]["key"], "other/model");

    let saved = service
        .save_model_cache(&[])
        .await
        .expect("empty cache save is deliberate");
    assert!(saved.is_empty());
    assert!(
        service.model_cache().await.expect("cache read").is_empty(),
        "the in-memory snapshot follows an explicit empty save"
    );
    let document = read_json(&paths.models_cache_file);
    assert_eq!(document["schema_version"], 1);
    assert_eq!(document["models"].as_array().map(Vec::len), Some(0));

    service
        .save_model_cache(std::slice::from_ref(&workspace_model))
        .await
        .expect("workspace cache saved");
    let models = service
        .refresh_models(&workspace, Some(&directory))
        .await
        .expect("second empty refresh succeeds");
    assert!(models.is_empty());
    assert!(
        service.model_cache().await.expect("cache read").is_empty(),
        "refreshing to an empty catalog removes the last rows"
    );
    let document = read_json(&paths.models_cache_file);
    assert_eq!(document["schema_version"], 1);
    assert_eq!(document["models"].as_array().map(Vec::len), Some(0));
    let (registry, _workspace) = workspace_registry();
    let fresh = RuntimeService::with_paths(registry, paths.clone());
    assert!(fresh.model_cache().await.expect("fresh cache").is_empty());
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn refresh_models_save_failure_leaves_memory_and_disk_unchanged() {
    let root = scratch("refresh-save-failure");
    std::fs::create_dir_all(&root).expect("root");
    let directory = root.join("project");
    std::fs::create_dir_all(&directory).expect("project dir");
    let blocker = root.join("blocker");
    std::fs::write(&blocker, "not a directory").expect("blocker file");
    let paths = RuntimePaths {
        settings_file: root.join("settings.json"),
        models_cache_file: blocker.join("cache").join("models.json"),
        ..RuntimePaths::under(&root)
    };
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_models(vec![harness_model("workspace/model-a", &["high"], 500)]);
    let (registry, workspace) = workspace_registry();
    let service = RuntimeService::with_paths(registry, paths);
    service
        .register_instance(Box::new(fake))
        .expect("fake registers");
    let error = service
        .refresh_models(&workspace, Some(&directory))
        .await
        .expect_err("cache write failure surfaces");
    assert!(matches!(error, ServiceError::Unavailable(_)), "{error:?}");
    assert!(
        service.model_cache().await.expect("cache read").is_empty(),
        "a failed refresh does not swap the in-memory cache"
    );
    assert_eq!(
        std::fs::read_to_string(&blocker).expect("blocker bytes"),
        "not a directory"
    );
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn current_schema_cache_placeholders_filter_memory_without_rewriting() {
    let root = scratch("cache-placeholders");
    std::fs::create_dir_all(root.join("cache")).expect("cache root");
    let paths = RuntimePaths::under(&root);
    let original = r#"{
  "schema_version": 1,
  "models": [
    {"key": " opencode/x ", "harness": "opencode", "variants": ["fast"], "context_limit": 10},
    {"key": "", "harness": "opencode"},
    {"key": "(parser)", "harness": "opencode"},
    {"key": "opencode/x", "harness": "opencode"},
    {"key": "opencode/x", "harness": "opencode-v2"}
  ]
}"#;
    std::fs::write(&paths.models_cache_file, original).expect("write cache");
    let (registry, _workspace) = workspace_registry();
    let service = RuntimeService::with_paths(registry, paths.clone());
    assert_eq!(
        service.model_cache().await.expect("cache read"),
        vec![
            model("opencode/x", "opencode", &["fast"], 10),
            model("opencode/x", "opencode-v2", &[], 0),
        ],
        "placeholders and duplicates are filtered in memory"
    );
    assert_eq!(
        std::fs::read_to_string(&paths.models_cache_file).expect("cache bytes"),
        original,
        "reading and normalizing the cache does not rewrite the file"
    );
    assert!(
        !paths.models_cache_file.with_extension("json.bad").exists(),
        "the current-schema cache is not moved aside"
    );
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn shutdown_refuses_settings_and_cache_mutations() {
    let root = scratch("shutdown-settings");
    let paths = RuntimePaths::under(&root);
    let (registry, _workspace) = workspace_registry();
    let service = RuntimeService::with_paths(registry, paths.clone());
    let baseline = AppSettings {
        show_tooltips: false,
        ..AppSettings::default()
    };
    service
        .set_settings(baseline.clone())
        .await
        .expect("baseline settings saved");
    let other = model("other/model", "other", &["fast"], 100);
    service
        .save_model_cache(std::slice::from_ref(&other))
        .await
        .expect("baseline cache saved");
    service.shutdown().await.expect("shutdown");
    let settings_before = std::fs::read(&paths.settings_file).expect("settings bytes");
    let cache_before = std::fs::read(&paths.models_cache_file).expect("cache bytes");

    let mut candidate = baseline.clone();
    candidate.show_tooltips = true;
    let settings_result = service.set_settings(candidate).await;
    assert!(
        matches!(settings_result, Err(ServiceError::Shutdown)),
        "{settings_result:?}"
    );
    let cache_result = service
        .save_model_cache(std::slice::from_ref(&model(
            "opencode/x",
            "opencode",
            &["fast"],
            1,
        )))
        .await;
    assert!(
        matches!(cache_result, Err(ServiceError::Shutdown)),
        "{cache_result:?}"
    );
    assert_eq!(
        service.settings().await.expect("settings"),
        baseline,
        "a shutdown-refused settings mutation does not swap memory"
    );
    assert_eq!(
        service.model_cache().await.expect("cache read"),
        vec![other],
        "a shutdown-refused cache mutation does not swap memory"
    );
    assert_eq!(
        std::fs::read(&paths.settings_file).expect("settings bytes"),
        settings_before
    );
    assert_eq!(
        std::fs::read(&paths.models_cache_file).expect("cache bytes"),
        cache_before
    );
}

#[test]
fn runtime_tests_never_use_default_paths() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    // Split the banned spellings so this guard's own source does not trip it.
    let banned_new = ["RuntimeService::", "new("].concat();
    let banned_auto = ["RuntimeService::", "with_auto_allow("].concat();
    let banned_app_defaults = ["RuntimePaths::", "app_defaults()"].concat();
    let banned_default = ["RuntimePaths::", "default()"].concat();
    for relative in [
        "tests/runtime_service_probe.rs",
        "tests/runtime_prompt_probe.rs",
        "tests/runtime_permissions_probe.rs",
        "tests/runtime_settings_probe.rs",
        "tests/runtime_journal_probe.rs",
        "tests/recovery_probe.rs",
    ] {
        let text = std::fs::read_to_string(manifest.join(relative)).expect("runtime source reads");
        assert!(
            !text.contains(&banned_new),
            "{relative} must inject scratch RuntimePaths instead of using RuntimeService::new"
        );
        assert!(
            !text.contains(&banned_auto),
            "{relative} must use with_auto_allow_at with scratch RuntimePaths, never the default-path auto-allow constructor"
        );
        assert!(
            !text.contains(&banned_app_defaults),
            "{relative} must not construct default RuntimePaths in a test"
        );
        assert!(
            !text.contains(&banned_default),
            "{relative} must not construct default RuntimePaths in a test"
        );
        let config_default = ["RuntimeServiceConfig::", "default()"].concat();
        let config_literal = ["RuntimeServiceConfig", " {"].concat();
        let paths_assignment = [".paths", " ="].concat();
        if text.contains(&config_default) {
            assert!(
                text.contains(&paths_assignment),
                "{relative} must replace config.paths before constructing a service"
            );
        }
        for (index, _) in text.match_indices(&config_literal) {
            let rest = &text[index..];
            let end = rest
                .find('}')
                .map(|offset| index + offset)
                .unwrap_or(text.len());
            let literal = &text[index..=end];
            assert!(
                literal.contains("paths,") || literal.contains(&paths_assignment),
                "{relative} must set paths inside every RuntimeServiceConfig literal"
            );
        }
        assert!(
            text.contains("RuntimePaths::under("),
            "{relative} must construct scratch RuntimePaths for its services"
        );
    }
    let service_text =
        std::fs::read_to_string(manifest.join("src/runtime/service.rs")).expect("service reads");
    assert!(
        !service_text.contains(&banned_new),
        "src/runtime/service.rs tests must inject scratch RuntimePaths instead of using RuntimeService::new"
    );
    assert!(
        !service_text.contains(&banned_auto),
        "src/runtime/service.rs tests must use with_auto_allow_at with scratch RuntimePaths"
    );
}
