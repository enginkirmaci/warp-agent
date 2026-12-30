//! T07 probe: pending permission/question asks, manual replies, the auto-allow
//! policy clock/tick seam and run Waiting integration, all headless.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_channel::{Receiver, Sender};
use serde_json::json;

use warp_agent_core::harness::test_support::{FakeCallThreadLog, FakeHarness, FakeReplyGate};
use warp_agent_core::harness::{
    ConnectionKind, FormAnswer, FormField, FormFieldKind, FormRequest, Harness,
    HarnessCapabilities, HarnessConfig, HarnessDescriptor, HarnessError, HarnessEvent, HarnessId,
    HarnessRegistry, InstanceScope, MessageRole, MessageSnapshot, ModelChoice, PartPayload,
    PartSnapshot, PermissionDecision, PermissionRequest, Prompt, SessionId, SessionState,
    SessionSummary,
};
use warp_agent_core::runtime::{
    AskEvent, AskFailure, AskKind, AskOutcome, AskRecord, AskRequest, AskResolution, AskResolvedBy,
    AutoAllowClock, AutoAllowPolicy, RunEvent, RunPromptRequest, RunState, RuntimeEvent,
    RuntimePaths, RuntimeService, ServiceError,
};
use warp_agent_core::settings::AppSettings;

const WORKSPACE: &str = "fake-permissions";

fn workspace_capabilities() -> HarnessCapabilities {
    HarnessCapabilities::OPENCODE_V1
}

fn workspace_factory(config: HarnessConfig) -> Box<dyn Harness> {
    let mut fake = FakeHarness::new(WORKSPACE);
    if let Some(directory) = config.directory {
        fake = fake.scoped(directory);
    }
    Box::new(fake)
}

fn workspace_registry() -> (HarnessRegistry, HarnessId) {
    let mut registry = HarnessRegistry::new();
    registry
        .register(HarnessDescriptor {
            id: HarnessId::new(WORKSPACE),
            label: "Fake permissions workspace",
            default_executable: "fake",
            connection: ConnectionKind::Managed,
            scope: InstanceScope::Workspace,
            capabilities: workspace_capabilities(),
            launch: None,
            factory: Some(workspace_factory),
        })
        .expect("workspace descriptor registers");
    (registry, HarnessId::new(WORKSPACE))
}

fn workspace_dir(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "warp-agent-runtime-permissions-{}-{tag}",
        std::process::id()
    ))
}

fn summary(
    id: &str,
    title: &str,
    directory: &Path,
    parent: Option<&str>,
    running: bool,
) -> SessionSummary {
    SessionSummary {
        id: SessionId::new(id),
        title: title.into(),
        parent: parent.map(SessionId::new),
        directory: Some(directory.to_path_buf()),
        updated_ms: 10,
        created_ms: 5,
        running,
        origin: None,
    }
}

fn working_policy(enabled: bool) -> AutoAllowPolicy {
    AutoAllowPolicy {
        enabled,
        instant: false,
        default_min_seconds: 2,
        default_max_seconds: 5,
        away_min_seconds: 10,
        away_max_seconds: 20,
        workday_start_hour: 8,
        lunch_start_hour: 12,
        lunch_end_hour: 14,
        off_hours_start_hour: 18,
    }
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

fn scratch_paths() -> RuntimePaths {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "warp-agent-runtime-permissions-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    RuntimePaths::under(root)
}

fn service_with(policy: AutoAllowPolicy, clock: Arc<TestClock>) -> (RuntimeService, HarnessId) {
    let (registry, workspace) = workspace_registry();
    let clock: Arc<dyn AutoAllowClock> = clock;
    (
        RuntimeService::with_auto_allow_at(registry, scratch_paths(), policy, clock),
        workspace,
    )
}

struct FakeRecords {
    prompt_calls: Arc<Mutex<Vec<(SessionId, Prompt)>>>,
    permission_replies: Arc<Mutex<Vec<(SessionId, String, PermissionDecision)>>>,
    form_replies: Arc<Mutex<Vec<(SessionId, String, FormAnswer)>>>,
    interrupts: Arc<Mutex<Vec<SessionId>>>,
    deleted_sessions: Arc<Mutex<Vec<SessionId>>>,
}

impl FakeRecords {
    fn new(fake: &FakeHarness) -> Self {
        Self {
            prompt_calls: Arc::clone(&fake.prompt_calls),
            permission_replies: Arc::clone(&fake.permission_replies),
            form_replies: Arc::clone(&fake.form_replies),
            interrupts: Arc::clone(&fake.interrupts),
            deleted_sessions: Arc::clone(&fake.deleted_sessions),
        }
    }

    fn prompt_calls(&self) -> Vec<(SessionId, Prompt)> {
        self.prompt_calls.lock().expect("prompt calls").clone()
    }

    fn permission_replies(&self) -> Vec<(SessionId, String, PermissionDecision)> {
        self.permission_replies
            .lock()
            .expect("permission replies")
            .clone()
    }

    fn form_replies(&self) -> Vec<(SessionId, String, FormAnswer)> {
        self.form_replies.lock().expect("form replies").clone()
    }

    fn interrupts(&self) -> Vec<SessionId> {
        self.interrupts.lock().expect("interrupts").clone()
    }

    fn deleted_sessions(&self) -> Vec<SessionId> {
        self.deleted_sessions
            .lock()
            .expect("deleted sessions")
            .clone()
    }
}

struct ReleaseOnDrop(Option<Sender<()>>);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        if let Some(release) = self.0.take() {
            let _ = release.try_send(());
        }
    }
}

fn permission_ask(session: &str, id: &str) -> HarnessEvent {
    HarnessEvent::PermissionAsked {
        request: PermissionRequest {
            id: id.into(),
            session: SessionId::new(session),
            action: "bash".into(),
            resources: vec!["ls -la".into(), "pwd".into()],
            message: Some("run ls".into()),
            diff: Some("@@ -1 +1 @@".into()),
        },
    }
}

fn question_ask(session: &str, id: &str) -> HarnessEvent {
    HarnessEvent::QuestionAsked {
        request: FormRequest {
            id: id.into(),
            session: SessionId::new(session),
            title: "Choose".into(),
            fields: vec![
                FormField {
                    id: "choice".into(),
                    title: "Pick one".into(),
                    kind: FormFieldKind::Text,
                    required: true,
                    options: vec!["a".into(), "b".into()],
                },
                FormField {
                    id: "multi".into(),
                    title: "Pick many".into(),
                    kind: FormFieldKind::Multiselect,
                    required: false,
                    options: vec!["x".into(), "y".into()],
                },
            ],
        },
    }
}

fn sample_answer() -> FormAnswer {
    FormAnswer {
        values: BTreeMap::from([
            ("choice".to_string(), json!("a")),
            ("multi".to_string(), json!(["x", "y"])),
        ]),
    }
}

fn message(id: &str, session: &str, role: MessageRole) -> MessageSnapshot {
    MessageSnapshot {
        id: id.into(),
        session: SessionId::new(session),
        role,
        created_ms: 1,
        completed_ms: Some(2),
        provider: None,
        model: None,
        variant: None,
        error: None,
        tokens: None,
        cost_micros: None,
    }
}

fn text_part(id: &str, session: &str, message_id: &str, text: &str) -> PartSnapshot {
    PartSnapshot {
        id: id.into(),
        session: SessionId::new(session),
        message_id: message_id.into(),
        payload: PartPayload::Text(text.into()),
    }
}

async fn wait_until(mut condition: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if condition() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("condition reached within timeout");
}

async fn wait_pending_len(service: &RuntimeService, expected: usize) -> Vec<AskRecord> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let asks = service.pending_asks().await.expect("pending asks");
            if asks.len() == expected {
                return asks;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("pending ask count reached within timeout")
}

