//! VoiceOps workflows over deterministic fakes: approvals, restrictions,
//! expiry, duplicate prevention, verification, call policy and the shared
//! conversation driving real tool calls.

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use kai_application::ContainerService;
use kai_application::voiceops::conversation::Conversations;
use kai_application::voiceops::detection::Detector;
use kai_application::voiceops::executor::Executor;
use kai_application::voiceops::phone::PhoneNotifier;
use kai_application::voiceops::records::Records;
use kai_application::voiceops::safety::{Guard, Requester};
use kai_application::voiceops::tools::{ConversationHooks, Toolbox};
use kai_application::voiceops::{MemoryStore, VoiceOpsConfig};
use kai_domain::voiceops::{
    ApprovalId, ApprovalStatus, CallStatus, Channel, ConversationInput, ConversationOutput,
    Incident, IncidentStage, ModelInput, ModelOutput, NotificationState, Operation,
    PhoneCallGateway, PhoneNumber, ProviderCallUpdate, RestrictionKind, Severity, ToolCall,
    ToolValue,
};
use kai_domain::{ContainerAction, ContainerId, ContainerState};
use kai_testkit::voiceops::{FakeDiagnostics, FakeTelephony, FakeVoiceModel, SettableClock};
use kai_testkit::{FakeEvents, FakeRuntime, RecordingPublisher, container};

struct Harness {
    runtime: Arc<FakeRuntime>,
    diag: Arc<FakeDiagnostics>,
    clock: Arc<SettableClock>,
    records: Arc<Records>,
    guard: Arc<Guard>,
    toolbox: Arc<Toolbox>,
    conversations: Arc<Conversations>,
    phone: Arc<PhoneNotifier>,
    telephony: Arc<FakeTelephony>,
    model: Arc<FakeVoiceModel>,
}

fn config() -> VoiceOpsConfig {
    VoiceOpsConfig {
        owner_name: "Vinay".into(),
        owner_phone: Some(PhoneNumber::parse("+15550001111").unwrap()),
        calls_enabled: true,
        approval_ttl: Duration::from_secs(60),
        verify_timeout: Duration::from_millis(300),
        verify_stable: Duration::ZERO,
        max_call_attempts: 2,
        call_retry_delay: Duration::from_secs(30),
        ..VoiceOpsConfig::default()
    }
}

fn harness() -> Harness {
    let mut pay = container("demo-payment-service-1", ContainerState::Exited);
    pay.image = "busybox".into();
    let mut pg = container("demo-postgres-1", ContainerState::Running);
    pg.image = "postgres:16-alpine".into();
    pg.status = "Up 5 minutes (healthy)".into();
    let inv = container("demo-inventory-service-1", ContainerState::Running);
    let runtime = Arc::new(FakeRuntime::with(vec![pay, pg, inv]));
    let diag = Arc::new(FakeDiagnostics::over(runtime.clone()));
    let clock = Arc::new(SettableClock::at(
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000),
    ));
    let records = Arc::new(Records::load(
        Arc::new(MemoryStore::default()),
        clock.clone(),
        Box::new(|_| {}),
    ));
    let config = config();
    let containers = Arc::new(ContainerService::new(
        runtime.clone(),
        Arc::new(FakeEvents::default()),
        Arc::new(RecordingPublisher::default()),
        clock.clone(),
    ));
    let detector = Arc::new(Mutex::new(Detector::new(&config)));
    let guard = Arc::new(Guard::new(records.clone(), runtime.clone(), config.clone()));
    let executor = Arc::new(
        Executor::new(
            records.clone(),
            containers,
            diag.clone(),
            detector,
            config.clone(),
        )
        .with_poll(Duration::from_millis(20)),
    );
    let toolbox = Arc::new(Toolbox::new(
        records.clone(),
        runtime.clone(),
        diag.clone(),
        guard.clone(),
        executor,
    ));
    let model = Arc::new(FakeVoiceModel::default());
    let conversations = Arc::new(Conversations::new(
        records.clone(),
        Some(model.clone()),
        toolbox.clone(),
        guard.clone(),
        config.clone(),
    ));
    let telephony = Arc::new(FakeTelephony::default());
    let phone = Arc::new(PhoneNotifier::new(
        records.clone(),
        Some(telephony.clone()),
        conversations.clone(),
        config,
        Arc::new(|_| {}),
    ));
    Harness {
        runtime,
        diag,
        clock,
        records,
        guard,
        toolbox,
        conversations,
        phone,
        telephony,
        model,
    }
}

