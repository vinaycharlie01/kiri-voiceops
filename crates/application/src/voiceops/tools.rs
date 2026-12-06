//! The agent's tools: typed declarations for the model, and their dispatch.
//!
//! Read-only tools answer from Docker directly. The state-changing tools
//! (`restart_container`, `start_container`, `stop_container`) never act:
//! they create an approval and return the read-back. Only
//! `confirm_action`, after the owner's answer is heard and classified in
//! Rust, executes, and it returns the *verified* result.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use kai_domain::voiceops::{
    ApprovalId, ApprovalStatus, ContainerDiagnostics, CostEstimate, CostRates, DependencyHealth,
    LogQuery, Operation, ParamKind, RestrictionKind, ToolCall, ToolParam, ToolSpec, ToolValue,
    dependencies_of,
};
use kai_domain::{ContainerRuntime, ContainerState};

use super::executor::{ActionReport, Executor};
use super::investigation::redact;
use super::records::Records;
use super::safety::{Confirmation, Guard, Requester, classify};

/// What a tool may ask of the conversation it runs in.
pub trait ConversationHooks: Send + Sync {
    /// What the owner said since `since` (waits briefly for transcription).
    fn heard_since(&self, since: SystemTime) -> String;
    /// Ask the channel to end the conversation after playback.
    fn end_conversation(&self);
    /// This conversation's usage so far (it joins the incident's at the end).
    fn usage_so_far(&self) -> kai_domain::voiceops::IncidentUsage {
        kai_domain::voiceops::IncidentUsage::default()
    }
}

fn container_param() -> ToolParam {
    ToolParam {
        name: "container",
        kind: ParamKind::String,
        description: "Container name (or part of it), e.g. payment-service",
        required: true,
    }
}

/// The tool declarations sent to the model.
pub fn specs() -> Vec<ToolSpec> {
    let change = |name, description| ToolSpec {
        name,
        description,
        params: vec![container_param()],
    };
    vec![
        ToolSpec {
            name: "get_incident",
            description: "The current incident: affected container, severity, evidence, investigation facts and hypotheses, restrictions, and recovery state.",
            params: vec![],
        },
        ToolSpec {
            name: "list_containers",
            description: "All containers with their state and health.",
            params: vec![],
        },
        ToolSpec {
            name: "inspect_container",
            description: "Status, running, exit code, restart count, health, start/finish times of one container.",
            params: vec![container_param()],
        },
        ToolSpec {
            name: "get_container_logs",
            description: "Recent log lines of one container (bounded, credentials redacted).",
            params: vec![
                container_param(),
                ToolParam {
                    name: "lines",
                    kind: ParamKind::Integer,
                    description: "How many recent lines (1-100, default 30)",
                    required: false,
                },
                ToolParam {
                    name: "since_minutes",
                    kind: ParamKind::Integer,
                    description: "Only lines from the last N minutes",
                    required: false,
                },
            ],
        },
        ToolSpec {
            name: "get_container_stats",
            description: "Current CPU and memory use of a running container.",
            params: vec![container_param()],
        },
        ToolSpec {
            name: "get_container_health",
            description: "Health check status, failing streak and last health check output.",
            params: vec![container_param()],
        },
        ToolSpec {
            name: "get_docker_events",
            description: "Recent Docker container events (die, start, health_status…) seen by Kiri.",
            params: vec![ToolParam {
                name: "minutes",
                kind: ParamKind::Integer,
                description: "Look back this many minutes (default 10)",
                required: false,
            }],
        },
        change(
            "restart_container",
            "Request approval to restart a container. Does NOT restart: returns a read-back sentence to say to the owner and an approval_id.",
        ),
        change(
            "start_container",
            "Request approval to start a stopped container. Does NOT start it: returns a read-back and approval_id.",
        ),
        change(
            "stop_container",
            "Request approval to stop a container. Does NOT stop it: returns a read-back and approval_id.",
        ),
        ToolSpec {
            name: "confirm_action",
            description: "Call right after the owner answers the read-back. Kiri checks their answer itself; if it was a clear yes, executes the operation and returns the verified result.",
            params: vec![ToolParam {
                name: "approval_id",
                kind: ParamKind::String,
                description: "The approval_id returned by the request",
                required: true,
            }],
        },
        ToolSpec {
            name: "add_restriction",
            description: "Record a safety restriction the owner states (e.g. 'don't touch postgres'). Enforced by Kiri for this incident on every channel.",
            params: vec![
                ToolParam {
                    name: "kind",
                    kind: ParamKind::OneOf(vec![
                        "protect_container",
                        "deny_operation",
                        "only_container",
                        "read_only",
                    ]),
                    description: "protect_container: never modify target; deny_operation: target is restart/start/stop; only_container: only target may be changed; read_only: no changes",
                    required: true,
                },
                ToolParam {
                    name: "target",
                    kind: ParamKind::String,
                    description: "Container name, or operation for deny_operation (empty for read_only)",
                    required: false,
                },
            ],
        },
        ToolSpec {
            name: "list_restrictions",
            description: "Active safety restrictions for this conversation's incident.",
            params: vec![],
        },
        ToolSpec {
            name: "end_conversation",
            description: "End the call after your final sentence, when the owner is done.",
            params: vec![],
        },
    ]
}

