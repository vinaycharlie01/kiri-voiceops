//! The whole VoiceOps workflow against a real Docker-compatible engine and
//! the demo environment. Opt-in:
//!
//!   docker compose -f demo/voiceops/docker-compose.yml up -d
//!   KAI_TEST_KIRI_SOCKET=/var/run/docker.sock KAI_TEST_DEMO_DIR=$PWD/demo/voiceops \
//!     cargo test -p kai-adapter-kiri --test voiceops_real_docker -- --nocapture
//!
//! Real: the engine, the crash, its logs, detection, investigation, the
//! restriction and approval checks, the restart and its verification.
//! Scripted: the voice model's side of the conversation (what Gemini would
//! ask for) and the telephony provider (no call is placed). Without the
//! variables the test returns early.
#![cfg(unix)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use kai_adapter_kiri::KiriEngine;
use kai_application::voiceops::{MemoryStore, VoiceOpsConfig, VoiceOpsPorts, VoiceOpsService};
use kai_application::{ActivityFeed, ContainerService};
use kai_domain::voiceops::{
    ContainerDiagnostics, ConversationInput, IncidentStage, ModelInput, ModelOutput,
    PhoneCallGateway, PhoneNumber, Severity, ToolCall, ToolValue,
};
use kai_domain::{Clock, ContainerRuntime};
use kai_testkit::voiceops::{FakeTelephony, FakeVoiceModel, ModelSide};

struct SystemClock;
impl Clock for SystemClock {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
}