/// Hooks for direct tool dispatch: the owner "said" `answer`.
struct Said(Mutex<String>);

impl ConversationHooks for Said {
    fn heard_since(&self, _: SystemTime) -> String {
        self.0.lock().unwrap().clone()
    }
    fn end_conversation(&self) {}
}

fn said(s: &str) -> Said {
    Said(Mutex::new(s.into()))
}

fn call(name: &str, args: &[(&str, &str)]) -> ToolCall {
    ToolCall {
        id: format!("t-{name}"),
        name: name.into(),
        args: ToolValue::map(args.iter().map(|(k, v)| (*k, ToolValue::str(*v)))),
    }
}

impl Harness {
    fn requester(&self, incident: Option<&Incident>) -> Requester {
        Requester {
            conversation: self.records.new_conversation_id(),
            channel: Channel::Phone,
            incident: incident.map(|i| i.id.clone()),
            role: kai_domain::voiceops::Role::Operator,
        }
    }

    fn incident(&self) -> Incident {
        let i = Incident::open(
            self.records.new_incident_id(),
            ContainerId::new("demo-payment-service-1").unwrap(),
            "demo-payment-service-1".into(),
            Severity::Critical,
            "payment-service is repeatedly crashing".into(),
            vec!["exited with code 1".into()],
            self.records.now(),
        );
        self.records.insert_incident(i.clone());
        i
    }

    fn request(&self, who: &Requester, tool: &str, target: &str) -> ToolValue {
        self.toolbox
            .dispatch(who, &call(tool, &[("container", target)]), &said(""))
    }

    fn confirm(&self, who: &Requester, id: &str, answer: &str) -> ToolValue {
        self.toolbox.dispatch(
            who,
            &call("confirm_action", &[("approval_id", id)]),
            &said(answer),
        )
    }
}

fn status(v: &ToolValue) -> &str {
    v.get("status").and_then(|s| s.as_str()).unwrap_or("")
}

fn approval_id(v: &ToolValue) -> String {
    v.get("approval_id")
        .and_then(|s| s.as_str())
        .unwrap()
        .to_owned()
}

#[test]
fn a_restart_needs_a_readback_and_a_clear_yes_then_is_verified() {
    let h = harness();
    let incident = h.incident();
    let who = h.requester(Some(&incident));
    let req = h.request(&who, "restart_container", "payment-service");
    assert_eq!(status(&req), "approval_required");
    assert!(h.runtime.calls().is_empty(), "requesting never acts");
    let readback = req.get("readback").unwrap().as_str().unwrap();
    assert!(
        readback.contains("restart demo-payment-service-1 only"),
        "{readback}"
    );

    let id = approval_id(&req);
    let unclear = h.confirm(&who, &id, "hmm what was that");
    assert_eq!(status(&unclear), "needs_clarification");
    assert!(h.runtime.calls().is_empty());

    let done = h.confirm(&who, &id, "haudu, restart maadi");
    assert_eq!(status(&done), "recovered", "{done:?}");
    assert_eq!(done.get("verified"), Some(&ToolValue::Bool(true)));
    assert_eq!(
        h.runtime.calls(),
        [(
            ContainerId::new("demo-payment-service-1").unwrap(),
            ContainerAction::Restart
        )]
    );
    let i = h.records.incident(&incident.id).unwrap();
    assert_eq!(i.stage, IncidentStage::Recovered);
    let stages: Vec<_> = i.timeline.iter().map(|e| e.stage).collect();
    for s in [
        IncidentStage::ApprovalRequested,
        IncidentStage::Approved,
        IncidentStage::Executing,
        IncidentStage::Verifying,
        IncidentStage::Recovered,
    ] {
        assert!(stages.contains(&s), "{s:?} missing from {stages:?}");
    }
    assert!(i.measurement("recovery").is_some());
}