pub struct Toolbox {
    records: Arc<Records>,
    runtime: Arc<dyn ContainerRuntime>,
    diagnostics: Arc<dyn ContainerDiagnostics>,
    guard: Arc<Guard>,
    executor: Arc<Executor>,
    cost_rates: CostRates,
}

impl std::fmt::Debug for Toolbox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Toolbox").finish_non_exhaustive()
    }
}

fn error(message: impl Into<String>) -> ToolValue {
    ToolValue::map([
        ("status", ToolValue::str("error")),
        ("error", ToolValue::str(message)),
    ])
}

fn opt_time(t: Option<SystemTime>, now: SystemTime) -> ToolValue {
    match t.and_then(|t| now.duration_since(t).ok()) {
        Some(d) => ToolValue::str(format!("{} seconds ago", d.as_secs())),
        None => ToolValue::Null,
    }
}

pub fn report_value(r: &ActionReport) -> ToolValue {
    ToolValue::map([
        (
            "status",
            ToolValue::str(if r.verified {
                "recovered"
            } else {
                "not_recovered"
            }),
        ),
        ("operation", ToolValue::str(r.operation.verb())),
        ("container", ToolValue::str(&r.container)),
        ("verified", ToolValue::Bool(r.verified)),
        ("verdict", ToolValue::str(&r.verdict)),
        (
            "before",
            r.before.clone().map_or(ToolValue::Null, ToolValue::Str),
        ),
        (
            "after",
            r.after.clone().map_or(ToolValue::Null, ToolValue::Str),
        ),
        ("duration_ms", ToolValue::Int(r.duration_ms as i64)),
        (
            "instruction",
            ToolValue::str(if r.verified {
                "Tell the owner the verified result."
            } else {
                "Tell the owner honestly that recovery was NOT verified, and why."
            }),
        ),
    ])
}

impl Toolbox {
    pub fn new(
        records: Arc<Records>,
        runtime: Arc<dyn ContainerRuntime>,
        diagnostics: Arc<dyn ContainerDiagnostics>,
        guard: Arc<Guard>,
        executor: Arc<Executor>,
    ) -> Self {
        Self {
            records,
            runtime,
            diagnostics,
            guard,
            executor,
            cost_rates: CostRates::default(),
        }
    }

    /// Rates for the per-incident cost estimate in `get_incident`.
    pub fn with_cost_rates(mut self, rates: CostRates) -> Self {
        self.cost_rates = rates;
        self
    }

    /// The incident container's Compose neighbours, as the model hears them.
    fn dependency_value(&self, container_id: &kai_domain::ContainerId) -> ToolValue {
        let Ok(all) = self.runtime.list_containers(true) else {
            return ToolValue::Null;
        };
        let Some(target) = all.iter().find(|c| &c.id == container_id) else {
            return ToolValue::Null;
        };
        let d = dependencies_of(target, &all);
        ToolValue::map([
            (
                "depends_on",
                ToolValue::strings(
                    d.upstream
                        .iter()
                        .map(|c| format!("{} ({})", c.name, DependencyHealth::of(c).label())),
                ),
            ),
            (
                "needed_by",
                ToolValue::strings(
                    d.downstream
                        .iter()
                        .map(|c| format!("{} ({})", c.name, DependencyHealth::of(c).label())),
                ),
            ),
            (
                "declared_but_missing",
                ToolValue::strings(d.missing.clone()),
            ),
        ])
    }