fn wait_for<T>(what: &str, timeout: Duration, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn tool(model: &ModelSide, id: &str, name: &str, args: &[(&str, &str)]) -> ToolValue {
    model
        .to_conversation
        .send(ModelOutput::ToolCall(ToolCall {
            id: id.into(),
            name: name.into(),
            args: ToolValue::map(args.iter().map(|(k, v)| (*k, ToolValue::str(*v)))),
        }))
        .unwrap();
    loop {
        match model
            .from_conversation
            .recv_timeout(Duration::from_secs(120))
        {
            Ok(ModelInput::ToolResult {
                call_id, result, ..
            }) if call_id == id => return result,
            Ok(_) => continue,
            Err(e) => panic!("no result for {name}: {e}"),
        }
    }
}

fn status(v: &ToolValue) -> String {
    v.get("status")
        .and_then(|s| s.as_str())
        .unwrap_or("")
        .to_owned()
}

#[test]
fn docker_failure_to_verified_recovery() {
    let (Some(socket), Some(demo)) = (
        std::env::var_os("KAI_TEST_KIRI_SOCKET").map(PathBuf::from),
        std::env::var_os("KAI_TEST_DEMO_DIR").map(PathBuf::from),
    ) else {
        eprintln!("skipped: set KAI_TEST_KIRI_SOCKET and KAI_TEST_DEMO_DIR");
        return;
    };
    let engine = Arc::new(KiriEngine::at(&socket));
    let payment = engine
        .list_containers(true)
        .unwrap()
        .into_iter()
        .find(|c| c.name.contains("payment-service"))
        .expect("the demo is running");
    let switch = demo.join("control/payment.fail");
    let _ = std::fs::remove_file(&switch);

    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let containers = Arc::new(ContainerService::new(
        engine.clone(),
        engine.clone(),
        Arc::new(ActivityFeed::new(50)),
        clock.clone(),
    ));
    let telephony = Arc::new(FakeTelephony::default());
    let model = Arc::new(FakeVoiceModel::default());
    let config = VoiceOpsConfig {
        owner_name: "Vinay".into(),
        owner_phone: Some(PhoneNumber::parse("+15550001111").unwrap()),
        calls_enabled: true,
        restart_threshold: 3,
        verify_timeout: Duration::from_secs(60),
        verify_stable: Duration::from_secs(6),
        ..VoiceOpsConfig::default()
    };
    let service = VoiceOpsService::new(
        VoiceOpsPorts {
            runtime: engine.clone(),
            diagnostics: engine.clone(),
            events: engine.clone(),
            containers,
            voice: Some(model.clone()),
            telephony: Some(telephony.clone()),
            audio: None,
            store: Arc::new(MemoryStore::default()),
            clock,
            log: Arc::new(|l| eprintln!("kiri: {l}")),
        },
        config,
        vec![],
    );
    service.start();
    std::thread::sleep(Duration::from_secs(1));

    // 1. The failure: payment-service crashes with database timeouts.
    std::fs::write(&switch, "4").unwrap();
    let started = Instant::now();

    // 2. Detection and investigation on real data.
    let incident = wait_for(
        "a critical incident with an investigation",
        Duration::from_secs(90),
        || {
            service.snapshot().incidents.into_iter().find(|i| {
                i.container_id == payment.id
                    && i.severity == Severity::Critical
                    && i.investigation.is_some()
            })
        },
    );
    eprintln!(
        "detected + investigated in {:?}: {}",
        started.elapsed(),
        incident.investigation.as_ref().unwrap().summary
    );
    let inv = incident.investigation.as_ref().unwrap();
    assert!(
        inv.log_excerpt
            .iter()
            .any(|l| l.contains("database connection timeout")),
        "{:?}",
        inv.log_excerpt
    );
    assert!(inv.hypotheses.iter().any(|h| h.contains("timeout")));

    // 3. The owner is called.
    let placed = wait_for("a call", Duration::from_secs(30), || {
        telephony.placed().first().cloned()
    });
    eprintln!("call placed: {}", placed.0);

    // 4. The call's audio connects: the shared conversation starts.
    let gateway = service.phone_gateway();
    let link = gateway.open_conversation(&placed.0).expect("conversation");
    let model_side = model.take_session().expect("model session");
    assert!(
        model_side
            .setup
            .system_instruction
            .contains("payment-service")
    );

    // 5. The owner asks for logs; Kiri reads the real ones.
    let logs = tool(
        &model_side,
        "1",
        "get_container_logs",
        &[("container", "payment-service"), ("lines", "10")],
    );
    let ToolValue::List(lines) = logs.get("log_lines").unwrap() else {
        panic!("{logs:?}")
    };
    assert!(lines.iter().any(|l| {
        l.as_str()
            .is_some_and(|l| l.contains("database connection timeout"))
    }));

    // 6. "PostgreSQL touch maadbeda": the restriction is enforced in Rust.
    assert_eq!(
        status(&tool(
            &model_side,
            "2",
            "add_restriction",
            &[("kind", "protect_container"), ("target", "PostgreSQL")]
        )),
        "recorded"
    );
    let refused = tool(
        &model_side,
        "3",
        "restart_container",
        &[("container", "postgres")],
    );
    assert_eq!(status(&refused), "refused", "{refused:?}");

    // 7. Wait for Docker to give up restarting, then ask for the restart.
    wait_for(
        "Docker to stop restarting payment-service",
        Duration::from_secs(60),
        || {
            engine
                .inspection(&payment.id)
                .ok()
                .filter(|i| !i.running && i.state == kai_domain::ContainerState::Exited)
                .map(|_| ())
        },
    );
    let req = tool(
        &model_side,
        "4",
        "restart_container",
        &[("container", "payment-service")],
    );
    assert_eq!(status(&req), "approval_required", "{req:?}");
    let approval = req.get("approval_id").unwrap().as_str().unwrap().to_owned();
    eprintln!(
        "readback: {}",
        req.get("readback").unwrap().as_str().unwrap()
    );

    // 8. The owner says yes (after the read-back), Kiri restarts and verifies.
    std::thread::sleep(Duration::from_millis(1500));
    model_side
        .to_conversation
        .send(ModelOutput::UserTranscript("Haudu, restart maadi".into()))
        .unwrap();
    std::thread::sleep(Duration::from_millis(200));
    let result = tool(
        &model_side,
        "5",
        "confirm_action",
        &[("approval_id", &approval)],
    );
    eprintln!("result: {result:?}");
    assert_eq!(status(&result), "recovered", "{result:?}");
    let after = engine.inspection(&payment.id).unwrap();
    assert!(after.is_healthy_and_running(), "{after:?}");

    let final_incident = service
        .snapshot()
        .incidents
        .into_iter()
        .find(|i| i.id == incident.id)
        .unwrap();
    assert_eq!(final_incident.stage, IncidentStage::Recovered);
    for m in &final_incident.measurements {
        eprintln!("  {:<24} {} ms", m.name, m.millis);
    }
    link.input.send(ConversationInput::Hangup).unwrap();
    let _ = std::fs::remove_file(&switch);
    eprintln!("total: {:?}", started.elapsed());
}