async fn wait_ask_countdown(
    service: &RuntimeService,
    id: &str,
    expected: Option<i64>,
) -> AskRecord {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let asks = service.pending_asks().await.expect("pending asks");
            if let Some(ask) = asks.iter().find(|ask| ask.id == id)
                && ask.auto_countdown == expected
            {
                return ask.clone();
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("ask countdown reached within timeout")
}

async fn wait_run_state(
    service: &RuntimeService,
    run: &str,
    state: RunState,
) -> warp_agent_core::runtime::RunRecord {
    let run = warp_agent_core::runtime::RunId::new(run);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let record = service.get_run(&run).await.expect("run query");
            if record.state == state {
                return record;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("run state reached within timeout")
}

fn drain_events(events: &Receiver<RuntimeEvent>) -> Vec<RuntimeEvent> {
    let mut drained = Vec::new();
    while let Ok(event) = events.try_recv() {
        drained.push(event);
    }
    drained
}

async fn next_event(events: &Receiver<RuntimeEvent>) -> RuntimeEvent {
    tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("runtime event within timeout")
        .expect("runtime event stream stays open")
}

async fn wait_for(
    events: &Receiver<RuntimeEvent>,
    mut predicate: impl FnMut(&RuntimeEvent) -> bool,
) -> RuntimeEvent {
    loop {
        let event = next_event(events).await;
        if predicate(&event) {
            return event;
        }
    }
}

async fn wait_resolved(events: &Receiver<RuntimeEvent>, id: &str) -> AskResolution {
    let event = wait_for(events, |event| {
        matches!(event, RuntimeEvent::Ask(AskEvent::Resolved(resolution)) if resolution.id == id)
    })
    .await;
    match event {
        RuntimeEvent::Ask(AskEvent::Resolved(resolution)) => resolution,
        other => panic!("expected Resolved ask, got {other:?}"),
    }
}

async fn wait_reply_failed(events: &Receiver<RuntimeEvent>, id: &str) -> AskFailure {
    let event = wait_for(events, |event| {
        matches!(event, RuntimeEvent::Ask(AskEvent::ReplyFailed(failure)) if failure.ask.id == id)
    })
    .await;
    match event {
        RuntimeEvent::Ask(AskEvent::ReplyFailed(failure)) => failure,
        other => panic!("expected ReplyFailed ask, got {other:?}"),
    }
}

fn send(sender: &Sender<HarnessEvent>, event: HarnessEvent) {
    sender.try_send(event).expect("harness event queued");
}

fn position<F>(events: &[RuntimeEvent], predicate: F) -> usize
where
    F: Fn(&RuntimeEvent) -> bool,
{
    events
        .iter()
        .position(predicate)
        .expect("expected event on the runtime stream")
}

#[tokio::test]
async fn policy_from_settings_matches_legacy_auto_allow_semantics() {
    let mut settings = AppSettings::default();
    let policy = AutoAllowPolicy::from_settings(&settings);
    assert!(policy.enabled, "auto_allow_always = None reads as enabled");
    assert!(!policy.instant);
    assert_eq!(policy.range_at(9), (1, 15));
    assert_eq!(policy.range_at(11), (1, 15));
    assert_eq!(policy.range_at(12), (60, 600), "lunch is away time");
    assert_eq!(policy.range_at(13), (60, 600));
    assert_eq!(policy.range_at(14), (1, 15));
    assert_eq!(policy.range_at(17), (1, 15));
    assert_eq!(policy.range_at(18), (60, 600), "off hours are away time");
    assert_eq!(policy.range_at(7), (60, 600), "before workday is away time");
    assert_eq!(policy.countdown_seconds(9, 3), Some(4));

    settings.auto_allow_always = Some(false);
    let disabled = AutoAllowPolicy::from_settings(&settings);
    assert!(!disabled.enabled);
    assert_eq!(disabled.countdown_seconds(9, 0), None);

    settings.auto_allow_always = Some(true);
    settings.auto_allow_instant = true;
    settings.auto_allow_default_min_seconds = 4;
    settings.auto_allow_default_max_seconds = 9;
    let instant = AutoAllowPolicy::from_settings(&settings);
    assert_eq!(instant.countdown_seconds(9, 99), Some(0));
    settings.auto_allow_instant = false;
    let custom = AutoAllowPolicy::from_settings(&settings);
    assert_eq!(custom.countdown_seconds(9, 99), Some(9));
}

#[tokio::test]
async fn instant_auto_allow_answers_always_on_the_next_tick() {
    let directory = workspace_dir("instant");
    let clock = Arc::new(TestClock::new(9, 0));
    let mut policy = working_policy(true);
    policy.instant = true;
    let (service, workspace) = service_with(policy, Arc::clone(&clock));
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-inst", "Instant chat", &directory, None, false));
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("session indexed");
    let events = service.subscribe();

    send(&sender, permission_ask("s-inst", "p-inst"));
    let pending = wait_pending_len(&service, 1).await;
    let ask = &pending[0];
    assert_eq!(ask.id, "p-inst");
    assert_eq!(ask.kind, AskKind::Permission);
    assert_eq!(ask.harness, workspace);
    assert_eq!(ask.directory, Some(directory.clone()));
    assert_eq!(ask.session, SessionId::new("s-inst"));
    assert_eq!(ask.owner_session, Some(SessionId::new("s-inst")));
    assert_eq!(ask.auto_countdown, Some(0), "instant mode arms countdown 0");
    match &ask.request {
        AskRequest::Permission(request) => {
            assert_eq!(request.action, "bash");
            assert_eq!(request.resources, vec!["ls -la", "pwd"]);
            assert_eq!(request.message.as_deref(), Some("run ls"));
            assert_eq!(request.diff.as_deref(), Some("@@ -1 +1 @@"));
        }
        other => panic!("expected permission request, got {other:?}"),
    }
    assert!(
        records.permission_replies().is_empty(),
        "instant mode answers on the next tick, not at ask time"
    );

    let tick = service.tick_auto_allow().await.expect("tick succeeds");
    assert_eq!(tick.resolved.len(), 1);
    assert!(tick.failed.is_empty());
    let resolution = &tick.resolved[0];
    assert_eq!(resolution.id, "p-inst");
    assert_eq!(
        resolution.outcome,
        AskOutcome::Permission(PermissionDecision::Always)
    );
    assert_eq!(resolution.resolved_by, AskResolvedBy::AutoAllow);
    assert!(resolution.auto_answered);
    assert_eq!(
        records.permission_replies(),
        vec![(
            SessionId::new("s-inst"),
            "p-inst".into(),
            PermissionDecision::Always
        )]
    );
    assert!(
        service
            .pending_asks()
            .await
            .expect("pending asks")
            .is_empty()
    );

    let drained = drain_events(&events);
    let harness_pos = position(&drained, |event| {
        matches!(
            event,
            RuntimeEvent::Harness {
                event: HarnessEvent::PermissionAsked { request },
                ..
            } if request.id == "p-inst"
        )
    });
    let asked_pos = position(
        &drained,
        |event| matches!(event, RuntimeEvent::Ask(AskEvent::Asked(ask)) if ask.id == "p-inst"),
    );
    let resolved_pos = position(
        &drained,
        |event| matches!(event, RuntimeEvent::Ask(AskEvent::Resolved(resolution)) if resolution.id == "p-inst"),
    );
    assert!(harness_pos < asked_pos && asked_pos < resolved_pos);
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn working_hours_countdown_decrements_and_due_tick_answers_always() {
    let directory = workspace_dir("working-countdown");
    let clock = Arc::new(TestClock::new(9, 2));
    let (service, workspace) = service_with(working_policy(true), Arc::clone(&clock));
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-work", "Working chat", &directory, None, false));
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("session indexed");
    let events = service.subscribe();

    send(&sender, permission_ask("s-work", "p-work"));
    let ask = wait_ask_countdown(&service, "p-work", Some(4)).await;
    assert_eq!(ask.auto_countdown, Some(4), "working range 2..=5 + roll 2");

    for remaining in [3_i64, 2, 1] {
        let tick = service.tick_auto_allow().await.expect("tick succeeds");
        assert!(tick.resolved.is_empty());
        assert!(tick.failed.is_empty());
        wait_ask_countdown(&service, "p-work", Some(remaining)).await;
    }
    let drained = drain_events(&events);
    assert!(drained.iter().any(|event| matches!(
        event,
        RuntimeEvent::Ask(AskEvent::Updated(ask))
            if ask.id == "p-work" && ask.auto_countdown == Some(3)
    )));
    assert!(records.permission_replies().is_empty());

    let tick = service.tick_auto_allow().await.expect("tick succeeds");
    assert_eq!(tick.resolved.len(), 1);
    assert_eq!(
        tick.resolved[0].outcome,
        AskOutcome::Permission(PermissionDecision::Always)
    );
    assert_eq!(
        records.permission_replies(),
        vec![(
            SessionId::new("s-work"),
            "p-work".into(),
            PermissionDecision::Always
        )]
    );
    assert!(
        service
            .pending_asks()
            .await
            .expect("pending asks")
            .is_empty()
    );
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn lunch_and_away_hours_use_the_away_range() {
    let directory = workspace_dir("hours");
    let clock = Arc::new(TestClock::new(9, 1));
    let (service, workspace) = service_with(working_policy(true), Arc::clone(&clock));
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-hours", "Hours chat", &directory, None, false));
    let sender = fake.event_sender();
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("session indexed");

    for (hour, expected) in [(9, 3), (12, 11), (15, 3), (18, 11), (3, 11)] {
        clock.set_hour(hour);
        let id = format!("p-hour-{hour}");
        send(&sender, permission_ask("s-hours", &id));
        wait_ask_countdown(&service, &id, Some(expected)).await;
    }
    assert_eq!(service.pending_asks().await.expect("pending asks").len(), 5);
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn auto_allow_off_parks_asks_and_live_disable_clears_a_countdown() {
    let directory = workspace_dir("off");
    let clock = Arc::new(TestClock::new(9, 0));
    let (service, workspace) = service_with(working_policy(true), Arc::clone(&clock));
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-off", "Off chat", &directory, None, false));
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("session indexed");
    let events = service.subscribe();

    send(&sender, permission_ask("s-off", "p-live"));
    wait_ask_countdown(&service, "p-live", Some(2)).await;
    service.set_auto_allow_policy(working_policy(false));
    assert!(!service.auto_allow_policy().enabled);
    wait_ask_countdown(&service, "p-live", None).await;
    let parked = wait_for(&events, |event| {
        matches!(
            event,
            RuntimeEvent::Ask(AskEvent::Updated(ask))
                if ask.id == "p-live" && ask.auto_countdown.is_none()
        )
    })
    .await;
    assert!(matches!(parked, RuntimeEvent::Ask(AskEvent::Updated(_))));

    send(&sender, permission_ask("s-off", "p-off"));
    send(&sender, question_ask("s-off", "q-off"));
    let pending = wait_pending_len(&service, 3).await;
    assert!(
        pending.iter().all(|ask| ask.auto_countdown.is_none()),
        "off means parked with no countdown: {pending:?}"
    );
    let tick = service.tick_auto_allow().await.expect("tick succeeds");
    assert!(tick.resolved.is_empty());
    assert!(tick.failed.is_empty());
    assert!(records.permission_replies().is_empty());
    assert!(records.form_replies().is_empty());
    assert_eq!(service.pending_asks().await.expect("pending asks").len(), 3);
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn questions_are_never_auto_answered_and_manual_form_answer_resolves() {
    let directory = workspace_dir("question");
    let clock = Arc::new(TestClock::new(9, 0));
    let mut policy = working_policy(true);
    policy.instant = true;
    let (service, workspace) = service_with(policy, Arc::clone(&clock));
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-q", "Question chat", &directory, None, false));
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("session indexed");
    let events = service.subscribe();

    send(&sender, question_ask("s-q", "q-never"));
    let pending = wait_pending_len(&service, 1).await;
    let ask = &pending[0];
    assert_eq!(ask.kind, AskKind::Question);
    assert_eq!(ask.auto_countdown, None, "questions are never auto-armed");
    match &ask.request {
        AskRequest::Question(request) => {
            assert_eq!(request.title, "Choose");
            assert_eq!(request.fields.len(), 2);
            assert_eq!(request.fields[0].id, "choice");
            assert_eq!(request.fields[1].kind, FormFieldKind::Multiselect);
        }
        other => panic!("expected question request, got {other:?}"),
    }
    for _ in 0..3 {
        let tick = service.tick_auto_allow().await.expect("tick succeeds");
        assert!(tick.resolved.is_empty());
        assert!(tick.failed.is_empty());
    }
    assert!(
        records.form_replies().is_empty(),
        "tick never answers a question"
    );
    assert_eq!(service.pending_asks().await.expect("pending asks").len(), 1);

    let answer = sample_answer();
    let resolution = service
        .reply_question("q-never", answer.clone())
        .await
        .expect("manual form answer succeeds");
    assert_eq!(resolution.id, "q-never");
    assert_eq!(resolution.resolved_by, AskResolvedBy::Runtime);
    assert!(!resolution.auto_answered);
    match &resolution.outcome {
        AskOutcome::Question {
            answer: Some(recorded),
            summary,
        } => {
            assert_eq!(recorded, &answer);
            let summary = summary.as_deref().expect("answer summary");
            assert!(summary.contains("choice") && summary.contains("multi"));
        }
        other => panic!("expected question outcome, got {other:?}"),
    }
    assert!(
        service
            .pending_asks()
            .await
            .expect("pending asks")
            .is_empty()
    );
    assert_eq!(
        records.form_replies(),
        vec![(SessionId::new("s-q"), "q-never".into(), answer)]
    );
    let drained = drain_events(&events);
    let asked_pos = position(
        &drained,
        |event| matches!(event, RuntimeEvent::Ask(AskEvent::Asked(ask)) if ask.id == "q-never"),
    );
    let resolved_pos = position(
        &drained,
        |event| matches!(event, RuntimeEvent::Ask(AskEvent::Resolved(resolution)) if resolution.id == "q-never"),
    );
    assert!(asked_pos < resolved_pos);
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn manual_permission_replies_record_their_decision_and_clear_countdowns() {
    let directory = workspace_dir("manual-permissions");
    let clock = Arc::new(TestClock::new(9, 0));
    let (service, workspace) = service_with(working_policy(true), Arc::clone(&clock));
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-man", "Manual chat", &directory, None, false));
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("session indexed");
    let events = service.subscribe();

    for id in ["p-once", "p-always", "p-reject"] {
        send(&sender, permission_ask("s-man", id));
    }
    let pending = wait_pending_len(&service, 3).await;
    assert!(
        pending.iter().all(|ask| ask.auto_countdown == Some(2)),
        "enabled asks arm a countdown before a manual reply: {pending:?}"
    );
    let decisions = [
        ("p-once", PermissionDecision::Once),
        ("p-always", PermissionDecision::Always),
        ("p-reject", PermissionDecision::Reject),
    ];
    for (id, decision) in decisions {
        let resolution = service
            .reply_permission(id, decision)
            .await
            .expect("manual permission reply succeeds");
        assert_eq!(resolution.id, id);
        assert_eq!(resolution.outcome, AskOutcome::Permission(decision));
        assert_eq!(resolution.resolved_by, AskResolvedBy::Runtime);
        assert!(!resolution.auto_answered);
        assert!(
            service
                .pending_asks()
                .await
                .expect("pending asks")
                .iter()
                .all(|ask| ask.id != id),
            "resolved ask leaves pending state"
        );
    }
    assert!(
        service
            .pending_asks()
            .await
            .expect("pending asks")
            .is_empty()
    );
    let replies = records.permission_replies();
    assert_eq!(replies.len(), 3);
    for (id, decision) in decisions {
        assert!(replies.iter().any(|(session, request, recorded)| {
            session == &SessionId::new("s-man") && request == id && *recorded == decision
        }));
    }
    let tick = service.tick_auto_allow().await.expect("tick succeeds");
    assert!(tick.resolved.is_empty());
    assert_eq!(
        records.permission_replies().len(),
        3,
        "manual replies removed countdowns; no automatic second answer"
    );
    let resolved_count = drain_events(&events)
        .into_iter()
        .filter(|event| matches!(event, RuntimeEvent::Ask(AskEvent::Resolved(_))))
        .count();
    assert_eq!(resolved_count, 3);
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn a_failed_reply_parks_the_ask_and_unknown_or_wrong_kind_asks_are_typed() {
    let directory = workspace_dir("reply-failure");
    let clock = Arc::new(TestClock::new(9, 0));
    let (service, workspace) = service_with(working_policy(true), Arc::clone(&clock));
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-fail", "Failure chat", &directory, None, false))
        .failing_permission_reply(HarnessError::Unavailable("permission refused".into()))
        .failing_form_reply(HarnessError::Unavailable("form refused".into()));
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("session indexed");
    let events = service.subscribe();

    send(&sender, permission_ask("s-fail", "p-fail"));
    send(&sender, question_ask("s-fail", "q-fail"));
    wait_pending_len(&service, 2).await;

    let error = service
        .reply_permission("p-fail", PermissionDecision::Once)
        .await
        .expect_err("adapter permission failure is typed");
    assert!(error.to_string().starts_with("unavailable:"), "{error}");
    assert!(error.to_string().contains("permission refused"), "{error}");
    let failure = wait_reply_failed(&events, "p-fail").await;
    assert!(!failure.auto_attempt);
    assert!(
        failure.ask.auto_countdown.is_none(),
        "failed reply clears the countdown and parks the ask"
    );
    let parked = wait_ask_countdown(&service, "p-fail", None).await;
    assert_eq!(parked.id, "p-fail");
    assert_eq!(records.permission_replies().len(), 1, "attempt recorded");

    let error = service
        .reply_question("q-fail", sample_answer())
        .await
        .expect_err("adapter form failure is typed");
    assert!(error.to_string().starts_with("unavailable:"), "{error}");
    assert!(error.to_string().contains("form refused"), "{error}");
    let failure = wait_reply_failed(&events, "q-fail").await;
    assert!(!failure.auto_attempt);
    assert_eq!(records.form_replies().len(), 1, "form attempt recorded");
    assert_eq!(service.pending_asks().await.expect("pending asks").len(), 2);

    let tick = service.tick_auto_allow().await.expect("tick succeeds");
    assert!(tick.resolved.is_empty());
    assert!(tick.failed.is_empty());
    assert_eq!(
        records.permission_replies().len(),
        1,
        "parked permission is not auto-retried"
    );

    let error = service
        .reply_permission("missing-ask", PermissionDecision::Once)
        .await
        .expect_err("unknown ask is typed");
    assert!(matches!(error, ServiceError::UnknownAsk(_)));
    assert!(error.to_string().starts_with("unknown:"), "{error}");
    let error = service
        .reply_permission("q-fail", PermissionDecision::Once)
        .await
        .expect_err("wrong ask kind is refused");
    assert!(error.to_string().starts_with("invalid:"), "{error}");
    let error = service
        .reply_question("p-fail", sample_answer())
        .await
        .expect_err("wrong ask kind is refused");
    assert!(error.to_string().starts_with("invalid:"), "{error}");
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn subagent_asks_use_the_root_owner_for_auto_allow() {
    let directory = workspace_dir("subagent");
    let clock = Arc::new(TestClock::new(9, 0));
    let (service, workspace) = service_with(working_policy(true), Arc::clone(&clock));
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-root", "Root chat", &directory, None, false))
        .seed_session(summary(
            "s-child",
            "Child chat",
            &directory,
            Some("s-root"),
            false,
        ))
        .seed_session(summary(
            "s-orphan",
            "Orphan chat",
            &directory,
            Some("missing-root"),
            false,
        ));
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("sessions indexed");

    send(&sender, permission_ask("s-child", "p-child"));
    let ask = wait_ask_countdown(&service, "p-child", Some(2)).await;
    assert_eq!(ask.owner_session, Some(SessionId::new("s-root")));
    let tick = service.tick_auto_allow().await.expect("tick succeeds");
    assert!(tick.resolved.is_empty(), "countdown 2 is not due yet");
    let tick = service.tick_auto_allow().await.expect("tick succeeds");
    assert_eq!(tick.resolved.len(), 1);
    assert_eq!(
        tick.resolved[0].outcome,
        AskOutcome::Permission(PermissionDecision::Always)
    );
    assert_eq!(
        records.permission_replies(),
        vec![(
            SessionId::new("s-child"),
            "p-child".into(),
            PermissionDecision::Always
        )],
        "auto-allow applies to the subagent ask because its root owner is hosted"
    );

    send(&sender, permission_ask("s-orphan", "p-orphan"));
    let orphan = wait_ask_countdown(&service, "p-orphan", None).await;
    assert_eq!(orphan.owner_session, Some(SessionId::new("missing-root")));
    let tick = service.tick_auto_allow().await.expect("tick succeeds");
    assert!(tick.resolved.is_empty());
    assert_eq!(
        records.permission_replies().len(),
        1,
        "an unhosted root owner parks the ask"
    );
    assert_eq!(service.pending_asks().await.expect("pending asks").len(), 1);
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn replies_from_elsewhere_resolve_pending_asks_and_remove_countdowns() {
    let directory = workspace_dir("replied-elsewhere");
    let clock = Arc::new(TestClock::new(9, 0));
    let (service, workspace) = service_with(working_policy(true), Arc::clone(&clock));
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-else", "Else chat", &directory, None, false));
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("session indexed");
    let events = service.subscribe();

    send(&sender, permission_ask("s-else", "p-else"));
    send(&sender, question_ask("s-else", "q-else"));
    wait_pending_len(&service, 2).await;
    send(
        &sender,
        HarnessEvent::PermissionReplied {
            session: Some(SessionId::new("s-else")),
            request: "p-else".into(),
            decision: PermissionDecision::Reject,
        },
    );
    send(
        &sender,
        HarnessEvent::QuestionResolved {
            session: Some(SessionId::new("s-else")),
            request: "q-else".into(),
            summary: Some("answered elsewhere".into()),
        },
    );
    let permission = wait_resolved(&events, "p-else").await;
    assert_eq!(
        permission.outcome,
        AskOutcome::Permission(PermissionDecision::Reject)
    );
    assert_eq!(permission.resolved_by, AskResolvedBy::Harness);
    assert!(!permission.auto_answered);
    let question = wait_resolved(&events, "q-else").await;
    assert_eq!(
        question.outcome,
        AskOutcome::Question {
            answer: None,
            summary: Some("answered elsewhere".into()),
        }
    );
    assert_eq!(question.resolved_by, AskResolvedBy::Harness);
    assert!(
        service
            .pending_asks()
            .await
            .expect("pending asks")
            .is_empty()
    );
    let tick = service.tick_auto_allow().await.expect("tick succeeds");
    assert!(tick.resolved.is_empty());
    assert!(records.permission_replies().is_empty());
    assert!(records.form_replies().is_empty());
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn a_run_waits_for_asks_until_resolved_and_idle_completes() {
    let directory = workspace_dir("waiting-run");
    let clock = Arc::new(TestClock::new(9, 0));
    let (service, workspace) = service_with(working_policy(true), Arc::clone(&clock));
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-run", "Waiting chat", &directory, None, false));
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    let events = service.subscribe();

    let submitted = service
        .submit_prompt(RunPromptRequest::new(
            workspace.clone(),
            Some(directory.clone()),
            Prompt {
                text: "do work".into(),
                choice: ModelChoice::default(),
                ..Prompt::default()
            },
        ))
        .await
        .expect("run accepted");
    wait_until(|| records.prompt_calls().len() == 1).await;

    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-run"),
            state: SessionState::Busy,
        },
    );
    send(
        &sender,
        HarnessEvent::MessageSnapshot {
            message: message("msg-a", "s-run", MessageRole::Assistant),
        },
    );
    send(
        &sender,
        HarnessEvent::PartSnapshot {
            part: text_part("part-a", "s-run", "msg-a", "final answer"),
        },
    );
    send(&sender, permission_ask("s-run", "p-run"));
    send(&sender, question_ask("s-run", "q-run"));
    wait_pending_len(&service, 2).await;
    wait_run_state(&service, submitted.id.as_str(), RunState::Waiting).await;

    let drained = drain_events(&events);
    let harness_ask_pos = position(&drained, |event| {
        matches!(
            event,
            RuntimeEvent::Harness {
                event: HarnessEvent::PermissionAsked { request },
                ..
            } if request.id == "p-run"
        )
    });
    let asked_pos = position(
        &drained,
        |event| matches!(event, RuntimeEvent::Ask(AskEvent::Asked(ask)) if ask.id == "p-run"),
    );
    let waiting_pos = position(&drained, |event| {
        matches!(
            event,
            RuntimeEvent::Run(RunEvent::Updated(record))
                if record.id == submitted.id && record.state == RunState::Waiting
        )
    });
    assert!(harness_ask_pos < asked_pos && asked_pos < waiting_pos);

    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-run"),
            state: SessionState::Idle,
        },
    );
    wait_for(&events, |event| {
        matches!(
            event,
            RuntimeEvent::Harness {
                event: HarnessEvent::SessionStatus {
                    state: SessionState::Idle,
                    ..
                },
                ..
            }
        )
    })
    .await;
    let still_waiting = service.get_run(&submitted.id).await.expect("run query");
    assert_eq!(
        still_waiting.state,
        RunState::Waiting,
        "Idle does not complete a run with pending asks"
    );
    assert_eq!(still_waiting.result, None);

    let permission = service
        .reply_permission("p-run", PermissionDecision::Once)
        .await
        .expect("manual permission reply");
    assert_eq!(permission.resolved_by, AskResolvedBy::Runtime);
    let after_permission = service.get_run(&submitted.id).await.expect("run query");
    assert_eq!(
        after_permission.state,
        RunState::Waiting,
        "the question still holds the run in Waiting"
    );
    assert_eq!(service.pending_asks().await.expect("pending asks").len(), 1);

    service
        .reply_question("q-run", sample_answer())
        .await
        .expect("manual question reply");
    let completed = tokio::time::timeout(Duration::from_secs(2), service.wait_run(&submitted.id))
        .await
        .expect("resolving the last ask resumes and completes the run")
        .expect("run record");
    assert_eq!(completed.state, RunState::Completed);
    assert_eq!(completed.result.as_deref(), Some("final answer"));
    assert!(
        service
            .pending_asks()
            .await
            .expect("pending asks")
            .is_empty()
    );
    assert_eq!(
        records.permission_replies(),
        vec![(
            SessionId::new("s-run"),
            "p-run".into(),
            PermissionDecision::Once
        )]
    );
    assert_eq!(records.form_replies().len(), 1);
    let tick = service.tick_auto_allow().await.expect("tick succeeds");
    assert!(
        tick.resolved.is_empty(),
        "manual replies removed the countdown"
    );
    let drained = drain_events(&events);
    let resolved_pos = position(&drained, |event| {
        matches!(
            event,
            RuntimeEvent::Ask(AskEvent::Resolved(resolution)) if resolution.id == "q-run"
        )
    });
    let completed_pos = position(&drained, |event| {
        matches!(
            event,
            RuntimeEvent::Run(RunEvent::Updated(record))
                if record.id == submitted.id && record.state == RunState::Completed
        )
    });
    assert!(resolved_pos < completed_pos);
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn a_waiter_works_without_a_subscriber_and_auto_allow_resumes_it() {
    let directory = workspace_dir("no-subscriber");
    let clock = Arc::new(TestClock::new(9, 0));
    let mut policy = working_policy(true);
    policy.instant = true;
    let (service, workspace) = service_with(policy, Arc::clone(&clock));
    let script = vec![
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-auto"),
            state: SessionState::Busy,
        },
        HarnessEvent::MessageSnapshot {
            message: message("msg-auto", "s-auto", MessageRole::Assistant),
        },
        HarnessEvent::PartSnapshot {
            part: text_part("part-auto", "s-auto", "msg-auto", "auto answer"),
        },
        permission_ask("s-auto", "p-auto"),
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-auto"),
            state: SessionState::Idle,
        },
    ];
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-auto", "Auto chat", &directory, None, false))
        .scripted(script);
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");

    let submitted = service
        .submit_prompt(RunPromptRequest::new(
            workspace.clone(),
            Some(directory.clone()),
            Prompt {
                text: "auto work".into(),
                choice: ModelChoice::default(),
                ..Prompt::default()
            },
        ))
        .await
        .expect("run accepted");
    wait_pending_len(&service, 1).await;
    wait_run_state(&service, submitted.id.as_str(), RunState::Waiting).await;
    assert!(
        !service
            .get_run(&submitted.id)
            .await
            .expect("run")
            .is_terminal(),
        "the pending permission holds the run"
    );
    let tick = service.tick_auto_allow().await.expect("tick succeeds");
    assert_eq!(tick.resolved.len(), 1);
    assert_eq!(
        tick.resolved[0].outcome,
        AskOutcome::Permission(PermissionDecision::Always)
    );
    let completed = tokio::time::timeout(Duration::from_secs(2), service.wait_run(&submitted.id))
        .await
        .expect("auto-allow resumes the headless run")
        .expect("run record");
    assert_eq!(completed.state, RunState::Completed);
    assert_eq!(completed.result.as_deref(), Some("auto answer"));
    assert_eq!(
        records.permission_replies(),
        vec![(
            SessionId::new("s-auto"),
            "p-auto".into(),
            PermissionDecision::Always
        )]
    );

    send(&sender, question_ask("s-auto", "q-nosub"));
    wait_pending_len(&service, 1).await;
    let resolution = service
        .reply_question("q-nosub", sample_answer())
        .await
        .expect("question reply works without any subscriber");
    assert_eq!(resolution.resolved_by, AskResolvedBy::Runtime);
    assert!(
        service
            .pending_asks()
            .await
            .expect("pending asks")
            .is_empty()
    );
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn a_gated_reply_blocks_duplicates_and_auto_ticks_until_it_finishes() {
    let directory = workspace_dir("reply-gate");
    let clock = Arc::new(TestClock::new(9, 0));
    let (service, workspace) = service_with(working_policy(true), Arc::clone(&clock));
    let (entered_tx, entered_rx) = async_channel::bounded(1);
    let (release_tx, release_rx) = async_channel::bounded(1);
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-gate", "Gate chat", &directory, None, false))
        .with_reply_gate(FakeReplyGate {
            entered: entered_tx,
            release: release_rx,
        });
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("session indexed");
    let release_guard = ReleaseOnDrop(Some(release_tx));

    send(&sender, permission_ask("s-gate", "p-gate"));
    wait_pending_len(&service, 1).await;
    let reply_service = service.clone();
    let reply_task = tokio::spawn(async move {
        reply_service
            .reply_permission("p-gate", PermissionDecision::Once)
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), entered_rx.recv())
        .await
        .expect("reply reaches the gate")
        .expect("gate sends");
    let in_flight = wait_ask_countdown(&service, "p-gate", None).await;
    assert_eq!(in_flight.id, "p-gate");
    let duplicate = service
        .reply_permission("p-gate", PermissionDecision::Always)
        .await
        .expect_err("a second reply while one is in flight is refused");
    assert!(duplicate.to_string().starts_with("invalid:"), "{duplicate}");
    let tick = service.tick_auto_allow().await.expect("tick succeeds");
    assert!(tick.resolved.is_empty());
    assert!(tick.failed.is_empty());
    assert_eq!(service.pending_asks().await.expect("pending asks").len(), 1);

    let _ = release_guard
        .0
        .as_ref()
        .expect("release channel")
        .try_send(());
    let resolution = reply_task
        .await
        .expect("reply task joins")
        .expect("gated reply succeeds");
    assert_eq!(
        resolution.outcome,
        AskOutcome::Permission(PermissionDecision::Once)
    );
    assert!(
        service
            .pending_asks()
            .await
            .expect("pending asks")
            .is_empty(),
        "success removes the pending ask"
    );
    assert_eq!(
        records.permission_replies(),
        vec![(
            SessionId::new("s-gate"),
            "p-gate".into(),
            PermissionDecision::Once
        )]
    );
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn an_auto_allow_reply_failure_parks_the_ask_and_is_reported() {
    let directory = workspace_dir("auto-failure");
    let clock = Arc::new(TestClock::new(9, 0));
    let mut policy = working_policy(true);
    policy.instant = true;
    let (service, workspace) = service_with(policy, Arc::clone(&clock));
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary(
            "s-autofail",
            "Auto failure",
            &directory,
            None,
            false,
        ))
        .failing_permission_reply(HarnessError::Unavailable("auto refused".into()));
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("session indexed");
    let events = service.subscribe();

    send(&sender, permission_ask("s-autofail", "p-autofail"));
    wait_ask_countdown(&service, "p-autofail", Some(0)).await;
    let tick = service.tick_auto_allow().await.expect("tick succeeds");
    assert!(tick.resolved.is_empty());
    assert_eq!(tick.failed.len(), 1);
    let failure = &tick.failed[0];
    assert_eq!(failure.ask.id, "p-autofail");
    assert!(failure.auto_attempt);
    assert!(
        failure.error.starts_with("unavailable:"),
        "{}",
        failure.error
    );
    assert!(failure.error.contains("auto refused"), "{}", failure.error);
    assert!(failure.ask.auto_countdown.is_none());
    let parked = wait_ask_countdown(&service, "p-autofail", None).await;
    assert_eq!(parked.id, "p-autofail");
    assert_eq!(records.permission_replies().len(), 1);
    let event = wait_for(&events, |event| {
        matches!(
            event,
            RuntimeEvent::Ask(AskEvent::ReplyFailed(failure))
                if failure.ask.id == "p-autofail" && failure.auto_attempt
        )
    })
    .await;
    assert!(matches!(event, RuntimeEvent::Ask(AskEvent::ReplyFailed(_))));
    let tick = service.tick_auto_allow().await.expect("tick succeeds");
    assert!(tick.resolved.is_empty());
    assert!(tick.failed.is_empty());
    assert_eq!(
        records.permission_replies().len(),
        1,
        "the failed auto reply is parked, not retried"
    );
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn a_run_resumes_after_ask_resolution_before_idle() {
    let directory = workspace_dir("resume-before-idle");
    let clock = Arc::new(TestClock::new(9, 0));
    let mut policy = working_policy(true);
    policy.instant = true;
    let (service, workspace) = service_with(policy, Arc::clone(&clock));
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-resume", "Resume chat", &directory, None, false));
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");

    let submitted = service
        .submit_prompt(RunPromptRequest::new(
            workspace.clone(),
            Some(directory.clone()),
            Prompt {
                text: "resume work".into(),
                choice: ModelChoice::default(),
                ..Prompt::default()
            },
        ))
        .await
        .expect("run accepted");
    wait_until(|| records.prompt_calls().len() == 1).await;
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-resume"),
            state: SessionState::Busy,
        },
    );
    send(
        &sender,
        HarnessEvent::MessageSnapshot {
            message: message("msg-resume", "s-resume", MessageRole::Assistant),
        },
    );
    send(
        &sender,
        HarnessEvent::PartSnapshot {
            part: text_part("part-resume", "s-resume", "msg-resume", "resumed answer"),
        },
    );
    send(&sender, permission_ask("s-resume", "p-resume"));
    wait_pending_len(&service, 1).await;
    wait_run_state(&service, submitted.id.as_str(), RunState::Waiting).await;

    let tick = service.tick_auto_allow().await.expect("tick succeeds");
    assert_eq!(tick.resolved.len(), 1);
    let after_tick = service.get_run(&submitted.id).await.expect("run query");
    assert_eq!(
        after_tick.state,
        RunState::Running,
        "resolution with no Idle yet resumes observation"
    );
    assert_eq!(after_tick.result, None);
    assert_eq!(
        records.permission_replies(),
        vec![(
            SessionId::new("s-resume"),
            "p-resume".into(),
            PermissionDecision::Always
        )]
    );

    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-resume"),
            state: SessionState::Idle,
        },
    );
    let completed = tokio::time::timeout(Duration::from_secs(2), service.wait_run(&submitted.id))
        .await
        .expect("the later idle completes the resumed turn")
        .expect("run record");
    assert_eq!(completed.state, RunState::Completed);
    assert_eq!(completed.result.as_deref(), Some("resumed answer"));
    assert!(
        service
            .pending_asks()
            .await
            .expect("pending asks")
            .is_empty()
    );
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn stopping_a_harness_withdraws_its_pending_asks() {
    let directory = workspace_dir("stop-withdraws");
    let clock = Arc::new(TestClock::new(9, 0));
    let (service, workspace) = service_with(working_policy(true), Arc::clone(&clock));
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-stop-asks", "Stop asks", &directory, None, false));
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("session indexed");
    let events = service.subscribe();

    send(&sender, permission_ask("s-stop-asks", "p-stop-ask"));
    send(&sender, question_ask("s-stop-asks", "q-stop-ask"));
    wait_pending_len(&service, 2).await;
    service
        .stop_harness(&workspace, Some(&directory))
        .await
        .expect("stop succeeds");

    let permission = wait_resolved(&events, "p-stop-ask").await;
    assert_eq!(permission.outcome, AskOutcome::Withdrawn);
    assert_eq!(permission.resolved_by, AskResolvedBy::Runtime);
    assert!(!permission.auto_answered);
    let question = wait_resolved(&events, "q-stop-ask").await;
    assert_eq!(question.outcome, AskOutcome::Withdrawn);
    assert!(
        service
            .pending_asks()
            .await
            .expect("pending asks")
            .is_empty(),
        "stopping the harness withdraws asks nobody can answer"
    );
    assert!(records.permission_replies().is_empty());
    assert!(records.form_replies().is_empty());
    let tick = service.tick_auto_allow().await.expect("tick succeeds");
    assert!(tick.resolved.is_empty());
    assert!(tick.failed.is_empty());
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn cancel_while_waiting_before_idle_settles_after_idle() {
    let directory = workspace_dir("cancel-waiting-before-idle");
    let clock = Arc::new(TestClock::new(9, 0));
    let (service, workspace) = service_with(working_policy(true), Arc::clone(&clock));
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary(
            "s-wait-before",
            "Wait before",
            &directory,
            None,
            false,
        ));
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");

    let submitted = service
        .submit_prompt(RunPromptRequest::new(
            workspace.clone(),
            Some(directory.clone()),
            Prompt {
                text: "wait".into(),
                choice: ModelChoice::default(),
                ..Prompt::default()
            },
        ))
        .await
        .expect("run accepted");
    wait_until(|| records.prompt_calls().len() == 1).await;
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-wait-before"),
            state: SessionState::Busy,
        },
    );
    send(
        &sender,
        HarnessEvent::MessageSnapshot {
            message: message("msg-wb", "s-wait-before", MessageRole::Assistant),
        },
    );
    send(
        &sender,
        HarnessEvent::PartSnapshot {
            part: text_part("p-wb", "s-wait-before", "msg-wb", "before idle"),
        },
    );
    send(&sender, permission_ask("s-wait-before", "p-wait-before"));
    wait_pending_len(&service, 1).await;
    wait_run_state(&service, submitted.id.as_str(), RunState::Waiting).await;

    let latch = service
        .cancel_run(&submitted.id)
        .await
        .expect("cancel latches while waiting");
    assert!(
        !latch.state.is_terminal(),
        "no Idle has arrived yet, so the cancelled run still waits for the turn to stop"
    );
    wait_until(|| !records.interrupts().is_empty()).await;
    assert!(
        !service
            .get_run(&submitted.id)
            .await
            .expect("run")
            .is_terminal()
    );

    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-wait-before"),
            state: SessionState::Idle,
        },
    );
    let cancelled = tokio::time::timeout(Duration::from_secs(2), service.wait_run(&submitted.id))
        .await
        .expect("Idle settles the cancelled waiting run")
        .expect("run record");
    assert_eq!(cancelled.state, RunState::Cancelled);
    assert_eq!(cancelled.result, None);
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn cancel_while_waiting_after_idle_settles_cancelled_with_background_retirement() {
    let directory = workspace_dir("cancel-waiting-after-idle");
    let clock = Arc::new(TestClock::new(9, 0));
    let (service, workspace) = service_with(working_policy(true), Arc::clone(&clock));
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary(
            "s-wait-after",
            "Wait after",
            &directory,
            None,
            false,
        ));
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    let events = service.subscribe();

    let submitted = service
        .submit_prompt(
            RunPromptRequest::new(
                workspace.clone(),
                Some(directory.clone()),
                Prompt {
                    text: "wait".into(),
                    choice: ModelChoice::default(),
                    ..Prompt::default()
                },
            )
            .with_background(true),
        )
        .await
        .expect("background run accepted");
    wait_until(|| records.prompt_calls().len() == 1).await;
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-wait-after"),
            state: SessionState::Busy,
        },
    );
    send(
        &sender,
        HarnessEvent::MessageSnapshot {
            message: message("msg-wa", "s-wait-after", MessageRole::Assistant),
        },
    );
    send(
        &sender,
        HarnessEvent::PartSnapshot {
            part: text_part("p-wa", "s-wait-after", "msg-wa", "after idle"),
        },
    );
    send(&sender, permission_ask("s-wait-after", "p-wait-after"));
    wait_pending_len(&service, 1).await;
    wait_run_state(&service, submitted.id.as_str(), RunState::Waiting).await;
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-wait-after"),
            state: SessionState::Idle,
        },
    );
    wait_for(&events, |event| {
        matches!(
            event,
            RuntimeEvent::Harness {
                event: HarnessEvent::SessionStatus {
                    state: SessionState::Idle,
                    ..
                },
                ..
            }
        )
    })
    .await;
    let idle_seen = service.get_run(&submitted.id).await.expect("run");
    assert_eq!(idle_seen.state, RunState::Waiting);
    assert_eq!(idle_seen.result, None);

    let cancelled = tokio::time::timeout(Duration::from_secs(2), service.cancel_run(&submitted.id))
        .await
        .expect("cancel after Idle reconciles the waiting run")
        .expect("cancel succeeds");
    assert_eq!(cancelled.state, RunState::Cancelled);
    assert_eq!(cancelled.result, None);
    assert_eq!(cancelled.session, Some(SessionId::new("s-wait-after")));
    assert_eq!(
        records.deleted_sessions(),
        vec![SessionId::new("s-wait-after")],
        "background retirement is still applied when cancel settles the waiting run"
    );
    assert!(
        matches!(
            service
                .get_session(&workspace, &SessionId::new("s-wait-after"))
                .await,
            Err(ServiceError::UnknownSession { .. })
        ),
        "the cancelled background session is retired"
    );
    assert!(
        service
            .pending_asks()
            .await
            .expect("pending asks")
            .is_empty(),
        "retiring the background session withdraws its ask"
    );
    let terminal = service.wait_run(&submitted.id).await.expect("run record");
    assert_eq!(terminal, cancelled);
    assert!(
        records
            .interrupts()
            .contains(&SessionId::new("s-wait-after"))
    );
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn live_reenable_does_not_arm_parked_asks_but_new_asks_arm() {
    let directory = workspace_dir("reenable");
    let clock = Arc::new(TestClock::new(9, 0));
    let (service, workspace) = service_with(working_policy(true), Arc::clone(&clock));
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-reenable", "Reenable", &directory, None, false));
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("session indexed");

    send(&sender, permission_ask("s-reenable", "p-parked"));
    wait_ask_countdown(&service, "p-parked", Some(2)).await;
    service.set_auto_allow_policy(working_policy(false));
    wait_ask_countdown(&service, "p-parked", None).await;
    service.set_auto_allow_policy(working_policy(true));
    let still_parked = wait_ask_countdown(&service, "p-parked", None).await;
    assert_eq!(
        still_parked.auto_countdown, None,
        "enabling again does not retroactively arm a parked ask"
    );
    let tick = service.tick_auto_allow().await.expect("tick succeeds");
    assert!(tick.resolved.is_empty());
    assert!(tick.failed.is_empty());
    assert_eq!(service.pending_asks().await.expect("pending asks").len(), 1);

    send(&sender, permission_ask("s-reenable", "p-new"));
    wait_ask_countdown(&service, "p-new", Some(2)).await;
    let tick = service.tick_auto_allow().await.expect("tick succeeds");
    assert!(tick.resolved.is_empty());
    let tick = service.tick_auto_allow().await.expect("tick succeeds");
    assert_eq!(tick.resolved.len(), 1);
    assert_eq!(tick.resolved[0].id, "p-new");
    assert_eq!(
        records.permission_replies(),
        vec![(
            SessionId::new("s-reenable"),
            "p-new".into(),
            PermissionDecision::Always
        )]
    );
    let pending = service.pending_asks().await.expect("pending asks");
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].id, "p-parked");
    assert_eq!(pending[0].auto_countdown, None);
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn shutdown_withdraws_pending_asks() {
    let directory = workspace_dir("shutdown-withdraws");
    let clock = Arc::new(TestClock::new(9, 0));
    let (service, workspace) = service_with(working_policy(true), Arc::clone(&clock));
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary(
            "s-shutdown-asks",
            "Shutdown asks",
            &directory,
            None,
            false,
        ));
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("session indexed");
    let events = service.subscribe();

    send(&sender, permission_ask("s-shutdown-asks", "p-shutdown-ask"));
    send(&sender, question_ask("s-shutdown-asks", "q-shutdown-ask"));
    wait_pending_len(&service, 2).await;
    service.shutdown().await.expect("shutdown succeeds");

    let permission = wait_resolved(&events, "p-shutdown-ask").await;
    assert_eq!(permission.outcome, AskOutcome::Withdrawn);
    let question = wait_resolved(&events, "q-shutdown-ask").await;
    assert_eq!(question.outcome, AskOutcome::Withdrawn);
    assert!(
        service
            .pending_asks()
            .await
            .expect("pending asks")
            .is_empty()
    );
    assert!(records.permission_replies().is_empty());
    assert!(records.form_replies().is_empty());
    let tick = service.tick_auto_allow().await;
    assert!(matches!(tick, Err(ServiceError::Shutdown)));
}

