//! The app-level harness contract.
//!
//! One method per app-level operation, not one per HTTP endpoint: the adapter
//! owns the protocol mapping. Every adapter implements every method; an
//! unsupported operation returns [`HarnessError::Unsupported`]. The capability
//! descriptor says which of them the UI should offer.

use async_channel::Receiver;
use std::path::{Path, PathBuf};

use super::types::{
    Agent, Command, CommandRun, FileDiff, FormAnswer, FormRequest, HarnessError, HarnessEvent,
    HarnessHealth, HarnessId, HarnessReattach, HistoryMessage, InboxDelivery, InboxItem, McpConfig,
    McpServer, Model, NewSession, PermissionDecision, PermissionRequest, Prompt, Provider,
    SessionId, SessionSummary, Skill, TurnObservation, TurnObservationRequest,
};

/// One harness instance: its lifecycle, its catalogs, its sessions and turns,
/// its approvals and its one event stream.
///
/// Every method is called on the app's net thread: it may block on the
/// harness's I/O, and it must never run on the UI thread. The store and the
/// UI reach the host, not an adapter directly.
pub trait Harness: Send + Sync {
    /// The stable id this instance was created for.
    fn id(&self) -> HarnessId;

    /// The workspace this instance serves, for a per-workspace harness.
    fn scope(&self) -> Option<PathBuf> {
        None
    }

    /// The last known health state; cheap, never blocks on the network.
    fn health(&self) -> HarnessHealth;

    /// Start the managed process or attach to the shared service.
    fn start(&mut self) -> Result<(), HarnessError>;

    /// Start without waking a shared service its owner stopped: an operation
    /// that only reads must not bring one back. A managed child is this host's
    /// own, so by default there is nothing to hold back.
    fn start_attached(&mut self) -> Result<(), HarnessError> {
        self.start()
    }

    /// An explicit Start of an instance that is already tracked: an attached
    /// adapter checks its service and may start it again.
    fn revive(&mut self) -> Result<(), HarnessError> {
        Ok(())
    }

    /// Stop the managed process, or disconnect from the attached service.
    fn stop(&mut self) -> Result<(), HarnessError>;

    /// The provider catalog, when the harness exposes one separately.
    fn providers(&mut self) -> Result<Vec<Provider>, HarnessError>;

    /// The model catalog with each model's variants.
    fn models(&mut self) -> Result<Vec<Model>, HarnessError>;

    /// The agent list.
    fn agents(&mut self) -> Result<Vec<Agent>, HarnessError>;

    /// The slash-command list. Some harnesses scope their catalog to a
    /// session's agent or workspace location; `session` and `directory`
    /// carry that context when the caller has them.
    fn commands(
        &mut self,
        session: Option<&SessionId>,
        directory: Option<&Path>,
    ) -> Result<Vec<Command>, HarnessError>;

    /// The skill list; `session` and `directory` carry the optional agent
    /// or workspace scope, as for [`Harness::commands`].
    fn skills(
        &mut self,
        session: Option<&SessionId>,
        directory: Option<&Path>,
    ) -> Result<Vec<Skill>, HarnessError>;

    /// The session list.
    fn sessions(&mut self) -> Result<Vec<SessionSummary>, HarnessError>;

    /// One session's summary.
    fn session(&mut self, session: &SessionId) -> Result<SessionSummary, HarnessError>;

    /// One session's stored transcript.
    fn transcript(&mut self, session: &SessionId) -> Result<Vec<HistoryMessage>, HarnessError>;

    /// Evidence about a session's current turn for recovery reconciliation.
    /// Optional: adapters that cannot establish safe evidence return
    /// `Unsupported` (or `Indeterminate`), and recovery falls back to the
    /// conservative interrupted outcome.
    fn observe_turn(
        &mut self,
        _session: &SessionId,
        _request: &TurnObservationRequest,
    ) -> Result<TurnObservation, HarnessError> {
        Err(HarnessError::Unsupported("observe_turn"))
    }

    /// Evidence about an already-active run's turn for live reconciliation.
    ///
    /// Unlike [`Self::observe_turn`], which decides how recovery may resume a
    /// turn after a restart, this probe only answers whether a turn that the
    /// runtime already owns is still active, has completed with its final
    /// assistant text, is waiting on an ask, or can no longer be determined.
    /// It is the safety net for adapters whose terminal notifications travel
    /// over a lossy stream. Adapters without a safe live probe return
    /// `Unsupported` and keep their event-driven settlement.
    fn probe_active_turn(
        &mut self,
        _session: &SessionId,
        _request: &TurnObservationRequest,
    ) -> Result<TurnObservation, HarnessError> {
        Err(HarnessError::Unsupported("probe_active_turn"))
    }

    /// Best-effort cleanup of server-side state left by a recovered turn the
    /// runtime has decided not to continue (an orphaned busy flag, a stale
    /// running tool). Called before the run is settled `interrupted`; the
    /// default is a no-op and errors are ignored by the runtime.
    fn release_recovered_turn(&mut self, _session: &SessionId) -> Result<(), HarnessError> {
        Ok(())
    }

