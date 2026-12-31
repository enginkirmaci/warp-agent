//! Headless extraction probe: the UI-free core drives a fake harness and its
//! own settings without a window, and its manifest/source stay free of GPUI
//! and of warp-flow.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use warp_agent_core::harness::test_support::{FakeHarness, SurfaceHarness};
use warp_agent_core::harness::{
    ConnectionKind, HarnessCapabilities, HarnessDescriptor, HarnessHost, HarnessId,
    HarnessRegistry, InstanceScope,
};
use warp_agent_core::oc::ModelInfo;
use warp_agent_core::paths::AppPaths;
use warp_agent_core::settings::{AppSettings, load_models_cache, save_models_cache};

static HOME_LOCK: Mutex<()> = Mutex::new(());

fn lock_home() -> MutexGuard<'static, ()> {
    HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A scratch `HOME` for the settings/paths check; pair it with [`lock_home`].
struct HomeGuard {
    home: PathBuf,
    old_home: Option<std::ffi::OsString>,
    old_profile: Option<std::ffi::OsString>,
}

impl HomeGuard {
    fn new(name: &str) -> Self {
        let home =
            std::env::temp_dir().join(format!("warp-agent-core-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).expect("scratch home");
        let old_home = std::env::var_os("HOME");
        let old_profile = std::env::var_os("USERPROFILE");
        // edition 2024 marks the process environment as unsafe to mutate
        unsafe {
            std::env::set_var("HOME", &home);
            std::env::set_var("USERPROFILE", &home);
        }
        Self {
            home,
            old_home,
            old_profile,
        }
    }
}

impl Drop for HomeGuard {
    fn drop(&mut self) {
        unsafe {
            match &self.old_home {
                Some(value) => std::env::set_var("HOME", value),
                None => std::env::remove_var("HOME"),
            }
            match &self.old_profile {
                Some(value) => std::env::set_var("USERPROFILE", value),
                None => std::env::remove_var("USERPROFILE"),
            }
        }
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

fn descriptor(id: &str) -> HarnessDescriptor {
    HarnessDescriptor {
        id: HarnessId::new(id),
        label: "fake",
        default_executable: "fake",
        connection: ConnectionKind::Managed,
        scope: InstanceScope::App,
        capabilities: HarnessCapabilities::NONE,
        launch: None,
        factory: None,
    }
}

/// The moved fake harness and its catalog run through the core host with no
/// window, no GPUI context and no child process.
#[test]
fn a_fake_harness_starts_lists_models_and_stops_headlessly() {
    let mut registry = HarnessRegistry::new();
    registry
        .register(descriptor("fake"))
        .expect("the fake descriptor registers");
    let mut host = HarnessHost::new(registry);
    let started = Arc::new(AtomicBool::new(false));
    let stopped = Arc::new(AtomicBool::new(false));
    host.register_instance(Box::new(FakeHarness::with_flags(
        "fake",
        Arc::clone(&started),
        Arc::clone(&stopped),
    )))
    .expect("the fake instance registers");

    let id = HarnessId::new("fake");
    host.with_instance_mut(&id, |harness| harness.start())
        .expect("the fake is registered")
        .expect("the fake starts");
    assert!(started.load(Ordering::SeqCst));
    let models = host
        .with_instance_mut(&id, |harness| harness.models())
        .expect("the fake is registered")
        .expect("the catalog answers");
    assert!(models.is_empty());
    assert!(host.shutdown().is_empty());
    assert!(stopped.load(Ordering::SeqCst));

    // the canned catalog surface proves the model/variant metadata crosses the
    // moved host too
    let mut registry = HarnessRegistry::new();
    registry
        .register(descriptor("surface"))
        .expect("the surface descriptor registers");
    let mut host = HarnessHost::new(registry);
    host.register_instance(Box::new(SurfaceHarness::new("surface")))
        .expect("the surface instance registers");
    let surface = HarnessId::new("surface");
    let models = host
        .with_instance_mut(&surface, |harness| harness.models())
        .expect("the surface is registered")
        .expect("the surface catalog answers");
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].key, "provider-1/model-1");
    assert_eq!(models[0].variants, ["low", "high"]);
    assert!(host.shutdown().is_empty());
}

/// `AppSettings`, paths and the model cache are core APIs and round-trip under
/// a scratch home with no GUI.
#[test]
fn settings_paths_and_model_cache_roundtrip_in_the_core() {
    let _lock = lock_home();
    let home = HomeGuard::new("settings");
    assert_eq!(
        AppPaths::config_dir(),
        home.home.join(".warp").join("agent"),
        "the paths owner resolves the app folder under the scratch home"
    );

    let settings = AppSettings {
        default_harness: HarnessId::new("opencode"),
        ..AppSettings::default()
    };
    settings.save();
    assert!(AppPaths::settings_file().is_file());
    assert_eq!(
        AppSettings::load().default_harness,
        HarnessId::new("opencode")
    );

    let model = ModelInfo {
        key: "opencode/x".into(),
        harness: HarnessId::new("opencode"),
        variants: vec!["fast".into()],
        context_limit: 1000,
    };
    save_models_cache(std::slice::from_ref(&model));
    let loaded = load_models_cache();
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].key, "opencode/x");
    assert_eq!(loaded[0].harness, HarnessId::new("opencode"));
    assert_eq!(loaded[0].variants, ["fast"]);
    assert_eq!(loaded[0].context_limit, 1000);
}

/// The acceptance guard at the manifest level: the core's normal graph names
/// no GPUI crate, no warp-flow crate, and no dependency that would pull GPUI
/// in transitively (`warpui-kit-diff` links gpui unconditionally).
#[test]
fn the_core_manifest_keeps_gpui_and_flow_out_of_its_graph() {
    let manifest = include_str!("../Cargo.toml");
    for line in manifest.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('[') {
            continue;
        }
        let Some((key, _)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim().trim_matches('"');
        assert!(!key.starts_with("gpui"), "gpui dependency in core: {line}");
        assert!(
            !key.starts_with("warp-flow") && !key.starts_with("warp_flow"),
            "warp-flow dependency in core: {line}"
        );
        assert_ne!(
            key, "warpui-kit-diff",
            "warpui-kit-diff links gpui; the pure patch helper lives in core"
        );
    }
}

/// The source guard at the code level: no moved or new core file names GPUI or
/// the Flow client. `UiEvent` therefore cannot carry a Flow event because the
/// type and its Flow client do not exist in this crate.
#[test]
fn core_sources_reference_neither_gpui_nor_the_flow_client() {
    fn rust_files(dir: &Path, files: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).expect("read core src") {
            let entry = entry.expect("src entry");
            let path = entry.path();
            if path.is_dir() {
                rust_files(&path, files);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                files.push(path);
            }
        }
    }

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&root, &mut files);
    files.sort();
    assert!(!files.is_empty(), "the core source tree exists");
    for file in files {
        let text = std::fs::read_to_string(&file).expect("read core source");
        for needle in [
            "gpui",
            "GPUI",
            "FlowEvent",
            "warp-flow",
            "warp_flow",
            "flow_runtime",
            "crate::flow",
        ] {
            assert!(
                !text.contains(needle),
                "{} mentions {needle:?}",
                file.display()
            );
        }
    }
}