#[tokio::test]
async fn clean_stop_preserves_cancel_requested_and_withdraws_a_late_ask() {
    let directory = workspace_dir("shutdown-cancel-asks");
    let paths = scratch_paths();
    let (registry, workspace) = workspace_registry();
    let clock: Arc<dyn AutoAllowClock> = Arc::new(TestClock::new(9, 0));
    let service =
        RuntimeService::with_auto_allow_at(registry, paths.clone(), working_policy(true), clock);
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary(
            "s-shutdown-cancel",
            "Clean stop cancel",
            &directory,
            None,
            false,
        ));
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("session indexed");
    let events = service.subscribe();
    let submitted = service
        .submit_prompt(RunPromptRequest::follow_up(
            workspace,
            Some(directory),
            SessionId::new("s-shutdown-cancel"),
            Prompt {
                text: "cancel then stop".into(),
                ..Prompt::default()
            },
        ))
        .await
        .expect("run accepted");
    wait_until(|| records.prompt_calls().len() == 1).await;
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-shutdown-cancel"),
            state: SessionState::Busy,
        },
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if service.get_run(&submitted.id).await.expect("run").accepted {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("run accepted within timeout");
    let cancelled = service.cancel_run(&submitted.id).await.expect("cancel");
    assert!(cancelled.cancel_requested);
    assert!(!cancelled.is_terminal());
    // A late ask arrives after the cancel intent was recorded; clean stop
    // must withdraw it while preserving cancel_requested and the run.
    send(
        &sender,
        permission_ask("s-shutdown-cancel", "p-clean-stop-cancel"),
    );
    wait_pending_len(&service, 1).await;
    service.shutdown().await.expect("clean shutdown");
    let resolved = wait_resolved(&events, "p-clean-stop-cancel").await;
    assert_eq!(resolved.outcome, AskOutcome::Withdrawn);
    assert!(
        service
            .pending_asks()
            .await
            .expect("pending asks")
            .is_empty()
    );
    let preserved = service.get_run(&submitted.id).await.expect("run");
    assert!(
        preserved.cancel_requested,
        "clean stop preserves the pending cancel intent"
    );
    assert!(!preserved.is_terminal());
    let durable = std::fs::read_to_string(
        paths
            .runs_dir
            .join(format!("{}.json", submitted.id.as_str())),
    )
    .expect("run file");
    let durable: serde_json::Value = serde_json::from_str(&durable).expect("run json");
    assert_eq!(durable["cancel_requested"], true);
    assert_ne!(durable["state"], "interrupted");
    assert_ne!(durable["state"], "cancelled");
    assert!(records.permission_replies().is_empty());
    assert!(records.form_replies().is_empty());
}