    /// The identity/endpoint/auth of this instance's managed child, when it
    /// started or was adopted as a reattachable managed process. Optional:
    /// adapters with no managed child (and test doubles) return None.
    fn managed_child(&self) -> Option<HarnessReattach> {
        None
    }

    /// Create a session, optionally as a child of another.
    fn create_session(&mut self, spec: NewSession) -> Result<SessionSummary, HarnessError>;

    /// Fork a session, optionally before a message.
    fn fork_session(
        &mut self,
        session: &SessionId,
        before: Option<&str>,
    ) -> Result<SessionSummary, HarnessError>;

    /// Rename a session.
    fn rename_session(&mut self, session: &SessionId, title: &str) -> Result<(), HarnessError>;

    /// Delete a session and its children.
    fn delete_session(&mut self, session: &SessionId) -> Result<(), HarnessError>;

    /// Send one prompt to a session.
    fn send_prompt(&mut self, session: &SessionId, prompt: Prompt) -> Result<(), HarnessError>;

    /// Interrupt the session's running turn.
    fn interrupt(&mut self, session: &SessionId) -> Result<(), HarnessError>;

    /// Compact the session's context. `model` is the caller's "provider/model"
    /// when it knows one (opencode v1's summarize route needs it); an adapter
    /// whose route takes no model ignores it.
    fn compact(&mut self, session: &SessionId, model: Option<&str>) -> Result<(), HarnessError>;

    /// Run a slash command in a session.
    fn run_command(&mut self, session: &SessionId, command: CommandRun)
    -> Result<(), HarnessError>;

    /// Activate a skill for a session.
    fn activate_skill(&mut self, session: &SessionId, skill: &str) -> Result<(), HarnessError>;

    /// The pending permission requests for a session.
    fn permissions(&mut self, session: &SessionId) -> Result<Vec<PermissionRequest>, HarnessError>;

    /// Answer one permission request.
    fn reply_permission(
        &mut self,
        session: &SessionId,
        request: &str,
        decision: PermissionDecision,
    ) -> Result<(), HarnessError>;

    /// The pending forms (structured questions) for a session.
    fn forms(&mut self, session: &SessionId) -> Result<Vec<FormRequest>, HarnessError>;

    /// Answer one form.
    fn reply_form(
        &mut self,
        session: &SessionId,
        form: &str,
        answer: FormAnswer,
    ) -> Result<(), HarnessError>;

    /// The session's file diffs.
    fn diff(&mut self, session: &SessionId) -> Result<Vec<FileDiff>, HarnessError>;

    /// Filename search for the `@` mention menu, scoped to the workspace.
    fn find_files(&mut self, query: &str) -> Result<Vec<String>, HarnessError>;

    /// Drop any folded state for a chat the app deleted.
    fn forget_session(&mut self, session: &SessionId) -> Result<(), HarnessError>;

    /// The session's queued inbox items.
    fn inbox(&mut self, session: &SessionId) -> Result<Vec<InboxItem>, HarnessError>;

    /// Change an inbox item's delivery mode.
    fn update_inbox(
        &mut self,
        session: &SessionId,
        item: &str,
        delivery: InboxDelivery,
    ) -> Result<(), HarnessError>;

    /// Cancel an inbox item that has not been delivered yet.
    fn cancel_inbox(&mut self, session: &SessionId, item: &str) -> Result<(), HarnessError>;

    /// Stage a revert before a message.
    fn stage_revert(&mut self, session: &SessionId, before: &str) -> Result<(), HarnessError>;

    /// Commit a staged revert.
    fn commit_revert(&mut self, session: &SessionId) -> Result<(), HarnessError>;

    /// Clear a staged revert.
    fn clear_revert(&mut self, session: &SessionId) -> Result<(), HarnessError>;

    /// Run one shell command in the session's directory.
    fn run_shell(&mut self, session: &SessionId, command: &str) -> Result<(), HarnessError>;

    /// Keep the session running in the background.
    fn background_session(&mut self, session: &SessionId) -> Result<(), HarnessError>;

    /// The MCP server list.
    fn mcp_servers(&mut self) -> Result<Vec<McpServer>, HarnessError>;

    /// Scope runtime MCP list/connect/disconnect calls to a workspace on an
    /// App-scoped multi-location adapter (such as opencode v2's shared
    /// service). Per-workspace adapters ignore it. Default no-op.
    fn set_mcp_location(&mut self, _directory: Option<PathBuf>) {}

    /// Add an MCP server.
    fn add_mcp(&mut self, config: McpConfig) -> Result<(), HarnessError>;

    /// Connect a known MCP server.
    fn connect_mcp(&mut self, name: &str) -> Result<(), HarnessError>;

    /// Disconnect a known MCP server.
    fn disconnect_mcp(&mut self, name: &str) -> Result<(), HarnessError>;

    /// Remove an MCP server.
    fn remove_mcp(&mut self, name: &str) -> Result<(), HarnessError>;

    /// The instance's one event stream.
    fn events(&self) -> Receiver<HarnessEvent>;
}