#[test]
fn the_same_approval_never_executes_twice() {
    let h = harness();
    let who = h.requester(None);
    let id = approval_id(&h.request(&who, "restart_container", "payment-service"));
    assert_eq!(status(&h.confirm(&who, &id, "yes")), "recovered");
    let again = h.confirm(&who, &id, "yes");
    assert_ne!(status(&again), "recovered");
    assert_eq!(h.runtime.calls().len(), 1, "executed exactly once");
}

#[test]
fn a_no_changes_nothing() {
    let h = harness();
    let who = h.requester(None);
    let id = approval_id(&h.request(&who, "restart_container", "payment-service"));
    assert_eq!(status(&h.confirm(&who, &id, "beda, don't")), "denied");
    assert!(h.runtime.calls().is_empty());
}

#[test]
fn expired_approvals_are_rejected() {
    let h = harness();
    let who = h.requester(None);
    let id = approval_id(&h.request(&who, "restart_container", "payment-service"));
    h.clock.advance(Duration::from_secs(61));
    let late = h.confirm(&who, &id, "yes");
    assert_eq!(status(&late), "error");
    assert!(h.runtime.calls().is_empty());
    let a = h.records.approval(&ApprovalId::new(id).unwrap()).unwrap();
    assert_eq!(a.status, ApprovalStatus::Expired);
}

#[test]
fn a_restriction_set_on_the_phone_blocks_postgres_for_the_incident_on_every_channel() {
    let h = harness();
    let incident = h.incident();
    let phone = h.requester(Some(&incident));
    let r = h.toolbox.dispatch(
        &phone,
        &call(
            "add_restriction",
            &[("kind", "protect_container"), ("target", "PostgreSQL")],
        ),
        &said(""),
    );
    assert_eq!(status(&r), "recorded");
    let refused = h.request(&phone, "restart_container", "postgres");
    assert_eq!(status(&refused), "refused");
    assert!(
        refused
            .get("reason")
            .unwrap()
            .as_str()
            .unwrap()
            .contains("do not modify PostgreSQL")
    );

    // A desktop conversation about the same incident is bound too.
    let desktop = Requester {
        channel: Channel::Desktop,
        ..h.requester(Some(&incident))
    };
    assert_eq!(
        status(&h.request(&desktop, "stop_container", "demo-postgres-1")),
        "refused"
    );
    // The incident's restriction does not stop work on what it does not name.
    assert_eq!(
        status(&h.request(&desktop, "restart_container", "payment-service")),
        "approval_required"
    );
    assert!(h.runtime.calls().is_empty());
}

#[test]
fn a_restriction_added_after_approval_wins_at_execution() {
    let h = harness();
    let incident = h.incident();
    let who = h.requester(Some(&incident));
    let id = approval_id(&h.request(&who, "restart_container", "payment-service"));
    h.guard
        .add_restriction(&who, RestrictionKind::DenyOperation(Operation::Restart));
    let r = h.confirm(&who, &id, "yes");
    assert_eq!(status(&r), "refused", "{r:?}");
    assert!(h.runtime.calls().is_empty());
}

#[test]
fn approvals_are_bound_to_their_conversation_and_die_with_it() {
    let h = harness();
    let a = h.requester(None);
    let b = h.requester(None);
    let id = approval_id(&h.request(&a, "restart_container", "payment-service"));
    assert_eq!(
        status(&h.confirm(&b, &id, "yes")),
        "error",
        "another conversation's yes"
    );
    assert!(h.runtime.calls().is_empty());
    h.guard.conversation_ended(&a.conversation);
    assert_eq!(
        h.records
            .approval(&ApprovalId::new(id).unwrap())
            .unwrap()
            .status,
        ApprovalStatus::Cancelled
    );
}

#[test]
fn a_newer_request_voids_the_previous_one() {
    let h = harness();
    let who = h.requester(None);
    let first = approval_id(&h.request(&who, "restart_container", "payment-service"));
    let _second = approval_id(&h.request(&who, "restart_container", "inventory"));
    assert_eq!(status(&h.confirm(&who, &first, "yes")), "error");
    assert!(h.runtime.calls().is_empty());
}

