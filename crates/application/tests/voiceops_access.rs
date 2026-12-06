//! Role-based approval guardrails and dependency-aware read-backs, through
//! the safety guard as the tools use it.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use kai_application::voiceops::records::Records;
use kai_application::voiceops::safety::{Confirmation, Guard, PinOutcome, Requester};
use kai_application::voiceops::{MemoryStore, VoiceOpsConfig};
use kai_domain::ContainerState;
use kai_domain::voiceops::{ApprovalStatus, Channel, Operation, Role};
use kai_testkit::voiceops::SettableClock;
use kai_testkit::{FakeRuntime, container};

fn compose(
    name: &str,
    service: &str,
    depends: &[&str],
    state: ContainerState,
    status: &str,
) -> kai_domain::Container {
    let mut c = container(name, state);
    c.status = status.into();
    c.compose_project = Some("demo".into());
    c.compose_service = Some(service.into());
    c.depends_on = depends.iter().map(|s| (*s).to_owned()).collect();
    c
}

fn guard(pin: Option<&str>) -> (Guard, Arc<Records>) {
    let runtime = Arc::new(FakeRuntime::with(vec![
        compose(
            "demo-postgres-1",
            "postgres",
            &[],
            ContainerState::Running,
            "Up (unhealthy)",
        ),
        compose(
            "demo-payment-1",
            "payment",
            &["postgres"],
            ContainerState::Running,
            "Up (healthy)",
        ),
        compose(
            "demo-inventory-1",
            "inventory",
            &["payment"],
            ContainerState::Running,
            "Up",
        ),
    ]));
    let clock = Arc::new(SettableClock::at(
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000),
    ));
    let records = Arc::new(Records::load(
        Arc::new(MemoryStore::default()),
        clock,
        Box::new(|_| {}),
    ));
    let mut lookup = vec![("KIRI_MAX_PIN_ATTEMPTS", "2".to_owned())];
    if let Some(p) = pin {
        lookup.push(("KIRI_OWNER_PIN", p.to_owned()));
    }
    let (config, _) = VoiceOpsConfig::from_lookup(|k| {
        lookup
            .iter()
            .find(|(key, _)| *key == k)
            .map(|(_, v)| v.clone())
    });
    (Guard::new(records.clone(), runtime, config), records)
}

fn who(records: &Records, channel: Channel, role: Role) -> Requester {
    Requester {
        conversation: records.new_conversation_id(),
        channel,
        incident: None,
        role,
    }
}

#[test]
fn a_destructive_action_by_phone_needs_the_owner_pin_not_a_yes() {
    let (g, records) = guard(Some("4821"));
    let phone = who(&records, Channel::Phone, Role::Operator);
    let a = g.request(&phone, Operation::Stop, "payment").unwrap();
    assert!(a.requires_owner_pin);
    assert!(a.readback.contains("owner PIN"), "{}", a.readback);

    // A clear spoken yes leaves it pending.
    let after_yes = g
        .decide(&phone, &a.id, Confirmation::Affirmative, "yes, stop it")
        .unwrap();
    assert_eq!(after_yes.status, ApprovalStatus::Pending);
    assert!(g.begin_execution(&phone, &a.id).is_err());

    assert_eq!(
        g.verify_owner_pin(&phone, &a.id, "0000").unwrap(),
        PinOutcome::Wrong { attempts_left: 1 }
    );
    match g.verify_owner_pin(&phone, &a.id, "4821").unwrap() {
        PinOutcome::Approved(x) => assert_eq!(x.status, ApprovalStatus::Approved),
        other => panic!("{other:?}"),
    }
    assert!(g.begin_execution(&phone, &a.id).is_ok());
}

#[test]
fn wrong_pins_lock_the_approval() {
    let (g, records) = guard(Some("4821"));
    let phone = who(&records, Channel::Phone, Role::Owner);
    let a = g.request(&phone, Operation::Stop, "inventory").unwrap();
    assert!(a.requires_owner_pin, "even an owner proves it by phone");
    let _ = g.verify_owner_pin(&phone, &a.id, "1111").unwrap();
    assert_eq!(
        g.verify_owner_pin(&phone, &a.id, "2222").unwrap(),
        PinOutcome::Locked
    );
    assert_eq!(
        records.approval(&a.id).unwrap().status,
        ApprovalStatus::Denied
    );
    assert!(
        g.verify_owner_pin(&phone, &a.id, "4821").is_err(),
        "no retry after lock"
    );
}

#[test]
fn without_a_pin_destructive_actions_are_desktop_only() {
    let (g, records) = guard(None);
    let phone = who(&records, Channel::Phone, Role::Owner);
    let refused = g.request(&phone, Operation::Stop, "inventory").unwrap_err();
    assert!(refused.contains("KIRI_OWNER_PIN"), "{refused}");

    let desktop = who(&records, Channel::Desktop, Role::Owner);
    let a = g.request(&desktop, Operation::Stop, "inventory").unwrap();
    assert!(!a.requires_owner_pin);
    // Restarts by phone need no PIN.
    let phone_op = who(&records, Channel::Phone, Role::Operator);
    assert!(
        !g.request(&phone_op, Operation::Restart, "payment")
            .unwrap()
            .requires_owner_pin
    );
}

#[test]
fn viewers_and_under_privileged_desktops_are_refused() {
    let (g, records) = guard(Some("4821"));
    let viewer = who(&records, Channel::Phone, Role::Viewer);
    assert!(
        g.request(&viewer, Operation::Restart, "payment")
            .unwrap_err()
            .contains("viewer")
    );
    let desktop_operator = who(&records, Channel::Desktop, Role::Operator);
    assert!(
        g.request(&desktop_operator, Operation::Stop, "inventory")
            .unwrap_err()
            .contains("owner role")
    );
}

#[test]
fn readbacks_name_dependents_and_unhealthy_dependencies() {
    let (g, records) = guard(Some("4821"));
    let phone = who(&records, Channel::Phone, Role::Operator);
    let a = g.request(&phone, Operation::Restart, "payment").unwrap();
    assert!(
        a.readback.contains("demo-inventory-1 depends on it"),
        "{}",
        a.readback
    );
    assert!(
        a.readback
            .contains("depends on demo-postgres-1, which is running but not healthy"),
        "{}",
        a.readback
    );
    let s = g.request(&phone, Operation::Stop, "payment").unwrap();
    assert!(
        s.readback
            .contains("Stopping it will break demo-inventory-1"),
        "{}",
        s.readback
    );
}
