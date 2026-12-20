//! The runtime's session index: one deterministic, in-memory view of the
//! sessions a harness has created, refreshed or announced, plus the ownership
//! placeholder the prompt paths will enforce.
//!
//! The index is pure state: it never calls a harness and holds no lock, so the
//! runtime service can apply adapter events and pull refreshes in one place
//! and a unit test can drive the same transitions without a process.
//!
//! Ownership is explicit and durable-ready: a harness-namespace create is
//! `external`, a session discovered from a backend is `unmanaged`, and a
//! runtime-owned prompt turn will record `runtime`. Refreshes and later events
//! never downgrade a recorded owner.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::harness::{
    HarnessEvent, HarnessId, SessionId, SessionOrigin, SessionState, SessionSummary,
};

/// Who may drive a session. The names are the durable `created_by` vocabulary
/// the runtime records; only `Runtime` sessions are eligible for automatic
/// recovery, and an explicit runtime-owned prompt is what promotes an
/// unmanaged session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionOwnership {
    Runtime,
    External,
    Unmanaged,
}

/// One session as the runtime tracks it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionRecord {
    pub id: SessionId,
    pub harness: HarnessId,
    /// The workspace folder the session runs in, when its harness has one.
    pub directory: Option<PathBuf>,
    pub title: String,
    pub parent: Option<SessionId>,
    pub running: bool,
    pub ownership: SessionOwnership,
    pub updated_ms: i64,
    pub created_ms: i64,
    pub origin: Option<SessionOrigin>,
}

/// A change to the session index, published on the runtime event stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionEvent {
    Created(SessionRecord),
    Updated(SessionRecord),
    Removed(SessionRecord),
}

/// The runtime's session records, keyed by harness and session id.
///
/// A `BTreeMap` keeps listing and event application deterministic: the same
/// sequence of calls always yields the same order regardless of hash seeds.
///
/// Identity assumption (the same one the app's session map uses): a session id
/// is unique within one harness id, across every workspace folder that harness
/// serves. A per-workspace harness keeps its folders isolated in the service's
/// instance map; its backend-generated session ids are the session identity
/// the runtime records, and callers must not reuse one id across folders.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionIndex {
    records: BTreeMap<(HarnessId, SessionId), SessionRecord>,
}

impl SessionIndex {
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert a session restored from the durable runtime index without
    /// emitting an event. Used only during the runtime's initial load.
    pub(super) fn restore(&mut self, record: SessionRecord) {
        self.records
            .insert((record.harness.clone(), record.id.clone()), record);
    }

    /// Every tracked session, ordered by harness then session id.
    pub fn list(&self) -> Vec<SessionRecord> {
        self.records.values().cloned().collect()
    }

    /// One session by harness and id.
    pub fn get(&self, harness: &HarnessId, session: &SessionId) -> Option<&SessionRecord> {
        self.records.get(&(harness.clone(), session.clone()))
    }

    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// Fold a full harness list row into the index. A new record is unmanaged
    /// (discovered, no ownership record yet); an existing record keeps its
    /// owner. A list row that omits a parent, origin or title (empty title)
    /// leaves the fact already learned from events or an earlier refresh in
    /// place; only a non-empty title or an explicit parent/origin updates it.
    /// Used by pull refreshes and by a list-shaped observation.
    pub fn record_summary(
        &mut self,
        harness: &HarnessId,
        summary: SessionSummary,
        directory: Option<PathBuf>,
    ) -> Option<SessionEvent> {
        self.record_summary_as(harness, summary, directory, None)
    }

    /// Fold an explicitly created session into the index. The supplied
    /// ownership applies to a new record and promotes an unmanaged one; an
    /// already recorded `runtime` or `external` owner is kept, so a later
    /// create/refresh can never take ownership away from its recorded owner.
    pub fn record_created(
        &mut self,
        harness: &HarnessId,
        summary: SessionSummary,
        directory: Option<PathBuf>,
        ownership: SessionOwnership,
    ) -> Option<SessionEvent> {
        self.record_summary_as(harness, summary, directory, Some(ownership))
    }