#[tokio::test]
async fn harness_death_withdraws_pending_asks() {
    let cases = [
        ("exited", HarnessEvent::Exited),
        (
            "disconnected",
            HarnessEvent::Disconnected {
                reason: Some("stream closed".into()),
            },
        ),
    ];
    for (tag, event) in cases {
        let directory = workspace_dir(&format!("death-withdraws-{tag}"));
        let clock = Arc::new(TestClock::new(9, 0));
        let (service, workspace) = service_with(working_policy(true), Arc::clone(&clock));
        let session = format!("s-death-{tag}");
        let fake = FakeHarness::new(WORKSPACE)
            .scoped(directory.clone())
            .seed_session(summary(&session, "Death asks", &directory, None, false));
        let sender = fake.event_sender();
        let records = FakeRecords::new(&fake);
        service
            .register_instance(Box::new(fake))
            .expect("workspace fake registers");
        service
            .refresh_sessions(&workspace, Some(&directory))
            .await
            .expect("session indexed");
        let events = service.subscribe();
        send(&sender, permission_ask(&session, &format!("p-death-{tag}")));
        send(&sender, question_ask(&session, &format!("q-death-{tag}")));
        wait_pending_len(&service, 2).await;
        send(&sender, event);

        let permission = wait_resolved(&events, &format!("p-death-{tag}")).await;
        assert_eq!(permission.outcome, AskOutcome::Withdrawn, "{tag}");
        let question = wait_resolved(&events, &format!("q-death-{tag}")).await;
        assert_eq!(question.outcome, AskOutcome::Withdrawn, "{tag}");
        assert!(
            service
                .pending_asks()
                .await
                .expect("pending asks")
                .is_empty(),
            "{tag}: death withdraws pending asks"
        );
        assert!(records.permission_replies().is_empty());
        assert!(records.form_replies().is_empty());
        service.shutdown().await.expect("shutdown");
    }
}