    pub fn dispatch(
        &self,
        who: &Requester,
        call: &ToolCall,
        hooks: &dyn ConversationHooks,
    ) -> ToolValue {
        let container = || {
            call.arg_str("container")
                .ok_or("the container argument is required")
        };
        match call.name.as_str() {
            "get_incident" => self.incident(who, hooks),
            "list_containers" => self.list(),
            "inspect_container" | "get_container_health" => match container() {
                Ok(c) => self.inspect(c, call.name == "get_container_health"),
                Err(e) => error(e),
            },
            "get_container_logs" => match container() {
                Ok(c) => self.logs(c, call.arg_i64("lines"), call.arg_i64("since_minutes")),
                Err(e) => error(e),
            },
            "get_container_stats" => match container() {
                Ok(c) => self.stats(c),
                Err(e) => error(e),
            },
            "get_docker_events" => self.events(call.arg_i64("minutes")),
            "restart_container" | "start_container" | "stop_container" => {
                let op = Operation::parse(&call.name).expect("names map to operations");
                match container() {
                    Ok(c) => self.request(who, op, c),
                    Err(e) => error(e),
                }
            }
            "confirm_action" => match call.arg_str("approval_id").and_then(ApprovalId::new) {
                Some(id) => self.confirm(who, &id, hooks),
                None => error("approval_id is required"),
            },
            "add_restriction" => self.restrict(who, call),
            "list_restrictions" => ToolValue::List(
                self.records
                    .restrictions_for(who.incident.as_ref())
                    .iter()
                    .map(|r| ToolValue::str(r.kind.describe()))
                    .collect(),
            ),
            "end_conversation" => {
                hooks.end_conversation();
                ToolValue::map([("status", ToolValue::str("ending after your last sentence"))])
            }
            other => error(format!("unknown tool {other}; no such operation exists")),
        }
    }

    fn incident(&self, who: &Requester, hooks: &dyn ConversationHooks) -> ToolValue {
        let Some(i) = who
            .incident
            .as_ref()
            .and_then(|id| self.records.incident(id))
        else {
            let open: Vec<ToolValue> = self
                .records
                .incidents()
                .into_iter()
                .filter(|i| i.is_open())
                .take(5)
                .map(|i| {
                    ToolValue::str(format!(
                        "{} [{}] {}",
                        i.container_name,
                        i.severity.label(),
                        i.description
                    ))
                })
                .collect();
            return ToolValue::map([
                ("incident", ToolValue::Null),
                ("open_incidents", ToolValue::List(open)),
            ]);
        };
        let inv = i.investigation.as_ref();
        ToolValue::map([
            ("incident_id", ToolValue::str(i.id.as_str())),
            ("container", ToolValue::str(&i.container_name)),
            ("severity", ToolValue::str(i.severity.label())),
            ("stage", ToolValue::str(i.stage.label())),
            ("description", ToolValue::str(&i.description)),
            (
                "evidence",
                ToolValue::strings(i.evidence.iter().map(|e| redact(e))),
            ),
            (
                "facts",
                ToolValue::strings(inv.map(|v| v.facts.clone()).unwrap_or_default()),
            ),
            (
                "hypotheses",
                ToolValue::strings(inv.map(|v| v.hypotheses.clone()).unwrap_or_default()),
            ),
            (
                "suggested_action",
                inv.and_then(|v| v.suggested_action.clone())
                    .map_or(ToolValue::Null, ToolValue::Str),
            ),
            ("recovery", ToolValue::str(i.recovery.label())),
            ("dependencies", self.dependency_value(&i.container_id)),
            ("cost_estimate", {
                // Saved usage plus this conversation's, still running.
                let mut usage = i.usage;
                usage.add(&hooks.usage_so_far());
                ToolValue::str(CostEstimate::new(usage, &self.cost_rates).describe())
            }),
            (
                "restrictions",
                ToolValue::strings(
                    self.records
                        .restrictions_for(Some(&i.id))
                        .iter()
                        .map(|r| r.kind.describe()),
                ),
            ),
        ])
    }

    fn list(&self) -> ToolValue {
        match self.runtime.list_containers(true) {
            Ok(list) => ToolValue::List(
                list.iter()
                    .map(|c| {
                        ToolValue::map([
                            ("name", ToolValue::str(&c.name)),
                            ("state", ToolValue::str(c.state.label())),
                            ("status", ToolValue::str(&c.status)),
                            ("image", ToolValue::str(&c.image)),
                        ])
                    })
                    .collect(),
            ),
            Err(e) => error(format!("Docker is not reachable: {e}")),
        }
    }