    /// Fold one typed harness event into the index. Only session facts move
    /// records; a missing title or parent leaves the known value in place (an
    /// update that omits a parent never detaches a child), while a status
    /// event carries the running flag and a deletion removes the record.
    pub fn record_event(
        &mut self,
        harness: &HarnessId,
        directory: Option<&Path>,
        event: &HarnessEvent,
    ) -> Option<SessionEvent> {
        let session = match event {
            HarnessEvent::SessionCreated { session, .. }
            | HarnessEvent::SessionChanged { session, .. }
            | HarnessEvent::SessionStatus { session, .. }
            | HarnessEvent::SessionDeleted { session } => session,
            _ => return None,
        };
        let key = (harness.clone(), session.clone());
        let existing = self.records.get(&key).cloned();
        if matches!(event, HarnessEvent::SessionDeleted { .. }) {
            return self.records.remove(&key).map(SessionEvent::Removed);
        }
        let mut next = existing.clone().unwrap_or_else(|| SessionRecord {
            id: session.clone(),
            harness: harness.clone(),
            directory: directory.map(Path::to_path_buf),
            title: String::new(),
            parent: None,
            running: false,
            ownership: SessionOwnership::Unmanaged,
            updated_ms: 0,
            created_ms: 0,
            origin: None,
        });
        if next.directory.is_none() {
            next.directory = directory.map(Path::to_path_buf);
        }
        match event {
            HarnessEvent::SessionCreated { title, parent, .. }
            | HarnessEvent::SessionChanged { title, parent, .. } => {
                if let Some(title) = title {
                    next.title = title.clone();
                }
                if let Some(parent) = parent {
                    next.parent = Some(parent.clone());
                }
            }
            HarnessEvent::SessionStatus { state, .. } => {
                next.running = matches!(state, SessionState::Busy | SessionState::Retry);
            }
            HarnessEvent::SessionDeleted { .. } => unreachable!("deletions return above"),
            _ => return None,
        }
        self.commit(key, existing, next)
    }

    /// Claim one unmanaged record for an owner and publish the update. This is
    /// the seam the runtime-owned prompt path uses when an explicit prompt
    /// adopts an unmanaged session; it never creates a record out of thin air,
    /// and it never takes an `external` or `runtime` record away from its
    /// recorded owner.
    pub fn set_ownership(
        &mut self,
        harness: &HarnessId,
        session: &SessionId,
        ownership: SessionOwnership,
    ) -> Option<SessionEvent> {
        let key = (harness.clone(), session.clone());
        let existing = self.records.get(&key)?.clone();
        if existing.ownership != SessionOwnership::Unmanaged || existing.ownership == ownership {
            return None;
        }
        let mut next = existing.clone();
        next.ownership = ownership;
        self.commit(key, Some(existing), next)
    }

    fn record_summary_as(
        &mut self,
        harness: &HarnessId,
        summary: SessionSummary,
        directory: Option<PathBuf>,
        ownership: Option<SessionOwnership>,
    ) -> Option<SessionEvent> {
        let key = (harness.clone(), summary.id.clone());
        let existing = self.records.get(&key).cloned();
        let directory = summary.directory.clone().or(directory).or_else(|| {
            existing
                .as_ref()
                .and_then(|record| record.directory.clone())
        });
        let ownership = match ownership {
            None => existing
                .as_ref()
                .map_or(SessionOwnership::Unmanaged, |record| record.ownership),
            Some(requested) => match &existing {
                None => requested,
                Some(record) if record.ownership == SessionOwnership::Unmanaged => requested,
                Some(record) => record.ownership,
            },
        };
        // A list row has no "known" flags: a missing parent/origin/empty title
        // is an omission, not an instruction to erase a fact learned from an
        // event or an earlier refresh. The additive parent rule depends on it.
        let title = if summary.title.is_empty() {
            existing
                .as_ref()
                .map_or(String::new(), |record| record.title.clone())
        } else {
            summary.title
        };
        let parent = summary
            .parent
            .or_else(|| existing.as_ref().and_then(|record| record.parent.clone()));
        let origin = summary
            .origin
            .or_else(|| existing.as_ref().and_then(|record| record.origin));
        let updated_ms = if summary.updated_ms != 0 {
            summary.updated_ms
        } else {
            existing.as_ref().map_or(0, |record| record.updated_ms)
        };
        let created_ms = if summary.created_ms != 0 {
            summary.created_ms
        } else {
            existing.as_ref().map_or(0, |record| record.created_ms)
        };
        let record = SessionRecord {
            id: summary.id,
            harness: harness.clone(),
            directory,
            title,
            parent,
            running: summary.running,
            ownership,
            updated_ms,
            created_ms,
            origin,
        };
        self.commit(key, existing, record)
    }