#[tokio::test]
async fn a_failing_permission_reply_uses_a_deferred_harness_resolution() {
    let directory = workspace_dir("race-failing-permission");
    let clock = Arc::new(TestClock::new(9, 0));
    let (service, workspace) = service_with(working_policy(true), Arc::clone(&clock));
    let (entered_tx, entered_rx) = async_channel::bounded(1);
    let (release_tx, release_rx) = async_channel::bounded(1);
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-race-fail", "Race fail", &directory, None, false))
        .failing_permission_reply(HarnessError::Unavailable("race reply failed".into()))
        .with_reply_gate(FakeReplyGate {
            entered: entered_tx,
            release: release_rx,
        });
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("session indexed");
    let events = service.subscribe();
    let release_guard = ReleaseOnDrop(Some(release_tx));

    send(&sender, permission_ask("s-race-fail", "p-race-fail"));
    wait_pending_len(&service, 1).await;
    let reply_service = service.clone();
    let reply_task = tokio::spawn(async move {
        reply_service
            .reply_permission("p-race-fail", PermissionDecision::Once)
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), entered_rx.recv())
        .await
        .expect("reply reaches the gate")
        .expect("gate sends");
    send(
        &sender,
        HarnessEvent::PermissionReplied {
            session: Some(SessionId::new("s-race-fail")),
            request: "p-race-fail".into(),
            decision: PermissionDecision::Reject,
        },
    );
    wait_for(&events, |event| {
        matches!(
            event,
            RuntimeEvent::Harness {
                event: HarnessEvent::PermissionReplied { request, .. },
                ..
            } if request == "p-race-fail"
        )
    })
    .await;
    assert_eq!(
        service.pending_asks().await.expect("pending asks").len(),
        1,
        "the ask stays pending until the in-flight reply settles"
    );

    let _ = release_guard
        .0
        .as_ref()
        .expect("release channel")
        .try_send(());
    let error = reply_task
        .await
        .expect("reply task joins")
        .expect_err("the adapter reply itself failed");
    assert!(error.to_string().starts_with("unavailable:"), "{error}");
    assert!(error.to_string().contains("race reply failed"), "{error}");
    let resolved = wait_resolved(&events, "p-race-fail").await;
    assert_eq!(
        resolved.outcome,
        AskOutcome::Permission(PermissionDecision::Reject)
    );
    assert_eq!(resolved.resolved_by, AskResolvedBy::Harness);
    assert!(!resolved.auto_answered);
    assert!(
        service
            .pending_asks()
            .await
            .expect("pending asks")
            .is_empty(),
        "the deferred harness resolution wins over the failed local reply"
    );
    let remaining = drain_events(&events);
    assert!(
        !remaining.iter().any(|event| matches!(
            event,
            RuntimeEvent::Ask(AskEvent::ReplyFailed(failure))
                if failure.ask.id == "p-race-fail"
        )),
        "a deferred harness resolution is not parked as ReplyFailed"
    );
    assert!(
        !remaining.iter().any(|event| matches!(
            event,
            RuntimeEvent::Ask(AskEvent::Resolved(resolution))
                if resolution.id == "p-race-fail"
        )),
        "exactly one resolution is emitted"
    );
    assert_eq!(records.permission_replies().len(), 1);
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn a_failing_question_reply_uses_a_deferred_harness_resolution() {
    let directory = workspace_dir("race-failing-question");
    let clock = Arc::new(TestClock::new(9, 0));
    let (service, workspace) = service_with(working_policy(true), Arc::clone(&clock));
    let (entered_tx, entered_rx) = async_channel::bounded(1);
    let (release_tx, release_rx) = async_channel::bounded(1);
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary(
            "s-race-qfail",
            "Race qfail",
            &directory,
            None,
            false,
        ))
        .failing_form_reply(HarnessError::Unavailable("race form failed".into()))
        .with_reply_gate(FakeReplyGate {
            entered: entered_tx,
            release: release_rx,
        });
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("session indexed");
    let events = service.subscribe();
    let release_guard = ReleaseOnDrop(Some(release_tx));

    send(&sender, question_ask("s-race-qfail", "q-race-fail"));
    wait_pending_len(&service, 1).await;
    let reply_service = service.clone();
    let answer = sample_answer();
    let reply_task =
        tokio::spawn(async move { reply_service.reply_question("q-race-fail", answer).await });
    tokio::time::timeout(Duration::from_secs(5), entered_rx.recv())
        .await
        .expect("reply reaches the gate")
        .expect("gate sends");
    send(
        &sender,
        HarnessEvent::QuestionResolved {
            session: Some(SessionId::new("s-race-qfail")),
            request: "q-race-fail".into(),
            summary: Some("answered while in flight".into()),
        },
    );
    wait_for(&events, |event| {
        matches!(
            event,
            RuntimeEvent::Harness {
                event: HarnessEvent::QuestionResolved { request, .. },
                ..
            } if request == "q-race-fail"
        )
    })
    .await;

    let _ = release_guard
        .0
        .as_ref()
        .expect("release channel")
        .try_send(());
    let error = reply_task
        .await
        .expect("reply task joins")
        .expect_err("the adapter form reply itself failed");
    assert!(error.to_string().starts_with("unavailable:"), "{error}");
    assert!(error.to_string().contains("race form failed"), "{error}");
    let resolved = wait_resolved(&events, "q-race-fail").await;
    assert_eq!(
        resolved.outcome,
        AskOutcome::Question {
            answer: None,
            summary: Some("answered while in flight".into()),
        }
    );
    assert_eq!(resolved.resolved_by, AskResolvedBy::Harness);
    assert!(
        service
            .pending_asks()
            .await
            .expect("pending asks")
            .is_empty()
    );
    let remaining = drain_events(&events);
    assert!(!remaining.iter().any(|event| matches!(
        event,
        RuntimeEvent::Ask(AskEvent::ReplyFailed(failure))
            if failure.ask.id == "q-race-fail"
    )));
    assert_eq!(records.form_replies().len(), 1);
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn a_successful_reply_discards_a_deferred_harness_resolution() {
    let directory = workspace_dir("race-success");
    let clock = Arc::new(TestClock::new(9, 0));
    let (service, workspace) = service_with(working_policy(true), Arc::clone(&clock));
    let (entered_tx, entered_rx) = async_channel::bounded(1);
    let (release_tx, release_rx) = async_channel::bounded(1);
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-race-ok", "Race ok", &directory, None, false))
        .with_reply_gate(FakeReplyGate {
            entered: entered_tx,
            release: release_rx,
        });
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("session indexed");
    let events = service.subscribe();
    let release_guard = ReleaseOnDrop(Some(release_tx));

    send(&sender, permission_ask("s-race-ok", "p-race-ok"));
    wait_pending_len(&service, 1).await;
    let reply_service = service.clone();
    let reply_task = tokio::spawn(async move {
        reply_service
            .reply_permission("p-race-ok", PermissionDecision::Once)
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), entered_rx.recv())
        .await
        .expect("reply reaches the gate")
        .expect("gate sends");
    send(
        &sender,
        HarnessEvent::PermissionReplied {
            session: Some(SessionId::new("s-race-ok")),
            request: "p-race-ok".into(),
            decision: PermissionDecision::Reject,
        },
    );
    wait_for(&events, |event| {
        matches!(
            event,
            RuntimeEvent::Harness {
                event: HarnessEvent::PermissionReplied { request, .. },
                ..
            } if request == "p-race-ok"
        )
    })
    .await;

    let _ = release_guard
        .0
        .as_ref()
        .expect("release channel")
        .try_send(());
    let resolution = reply_task
        .await
        .expect("reply task joins")
        .expect("the local reply succeeds");
    assert_eq!(
        resolution.outcome,
        AskOutcome::Permission(PermissionDecision::Once)
    );
    assert_eq!(resolution.resolved_by, AskResolvedBy::Runtime);
    assert!(!resolution.auto_answered);
    let event = wait_resolved(&events, "p-race-ok").await;
    assert_eq!(event, resolution);
    let remaining = drain_events(&events);
    assert!(
        !remaining.iter().any(|event| matches!(
            event,
            RuntimeEvent::Ask(AskEvent::Resolved(resolution))
                if resolution.id == "p-race-ok"
        )),
        "the deferred harness resolution is discarded on success"
    );
    assert!(
        service
            .pending_asks()
            .await
            .expect("pending asks")
            .is_empty()
    );
    assert_eq!(records.permission_replies().len(), 1);
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn reply_adapter_calls_run_off_the_caller_thread() {
    let directory = workspace_dir("reply-thread");
    let clock = Arc::new(TestClock::new(9, 0));
    let mut policy = working_policy(true);
    policy.instant = true;
    let (service, workspace) = service_with(policy, Arc::clone(&clock));
    let log: FakeCallThreadLog = Arc::new(Mutex::new(Vec::new()));
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-thread", "Thread chat", &directory, None, false))
        .record_call_threads(Arc::clone(&log));
    let sender = fake.event_sender();
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("session indexed");

    let caller_thread = std::thread::current().id();
    send(&sender, permission_ask("s-thread", "p-thread"));
    wait_pending_len(&service, 1).await;
    let tick = service.tick_auto_allow().await.expect("tick succeeds");
    assert_eq!(tick.resolved.len(), 1);

    send(&sender, question_ask("s-thread", "q-thread"));
    wait_pending_len(&service, 1).await;
    service
        .reply_question("q-thread", sample_answer())
        .await
        .expect("manual question reply succeeds");

    let calls = log.lock().expect("call thread log").clone();
    for name in ["reply_permission", "reply_form"] {
        let entry = calls
            .iter()
            .find(|(call, _)| *call == name)
            .unwrap_or_else(|| panic!("{name} was recorded"));
        assert_ne!(
            entry.1, caller_thread,
            "{name} must run on a blocking worker, not the caller thread"
        );
    }
    service.shutdown().await.expect("shutdown");
}
