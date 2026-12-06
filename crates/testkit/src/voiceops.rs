//! Fakes for the VoiceOps ports: diagnostics over a [`FakeRuntime`], a
//! clock tests can move, telephony that records calls, and a voice model
//! whose other end the test drives.

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use kai_domain::voiceops::{
    CallId, CallStatus, ContainerDiagnostics, ContainerInspection, ContainerLogs, ContainerStats,
    HealthStatus, LogQuery, ModelInput, ModelLink, ModelOutput, PhoneNumber, PlacedCall, Telephony,
    TelephonyError, VoiceModel, VoiceModelError, VoiceSetup,
};
use kai_domain::{Clock, ContainerId, ContainerRuntime, ContainerState, RuntimeError};

use crate::{FakeRuntime, lock};

/// A clock tests can move forward.
#[derive(Debug)]
pub struct SettableClock(Mutex<SystemTime>);

impl SettableClock {
    pub fn at(t: SystemTime) -> Self {
        Self(Mutex::new(t))
    }

    pub fn advance(&self, d: Duration) {
        *lock(&self.0) += d;
    }
}

impl Clock for SettableClock {
    fn now(&self) -> SystemTime {
        *lock(&self.0)
    }
}

#[derive(Debug, Default)]
struct DiagState {
    logs: HashMap<String, Vec<String>>,
    restarts: HashMap<String, u32>,
    unhealthy: Vec<String>,
    /// Containers that crash again whenever they are (re)started.
    broken: Vec<String>,
}

/// Inspections derived from the [`FakeRuntime`]'s state: running containers
/// are healthy unless marked otherwise; "broken" ones exit again with code 1.
#[derive(Debug)]
pub struct FakeDiagnostics {
    runtime: Arc<FakeRuntime>,
    state: Mutex<DiagState>,
}

impl FakeDiagnostics {
    pub fn over(runtime: Arc<FakeRuntime>) -> Self {
        Self {
            runtime,
            state: Mutex::new(DiagState::default()),
        }
    }

    pub fn set_logs(&self, name: &str, lines: &[&str]) {
        lock(&self.state)
            .logs
            .insert(name.into(), lines.iter().map(|s| s.to_string()).collect());
    }

    pub fn set_restarts(&self, name: &str, n: u32) {
        lock(&self.state).restarts.insert(name.into(), n);
    }

    pub fn set_unhealthy(&self, name: &str, unhealthy: bool) {
        let mut s = lock(&self.state);
        s.unhealthy.retain(|n| n != name);
        if unhealthy {
            s.unhealthy.push(name.into());
        }
    }

    /// The container keeps failing whatever is done to it.
    pub fn set_broken(&self, name: &str, broken: bool) {
        let mut s = lock(&self.state);
        s.broken.retain(|n| n != name);
        if broken {
            s.broken.push(name.into());
        }
    }
}

impl ContainerDiagnostics for FakeDiagnostics {
    fn inspection(&self, id: &ContainerId) -> Result<ContainerInspection, RuntimeError> {
        let c = self
            .runtime
            .container(id)?
            .ok_or_else(|| RuntimeError::NotFound(format!("No such container: {id}")))?;
        let s = lock(&self.state);
        let broken = s.broken.contains(&c.name);
        let state = if broken {
            ContainerState::Exited
        } else {
            c.state.clone()
        };
        let running = state == ContainerState::Running;
        let health = if s.unhealthy.contains(&c.name) {
            HealthStatus::Unhealthy
        } else if running {
            HealthStatus::Healthy
        } else {
            HealthStatus::None
        };
        Ok(ContainerInspection {
            container_id: c.id.clone(),
            container_name: c.name.clone(),
            image: c.image.clone(),
            running,
            exit_code: if running {
                None
            } else {
                Some(if broken { 1 } else { 0 })
            },
            state,
            restart_count: s.restarts.get(&c.name).copied().unwrap_or(0),
            oom_killed: false,
            health_status: health,
            health_failing_streak: 0,
            last_health_output: None,
            started_at: None,
            finished_at: None,
            restart_policy: "on-failure".into(),
            engine_error: None,
            compose_service: None,
        })
    }