    fn commit(
        &mut self,
        key: (HarnessId, SessionId),
        existing: Option<SessionRecord>,
        record: SessionRecord,
    ) -> Option<SessionEvent> {
        if existing.as_ref() == Some(&record) {
            return None;
        }
        let created = existing.is_none();
        self.records.insert(key, record.clone());
        Some(if created {
            SessionEvent::Created(record)
        } else {
            SessionEvent::Updated(record)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(
        id: &str,
        title: &str,
        parent: Option<&str>,
        directory: Option<&str>,
    ) -> SessionSummary {
        SessionSummary {
            id: SessionId::new(id),
            title: title.into(),
            parent: parent.map(SessionId::new),
            directory: directory.map(PathBuf::from),
            updated_ms: 10,
            created_ms: 5,
            running: false,
            origin: None,
        }
    }

    #[test]
    fn event_updates_keep_the_recorded_owner_and_add_a_parent_without_clearing_it() {
        let harness = HarnessId::new("fake");
        let directory = PathBuf::from("/tmp/ws");
        let session = SessionId::new("s-1");
        let mut index = SessionIndex::new();

        let created = index
            .record_created(
                &harness,
                summary("s-1", "Seed", None, Some("/tmp/ws")),
                None,
                SessionOwnership::Runtime,
            )
            .expect("a new record is a change");
        let SessionEvent::Created(record) = created else {
            unreachable!("the first record is a creation");
        };
        assert_eq!(record.ownership, SessionOwnership::Runtime);

        let attached = index
            .record_event(
                &harness,
                Some(&directory),
                &HarnessEvent::SessionChanged {
                    session: session.clone(),
                    title: Some("Renamed".into()),
                    parent: Some(SessionId::new("root")),
                    agent: None,
                },
            )
            .expect("the title and parent changed");
        let SessionEvent::Updated(record) = attached else {
            unreachable!("an existing record is an update");
        };
        assert_eq!(record.title, "Renamed");
        assert_eq!(record.parent.as_ref().map(SessionId::as_str), Some("root"));
        assert_eq!(record.ownership, SessionOwnership::Runtime);

        let retitled = index
            .record_event(
                &harness,
                Some(&directory),
                &HarnessEvent::SessionChanged {
                    session: session.clone(),
                    title: Some("Again".into()),
                    parent: None,
                    agent: None,
                },
            )
            .expect("the title changed");
        let SessionEvent::Updated(record) = retitled else {
            unreachable!("an existing record is an update");
        };
        assert_eq!(record.title, "Again");
        assert_eq!(
            record.parent.as_ref().map(SessionId::as_str),
            Some("root"),
            "an omitted parent leaves the known lineage in place"
        );

        let busy = index
            .record_event(
                &harness,
                Some(&directory),
                &HarnessEvent::SessionStatus {
                    session: session.clone(),
                    state: SessionState::Busy,
                },
            )
            .expect("running changed");
        assert!(matches!(
            busy,
            SessionEvent::Updated(record) if record.running
        ));
        let idle = index
            .record_event(
                &harness,
                Some(&directory),
                &HarnessEvent::SessionStatus {
                    session: session.clone(),
                    state: SessionState::Idle,
                },
            )
            .expect("idle changed");
        assert!(matches!(
            idle,
            SessionEvent::Updated(record) if !record.running
        ));

        let removed = index
            .record_event(
                &harness,
                Some(&directory),
                &HarnessEvent::SessionDeleted {
                    session: session.clone(),
                },
            )
            .expect("a known session was removed");
        assert!(matches!(removed, SessionEvent::Removed(record) if record.id == session));
        assert!(index.get(&harness, &session).is_none());
        assert!(index.is_empty());
    }

    #[test]
    fn a_refresh_records_unmanaged_sessions_and_an_explicit_create_only_upgrades_unmanaged() {
        let harness = HarnessId::new("fake");
        let directory = PathBuf::from("/tmp/ws");
        let mut index = SessionIndex::new();

        let discovered = index
            .record_summary(
                &harness,
                summary("s-1", "Discovered", None, None),
                Some(directory.clone()),
            )
            .expect("a new record is a change");
        let SessionEvent::Created(record) = discovered else {
            unreachable!("the first record is a creation");
        };
        assert_eq!(record.ownership, SessionOwnership::Unmanaged);
        assert_eq!(record.directory, Some(directory));

        let promoted = index
            .record_created(
                &harness,
                summary("s-1", "Created", None, Some("/tmp/ws")),
                None,
                SessionOwnership::External,
            )
            .expect("ownership was promoted");
        let SessionEvent::Updated(record) = promoted else {
            unreachable!("an existing record is an update");
        };
        assert_eq!(record.ownership, SessionOwnership::External);

        let refreshed = index
            .record_summary(
                &harness,
                summary("s-1", "Discovered", None, Some("/tmp/ws")),
                None,
            )
            .expect("the title changed");
        let SessionEvent::Updated(record) = refreshed else {
            unreachable!("an existing record is an update");
        };
        assert_eq!(
            record.ownership,
            SessionOwnership::External,
            "a refresh never takes a recorded owner away"
        );

        assert!(
            index
                .set_ownership(&harness, &SessionId::new("s-1"), SessionOwnership::Runtime)
                .is_none(),
            "an external record is never claimed by the runtime"
        );
        assert_eq!(
            index
                .get(&harness, &SessionId::new("s-1"))
                .expect("external record")
                .ownership,
            SessionOwnership::External
        );

        index
            .record_summary(
                &harness,
                summary("s-2", "Unmanaged", None, Some("/tmp/ws")),
                None,
            )
            .expect("the second record is created");
        let claimed = index
            .set_ownership(&harness, &SessionId::new("s-2"), SessionOwnership::Runtime)
            .expect("an unmanaged session can be claimed");
        let SessionEvent::Updated(record) = claimed else {
            unreachable!("an existing record is an update");
        };
        assert_eq!(record.ownership, SessionOwnership::Runtime);

        let kept = index
            .record_created(
                &harness,
                summary("s-2", "Retitled", None, Some("/tmp/ws")),
                None,
                SessionOwnership::External,
            )
            .expect("the title changed");
        let SessionEvent::Updated(record) = kept else {
            unreachable!("an existing record is an update");
        };
        assert_eq!(
            record.ownership,
            SessionOwnership::Runtime,
            "a later create cannot downgrade a runtime-owned record"
        );
    }

    #[test]
    fn a_refresh_that_omits_parent_origin_and_title_keeps_the_known_facts() {
        let harness = HarnessId::new("fake");
        let mut index = SessionIndex::new();
        let first = SessionSummary {
            id: SessionId::new("s-1"),
            title: "Named".into(),
            parent: Some(SessionId::new("root")),
            directory: Some(PathBuf::from("/tmp/ws")),
            updated_ms: 10,
            created_ms: 5,
            running: false,
            origin: Some(SessionOrigin::Subagent),
        };
        index
            .record_summary(&harness, first, None)
            .expect("the first summary creates the record");

        let omitted = SessionSummary {
            id: SessionId::new("s-1"),
            title: String::new(),
            parent: None,
            directory: None,
            updated_ms: 10,
            created_ms: 5,
            running: false,
            origin: None,
        };
        assert!(
            index.record_summary(&harness, omitted, None).is_none(),
            "omitted facts do not change the record"
        );
        let record = index
            .get(&harness, &SessionId::new("s-1"))
            .expect("the record stays indexed");
        assert_eq!(record.title, "Named");
        assert_eq!(record.parent.as_ref().map(SessionId::as_str), Some("root"));
        assert_eq!(record.origin, Some(SessionOrigin::Subagent));
        assert_eq!(record.directory, Some(PathBuf::from("/tmp/ws")));
    }
}
