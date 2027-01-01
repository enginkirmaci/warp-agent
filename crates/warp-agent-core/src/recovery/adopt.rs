//! Verified managed-child adoption policy and reaper handoff.
//!
//! Process identity/endpoint checks are adapter-neutral; the adapter's own
//! `start` path performs the harness-specific endpoint/auth/health exchange
//! and reattaches without spawning. No adapter id or branch lives here.

use std::path::Path;

use crate::harness::{HarnessId, ManagedChildIdentity, ManagedChildRecord};

/// One verified adopted child, safe to log/report (no launch credential).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdoptedChild {
    pub harness: HarnessId,
    pub directory: Option<std::path::PathBuf>,
    pub identity: ManagedChildIdentity,
}

/// One stored child record that failed adoption verification. The reason is
/// safe to surface: it never contains endpoint credentials.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdoptFailure {
    pub harness: HarnessId,
    pub directory: Option<std::path::PathBuf>,
    pub pid: u32,
    pub reason: String,
}

/// Outcome of one adoption pass before the reaper handoff.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AdoptionReport {
    pub adopted: Vec<AdoptedChild>,
    pub rejected: Vec<AdoptFailure>,
}

impl AdoptionReport {
    /// The identities the reaper must leave alone because they are now
    /// attached to this runtime.
    pub fn adopted_identities(&self) -> Vec<ManagedChildIdentity> {
        self.adopted
            .iter()
            .map(|child| child.identity.clone())
            .collect()
    }

    /// Run the existing exact-shape stale sweep for the remainder. T14 calls
    /// this after adoption (or uses the runtime's combined method).
    pub fn reap_remainder(&self) {
        reap_stale_children_after_adoption(&self.adopted_identities());
    }
}

/// Reap the remainder after adoption while protecting the adopted identities.
/// Kept here so runtime policy never names the child-process module directly.
pub fn reap_stale_children_after_adoption(adopted: &[ManagedChildIdentity]) {
    crate::oc::reap_stale_children_except(adopted);
}

/// Stop the recorded children of an earlier host that this one did not adopt.
///
/// The argv sweep only trusts PPID 1, and a desktop session reparents orphans
/// to `systemd --user` instead, so it never sees them there. A record is the
/// stronger proof: the earlier host wrote the exact process it spawned, and the
/// caller owns the instance lock, so that host is gone. A process that no
/// longer matches its record exactly is never signalled.
pub fn stop_recorded_children(recorded: &[ManagedChildIdentity]) {
    for identity in recorded {
        if !crate::oc::managed_child_identity_is_current(identity) {
            continue;
        }
        match crate::oc::terminate_verified_managed_child(identity) {
            Ok(()) => tracing::info!(
                pid = identity.pid,
                "stopped a managed harness child an earlier host left behind"
            ),
            Err(error) => tracing::warn!(
                pid = identity.pid,
                "could not stop a managed harness child an earlier host left behind: {error}"
            ),
        }
    }
}

/// Whether a persisted managed-child identity still names the same live
/// process owned by this user. Kept here so runtime policy can check a dead
/// child on demand without naming the child-process module directly (the same
/// adapter-neutral seam as adoption and the reaper handoff above).
pub fn managed_child_is_current(identity: &ManagedChildIdentity) -> bool {
    crate::oc::managed_child_identity_is_current(identity)
}

/// Verify process identity, ownership, harness/directory association and the
/// endpoint/argv-port relation before an adapter is asked to reattach. The
/// adapter's `start` then verifies health/auth and performs the attach.
pub fn verify_record(
    record: &ManagedChildRecord,
    expected_harness: &HarnessId,
    expected_directory: Option<&Path>,
) -> Result<(), String> {
    if &record.harness != expected_harness {
        return Err("stored child record names a different harness".into());
    }
    if record.directory.as_deref() != expected_directory {
        return Err("stored child record names a different workspace".into());
    }
    crate::oc::verify_managed_child_identity(
        &record.reattach.identity,
        expected_harness,
        expected_directory,
    )?;
    crate::oc::verify_managed_child_endpoint(&record.reattach.identity, &record.reattach.base_url)?;
    Ok(())
}