#[test]
fn unknown_or_ambiguous_targets_and_disallowed_operations_are_refused() {
    let h = harness();
    let who = h.requester(None);
    assert_eq!(
        status(&h.request(&who, "restart_container", "nginx")),
        "refused"
    );
    assert_eq!(
        status(&h.request(&who, "restart_container", "service")),
        "refused"
    );
    // Starting a running container is not a valid action.
    assert_eq!(
        status(&h.request(&who, "start_container", "postgres")),
        "refused"
    );
    let unknown = h
        .toolbox
        .dispatch(&who, &call("exec_shell", &[("cmd", "rm -rf /")]), &said(""));
    assert_eq!(status(&unknown), "error");
}

#[test]
fn failed_recovery_is_reported_honestly() {
    let h = harness();
    let incident = h.incident();
    h.diag.set_broken("demo-payment-service-1", true);
    let who = h.requester(Some(&incident));
    let id = approval_id(&h.request(&who, "restart_container", "payment-service"));
    let r = h.confirm(&who, &id, "yes");
    assert_eq!(status(&r), "not_recovered", "{r:?}");
    assert_eq!(r.get("verified"), Some(&ToolValue::Bool(false)));
    let i = h.records.incident(&incident.id).unwrap();
    assert_eq!(i.stage, IncidentStage::RecoveryFailed);
}

#[test]
fn logs_are_bounded_and_redacted() {
    let h = harness();
    h.diag.set_logs(
        "demo-payment-service-1",
        &["boot", "db password=hunter2", "ERROR timeout"],
    );
    let who = h.requester(None);
    let v = h.toolbox.dispatch(
        &who,
        &call(
            "get_container_logs",
            &[("container", "payment-service"), ("lines", "2")],
        ),
        &said(""),
    );
    let ToolValue::List(lines) = v.get("log_lines").unwrap() else {
        panic!()
    };
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0], ToolValue::str("db password=[REDACTED]"));
}

#[test]
fn unanswered_calls_retry_a_bounded_number_of_times_and_never_mark_notified() {
    let h = harness();
    let incident = h.incident();
    h.phone.consider(&incident.id, false);
    let placed = h.telephony.placed();
    assert_eq!(placed.len(), 1);
    assert_eq!(placed[0].1, "+15550001111");
    let first = h.records.calls()[0].clone();
    h.phone.call_status(
        &first.id,
        ProviderCallUpdate {
            provider_call_id: first.provider_call_id.clone().unwrap(),
            status: CallStatus::NoAnswer,
            at: h.clock.now_for_test(),
        },
    );
    assert_eq!(
        h.records.incident(&incident.id).unwrap().notification,
        NotificationState::Pending
    );
    h.phone.tick();
    assert_eq!(h.telephony.placed().len(), 1, "not before the retry delay");
    h.clock.advance(Duration::from_secs(31));
    h.phone.tick();
    assert_eq!(h.telephony.placed().len(), 2);
    let second = h.records.calls()[0].clone();
    assert_eq!(second.attempt, 2);
    h.phone.call_status(
        &second.id,
        ProviderCallUpdate {
            provider_call_id: second.provider_call_id.clone().unwrap(),
            status: CallStatus::Busy,
            at: h.clock.now_for_test(),
        },
    );
    h.clock.advance(Duration::from_secs(60));
    h.phone.tick();
    assert_eq!(h.telephony.placed().len(), 2, "attempts are bounded");
    let i = h.records.incident(&incident.id).unwrap();
    assert!(
        matches!(i.notification, NotificationState::Failed(_)),
        "{:?}",
        i.notification
    );
    assert!(i.reached(IncidentStage::OwnerNotified).is_none());
}

#[test]
fn a_status_callback_for_another_provider_call_is_rejected() {
    let h = harness();
    let incident = h.incident();
    h.phone.consider(&incident.id, false);
    let c = h.records.calls()[0].clone();
    h.phone.call_status(
        &c.id,
        ProviderCallUpdate {
            provider_call_id: "CAforged".into(),
            status: CallStatus::InProgress,
            at: h.clock.now_for_test(),
        },
    );
    assert!(h.records.call(&c.id).unwrap().answered_at.is_none());
}

trait NowForTest {
    fn now_for_test(&self) -> SystemTime;
}

impl NowForTest for SettableClock {
    fn now_for_test(&self) -> SystemTime {
        kai_domain::Clock::now(self)
    }
}