    fn inspect(&self, target: &str, health_only: bool) -> ToolValue {
        let c = match self.guard.resolve(target) {
            Ok(c) => c,
            Err(e) => return error(e),
        };
        let i = match self.diagnostics.inspection(&c.id) {
            Ok(i) => i,
            Err(e) => return error(e.to_string()),
        };
        let now = self.records.now();
        let health = [
            ("health_status", ToolValue::str(i.health_status.label())),
            (
                "failing_streak",
                ToolValue::Int(i64::from(i.health_failing_streak)),
            ),
            (
                "last_health_output",
                i.last_health_output
                    .clone()
                    .map(|o| redact(&o))
                    .map_or(ToolValue::Null, ToolValue::Str),
            ),
        ];
        if health_only {
            return ToolValue::map(
                std::iter::once(("container_name", ToolValue::str(&i.container_name)))
                    .chain(health),
            );
        }
        ToolValue::map(
            [
                ("container_id", ToolValue::str(i.container_id.short())),
                ("container_name", ToolValue::str(&i.container_name)),
                ("image", ToolValue::str(&i.image)),
                ("status", ToolValue::str(i.state.label())),
                ("running", ToolValue::Bool(i.running)),
                (
                    "exit_code",
                    i.exit_code.map_or(ToolValue::Null, ToolValue::Int),
                ),
                ("restart_count", ToolValue::Int(i64::from(i.restart_count))),
                ("oom_killed", ToolValue::Bool(i.oom_killed)),
                ("restart_policy", ToolValue::str(&i.restart_policy)),
                ("started_at", opt_time(i.started_at, now)),
                ("finished_at", opt_time(i.finished_at, now)),
            ]
            .into_iter()
            .chain(health),
        )
    }

    fn logs(&self, target: &str, lines: Option<i64>, since_minutes: Option<i64>) -> ToolValue {
        let c = match self.guard.resolve(target) {
            Ok(c) => c,
            Err(e) => return error(e),
        };
        let tail = lines.unwrap_or(30).clamp(1, 100) as usize;
        let since = since_minutes
            .filter(|m| *m > 0)
            .map(|m| self.records.now() - Duration::from_secs(m.min(24 * 60) as u64 * 60));
        match self.diagnostics.logs(&c.id, LogQuery { tail, since }) {
            Ok(l) => ToolValue::map([
                ("container_id", ToolValue::str(l.container_id.short())),
                ("container_name", ToolValue::str(&c.name)),
                (
                    "log_lines",
                    ToolValue::strings(l.log_lines.iter().map(|x| redact(x))),
                ),
                ("truncated", ToolValue::Bool(l.truncated)),
                ("error", l.error.map_or(ToolValue::Null, ToolValue::Str)),
            ]),
            Err(e) => error(e.to_string()),
        }
    }

    fn stats(&self, target: &str) -> ToolValue {
        let c = match self.guard.resolve(target) {
            Ok(c) => c,
            Err(e) => return error(e),
        };
        if c.state != ContainerState::Running {
            return error(format!("{} is {}; it has no live stats", c.name, c.state));
        }
        match self.diagnostics.stats(&c.id) {
            Ok(s) => ToolValue::map([
                ("container_name", ToolValue::str(&c.name)),
                ("cpu_percent", ToolValue::Float(s.cpu_percent)),
                (
                    "memory_mib",
                    ToolValue::Int((s.memory_usage_bytes / (1 << 20)) as i64),
                ),
                (
                    "memory_limit_mib",
                    ToolValue::Int((s.memory_limit_bytes / (1 << 20)) as i64),
                ),
                ("memory_percent", ToolValue::Float(s.memory_percent)),
                ("pids", ToolValue::Int(s.pids as i64)),
            ]),
            Err(e) => error(e.to_string()),
        }
    }

    fn events(&self, minutes: Option<i64>) -> ToolValue {
        let minutes = minutes.unwrap_or(10).clamp(1, 120) as u64;
        let now = self.records.now();
        let events = self
            .records
            .events_since(now - Duration::from_secs(minutes * 60), 40);
        ToolValue::List(
            events
                .iter()
                .map(|e| {
                    ToolValue::str(format!(
                        "{} s ago: {} {}",
                        now.duration_since(e.at).map_or(0, |d| d.as_secs()),
                        e.container_name,
                        e.action
                    ))
                })
                .collect(),
        )
    }

