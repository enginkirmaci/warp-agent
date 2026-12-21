//! warp-agent-core — the UI-free runtime core of Warp Agent.
//!
//! This crate is the migration home for the UI-free cluster: paths, logging,
//! `AppSettings` and the model cache, the compiled-in harness adapters and
//! their host, the opencode/dsh transports, the headless runtime service and
//! the legacy in-process net thread and door.
//!
//! # Compatibility section
//!
//! [`oc::spawn_net_thread`] and the [`ipc`] door are the legacy in-process
//! owner. The desktop app still runs them in its own process through these
//! re-exports until the headless runtime takes over and T22 removes the old
//! owner. Nothing new should depend on them: they live here so the UI-free
//! cluster has one home and one implementation while the migration runs.

mod util;
pub use util::{decode_base64, variant_rank};

pub mod client;
pub mod doctor;
pub mod door;
pub mod dsh;
pub mod harness;
pub mod host;
pub mod ipc;
pub mod logging;
pub mod oc;
pub mod paths;
pub mod protocol;
pub mod query;
pub mod recovery;
pub mod runtime;
pub mod settings;

/// The crate version, kept in step with `version.toml` by the pre-commit hook.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The build facts the suite's build script recorded, for the CLI and doctor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BuildFacts {
    pub version: &'static str,
    pub commit: &'static str,
    pub channel: &'static str,
    pub released: &'static str,
}

/// The commit, channel and release date the build recorded.
pub fn build_facts() -> BuildFacts {
    BuildFacts {
        version: VERSION,
        commit: env!("WARP_SUITE_COMMIT"),
        channel: env!("WARP_SUITE_CHANNEL"),
        released: env!("WARP_SUITE_RELEASED"),
    }
}

/// The family support line printed by `warp-agent-cli --version`:
/// `Warp Agent <version> (<commit>) · <channel>`.
pub fn version_line() -> String {
    let facts = build_facts();
    format!(
        "Warp Agent {} ({}) · {}",
        facts.version, facts.commit, facts.channel
    )
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::ffi::OsString;
    use std::path::PathBuf;
    use std::sync::{Mutex, MutexGuard};

    /// Tests that read or rewrite `HOME` take turns: the process environment
    /// is shared by every test in this binary.
    static HOME_LOCK: Mutex<()> = Mutex::new(());

    pub(crate) fn lock_home() -> MutexGuard<'static, ()> {
        HOME_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A scratch `HOME` for a test that reads or writes app state; pair it with
    /// [`lock_home`].
    pub(crate) struct HomeGuard {
        pub(crate) home: PathBuf,
        old_home: Option<OsString>,
        old_profile: Option<OsString>,
    }

    impl HomeGuard {
        pub(crate) fn new() -> Self {
            let home = std::env::temp_dir()
                .join(format!("warp-agent-core-test-home-{}", std::process::id()));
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
}