    fn logs(&self, id: &ContainerId, query: LogQuery) -> Result<ContainerLogs, RuntimeError> {
        let c = self
            .runtime
            .container(id)?
            .ok_or_else(|| RuntimeError::NotFound(format!("No such container: {id}")))?;
        let lines = lock(&self.state)
            .logs
            .get(&c.name)
            .cloned()
            .unwrap_or_default();
        let skip = lines.len().saturating_sub(query.tail);
        Ok(ContainerLogs {
            container_id: c.id,
            retrieved_at: SystemTime::UNIX_EPOCH,
            truncated: skip > 0,
            log_lines: lines[skip..].to_vec(),
            error: None,
        })
    }

    fn stats(&self, id: &ContainerId) -> Result<ContainerStats, RuntimeError> {
        Ok(ContainerStats {
            container_id: id.clone(),
            cpu_percent: 1.5,
            memory_usage_bytes: 64 << 20,
            memory_limit_bytes: 512 << 20,
            memory_percent: 12.5,
            pids: 3,
        })
    }
}

/// Records calls; answers with a scripted result.
#[derive(Debug, Default)]
pub struct FakeTelephony {
    placed: Mutex<Vec<(CallId, String)>>,
    hung_up: Mutex<Vec<String>>,
    fail_with: Mutex<Option<TelephonyError>>,
}

impl FakeTelephony {
    pub fn fail_next(&self, e: TelephonyError) {
        *lock(&self.fail_with) = Some(e);
    }

    pub fn placed(&self) -> Vec<(CallId, String)> {
        lock(&self.placed).clone()
    }

    pub fn hung_up(&self) -> Vec<String> {
        lock(&self.hung_up).clone()
    }
}

impl Telephony for FakeTelephony {
    fn place_call(
        &self,
        call_id: &CallId,
        to: &PhoneNumber,
        _: u32,
        _: u32,
    ) -> Result<PlacedCall, TelephonyError> {
        if let Some(e) = lock(&self.fail_with).take() {
            return Err(e);
        }
        let mut placed = lock(&self.placed);
        placed.push((call_id.clone(), to.as_e164().to_owned()));
        Ok(PlacedCall {
            provider_call_id: format!("CA{:032}", placed.len()),
            status: CallStatus::Queued,
        })
    }

    fn hang_up(&self, provider_call_id: &str) -> Result<(), TelephonyError> {
        lock(&self.hung_up).push(provider_call_id.to_owned());
        Ok(())
    }

    fn describe(&self) -> String {
        "fake telephony".into()
    }
}

/// The test's end of one model session.
#[derive(Debug)]
pub struct ModelSide {
    pub setup: VoiceSetup,
    /// What the conversation sent the model.
    pub from_conversation: Receiver<ModelInput>,
    /// What the "model" says.
    pub to_conversation: SyncSender<ModelOutput>,
}

/// A voice model whose sessions the test drives.
#[derive(Debug, Default)]
pub struct FakeVoiceModel {
    sessions: Mutex<Vec<ModelSide>>,
}

impl FakeVoiceModel {
    /// The oldest session not yet taken by the test.
    pub fn take_session(&self) -> Option<ModelSide> {
        let mut s = lock(&self.sessions);
        (!s.is_empty()).then(|| s.remove(0))
    }
}

impl VoiceModel for FakeVoiceModel {
    fn connect(&self, setup: VoiceSetup) -> Result<ModelLink, VoiceModelError> {
        let (in_tx, in_rx) = sync_channel(1000);
        let (out_tx, out_rx) = sync_channel(1000);
        lock(&self.sessions).push(ModelSide {
            setup,
            from_conversation: in_rx,
            to_conversation: out_tx,
        });
        Ok(ModelLink {
            input: in_tx,
            output: out_rx,
        })
    }

    fn describe(&self) -> String {
        "fake voice model".into()
    }
}