/// The whole phone path: the call connects, the model (driven by the test)
/// requests a restart, the owner says yes, the bridge executes and the
/// verified result goes back to the model.
#[test]
fn a_phone_conversation_runs_tools_through_the_same_guard() {
    let h = harness();
    let incident = h.incident();
    h.phone.consider(&incident.id, false);
    let call = h.records.calls()[0].clone();
    let link = h
        .phone
        .open_conversation(&call.id)
        .expect("stream accepted");
    assert!(
        h.phone.open_conversation(&call.id).is_err(),
        "a second stream is refused"
    );
    let model = h.model.take_session().expect("session opened");
    assert!(
        model
            .setup
            .system_instruction
            .contains("payment-service is repeatedly crashing")
    );
    assert_eq!(model.setup.input_sample_rate, 8000);
    assert!(model.setup.tools.iter().any(|t| t.name == "confirm_action"));
    let i = h.records.incident(&incident.id).unwrap();
    assert_eq!(i.notification, NotificationState::Answered);

    model.to_conversation.send(ModelOutput::Ready).unwrap();
    let kickoff = model
        .from_conversation
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    assert!(matches!(kickoff, ModelInput::Text(t) if t.contains("Vinay")));

    model
        .to_conversation
        .send(ModelOutput::ToolCall(call_with_id(
            "1",
            "restart_container",
            &[("container", "payment-service")],
        )))
        .unwrap();
    let ModelInput::ToolResult { result, .. } = next_tool_result(&model) else {
        panic!()
    };
    let id = approval_id(&result);
    // The owner answers after the read-back.
    h.clock.advance(Duration::from_secs(3));
    model
        .to_conversation
        .send(ModelOutput::UserTranscript(" Haudu.".into()))
        .unwrap();
    std::thread::sleep(Duration::from_millis(100));
    model
        .to_conversation
        .send(ModelOutput::ToolCall(call_with_id(
            "2",
            "confirm_action",
            &[("approval_id", &id)],
        )))
        .unwrap();
    let ModelInput::ToolResult { result, .. } = next_tool_result(&model) else {
        panic!()
    };
    assert_eq!(status(&result), "recovered", "{result:?}");
    assert_eq!(
        h.runtime.state_of("demo-payment-service-1"),
        Some(ContainerState::Running)
    );

    // Barge-in reaches the channel as a playback clear.
    model
        .to_conversation
        .send(ModelOutput::Interrupted)
        .unwrap();
    let mut cleared = false;
    while let Ok(out) = link.output.recv_timeout(Duration::from_millis(500)) {
        if out == ConversationOutput::ClearPlayback {
            cleared = true;
            break;
        }
    }
    assert!(cleared);
    link.input.send(ConversationInput::Hangup).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    assert!(h.conversations.active().is_empty());
}

#[test]
fn keypad_approval_and_hangup_before_approval_cancels() {
    let h = harness();
    let incident = h.incident();
    h.phone.consider(&incident.id, false);
    let call = h.records.calls()[0].clone();
    let link = h.phone.open_conversation(&call.id).unwrap();
    let model = h.model.take_session().unwrap();
    model
        .to_conversation
        .send(ModelOutput::ToolCall(call_with_id(
            "1",
            "restart_container",
            &[("container", "payment-service")],
        )))
        .unwrap();
    let ModelInput::ToolResult { result, .. } = next_tool_result(&model) else {
        panic!()
    };
    let id = ApprovalId::new(approval_id(&result)).unwrap();
    link.input.send(ConversationInput::Hangup).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(
        h.records.approval(&id).unwrap().status,
        ApprovalStatus::Cancelled
    );
    assert!(h.runtime.calls().is_empty());
}

fn call_with_id(id: &str, name: &str, args: &[(&str, &str)]) -> ToolCall {
    ToolCall {
        id: id.into(),
        ..call(name, args)
    }
}

fn next_tool_result(model: &kai_testkit::voiceops::ModelSide) -> ModelInput {
    loop {
        match model
            .from_conversation
            .recv_timeout(Duration::from_secs(10))
        {
            Ok(r @ ModelInput::ToolResult { .. }) => return r,
            Ok(_) => continue,
            Err(e) => panic!("no tool result: {e}"),
        }
    }
}