    fn request(&self, who: &Requester, op: Operation, target: &str) -> ToolValue {
        match self.guard.request(who, op, target) {
            Ok(a) => {
                if let Some(id) = &who.incident {
                    let now = self.records.now();
                    self.records.update_incident(id, |i| {
                        let _ = i.advance(
                            kai_domain::voiceops::IncidentStage::ApprovalRequested,
                            now,
                            a.readback.clone(),
                        );
                    });
                }
                ToolValue::map([
                    ("status", ToolValue::str("approval_required")),
                    ("approval_id", ToolValue::str(a.id.as_str())),
                    ("readback", ToolValue::str(&a.readback)),
                    (
                        "expires_in_seconds",
                        ToolValue::Int(
                            a.expires_at
                                .duration_since(a.requested_at)
                                .map_or(0, |d| d.as_secs() as i64),
                        ),
                    ),
                    ("owner_pin_required", ToolValue::Bool(a.requires_owner_pin)),
                    (
                        "instruction",
                        ToolValue::str(if a.requires_owner_pin {
                            "Say the readback to the owner exactly. Only the owner PIN typed on the keypad (then the hash key) approves this; never ask for it aloud. Wait: Kiri tells you when the PIN is verified, then call confirm_action. Do not say it is done."
                        } else {
                            "Say the readback to the owner exactly, then wait for their answer, then call confirm_action. Do not say it is done."
                        }),
                    ),
                ])
            }
            Err(why) => ToolValue::map([
                ("status", ToolValue::str("refused")),
                ("reason", ToolValue::str(why)),
                (
                    "instruction",
                    ToolValue::str(
                        "Tell the owner it was refused and why. Do not retry another way.",
                    ),
                ),
            ]),
        }
    }

    /// The owner answered: classify, then execute and verify.
    pub fn confirm(
        &self,
        who: &Requester,
        id: &ApprovalId,
        hooks: &dyn ConversationHooks,
    ) -> ToolValue {
        let Some(a) = self.records.approval(id) else {
            return error(format!("no approval {id}"));
        };
        let heard = if a.status == ApprovalStatus::Pending {
            hooks.heard_since(a.requested_at)
        } else {
            String::new()
        };
        let answer = if a.status == ApprovalStatus::Approved {
            Confirmation::Affirmative
        } else {
            classify(&heard)
        };
        let decided = match self.guard.decide(who, id, answer, &heard) {
            Ok(d) => d,
            Err(e) => return error(e),
        };
        if decided.status == ApprovalStatus::Pending && decided.requires_owner_pin {
            return ToolValue::map([
                ("status", ToolValue::str("owner_pin_required")),
                (
                    "instruction",
                    ToolValue::str(
                        "A spoken yes is not enough for this action. Ask the owner to type the owner PIN on the phone keypad, then the hash key. Never ask them to say the PIN aloud, and never repeat digits. Kiri tells you when the PIN is verified.",
                    ),
                ),
            ]);
        }
        match decided.status {
            ApprovalStatus::Pending => ToolValue::map([
                ("status", ToolValue::str("needs_clarification")),
                ("heard", ToolValue::str(heard)),
                (
                    "instruction",
                    ToolValue::str(
                        "The answer was not a clear yes or no. Ask again plainly. On the phone they can also press 1 to approve or 2 to cancel.",
                    ),
                ),
            ]),
            ApprovalStatus::Denied => ToolValue::map([
                ("status", ToolValue::str("denied")),
                (
                    "instruction",
                    ToolValue::str("Acknowledge: nothing was changed."),
                ),
            ]),
            ApprovalStatus::Approved => self.run_approved(who, id),
            other => error(format!("approval is {}", other.label())),
        }
    }

    /// Runs an approval that is Approved (by voice, keypad or desktop button).
    pub fn run_approved(&self, who: &Requester, id: &ApprovalId) -> ToolValue {
        if let Some(incident) = &who.incident {
            let now = self.records.now();
            self.records.update_incident(incident, |i| {
                let _ = i.advance(
                    kai_domain::voiceops::IncidentStage::Approved,
                    now,
                    "owner approved",
                );
            });
        }
        match self.guard.begin_execution(who, id) {
            Ok((a, _container)) => {
                let report = self.executor.execute(&a);
                self.guard.finish_execution(id);
                report_value(&report)
            }
            Err(why) => ToolValue::map([
                ("status", ToolValue::str("refused")),
                ("reason", ToolValue::str(why)),
            ]),
        }
    }

    fn restrict(&self, who: &Requester, call: &ToolCall) -> ToolValue {
        let kind = call.arg_str("kind").unwrap_or("");
        let target = call.arg_str("target").unwrap_or("");
        match RestrictionKind::from_code(kind, target) {
            Some(k) if !matches!(&k, RestrictionKind::ProtectContainer(t) | RestrictionKind::OnlyContainer(t) if t.is_empty()) =>
            {
                let r = self.guard.add_restriction(who, k);
                ToolValue::map([
                    ("status", ToolValue::str("recorded")),
                    ("restriction", ToolValue::str(r.kind.describe())),
                    (
                        "instruction",
                        ToolValue::str("Confirm to the owner what will not be modified."),
                    ),
                ])
            }
            _ => error(
                "kind must be protect_container, deny_operation, only_container or read_only, with a target where needed",
            ),
        }
    }
}
