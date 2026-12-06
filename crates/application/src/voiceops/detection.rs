//! IncidentDetection: turns container signals into incident decisions.
//!
//! Pure and deterministic (time comes in with each observation), so every
//! rule is unit-tested: restart loops by sliding window or restart count,
//! OOM kills, unhealthy containers, one open incident per container
//! (later signals become evidence, possibly escalating it), a cooldown
//! after an incident closes, intentional stops ignored, and Kiri's own
//! recovery actions suppressed.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, SystemTime};

use kai_domain::ContainerId;
use kai_domain::voiceops::{IncidentId, Severity, name_matches};

use super::config::VoiceOpsConfig;

/// What happened to a container, from an engine event plus an inspection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Signal {
    /// The container's process ended.
    Died {
        exit_code: Option<i64>,
        oom: bool,
    },
    Unhealthy {
        output: Option<String>,
    },
    /// Someone asked for it to stop (`docker stop`/`kill`): its death is intended.
    StopRequested,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Observation {
    pub container_id: ContainerId,
    pub container_name: String,
    pub image: String,
    pub signal: Signal,
    pub at: SystemTime,
    /// Docker's RestartCount at the time.
    pub restart_count: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    Ignore(&'static str),
    Open {
        severity: Severity,
        description: String,
        evidence: Vec<String>,
    },
    Update {
        incident_id: IncidentId,
        evidence: Vec<String>,
        escalate_to: Option<Severity>,
        description: Option<String>,
    },
}

#[derive(Debug, Default)]
struct Track {
    deaths: VecDeque<SystemTime>,
    stop_requested_at: Option<SystemTime>,
    open: Option<IncidentId>,
    closed_at: Option<SystemTime>,
    suppressed_until: Option<SystemTime>,
}

#[derive(Debug)]
pub struct Detector {
    threshold: u32,
    window: Duration,
    cooldown: Duration,
    critical: Vec<String>,
    monitored: Vec<String>,
    ignored: Vec<String>,
    tracks: HashMap<ContainerId, Track>,
}

/// A stop within this long before a death makes the death intentional.
const INTENT_WINDOW: Duration = Duration::from_secs(20);

impl Detector {
    pub fn new(config: &VoiceOpsConfig) -> Self {
        Self {
            threshold: config.restart_threshold.max(1),
            window: config.restart_window,
            cooldown: config.incident_cooldown,
            critical: config.critical_containers.clone(),
            monitored: config.monitored_containers.clone(),
            ignored: config.ignored_containers.clone(),
            tracks: HashMap::new(),
        }
    }

    /// The incident this detector considers open for a container.
    pub fn opened(&mut self, container: &ContainerId, incident: IncidentId) {
        self.tracks.entry(container.clone()).or_default().open = Some(incident);
    }

    /// The container's incident closed: start the cooldown.
    pub fn closed(&mut self, container: &ContainerId, at: SystemTime) {
        let t = self.tracks.entry(container.clone()).or_default();
        t.open = None;
        t.closed_at = Some(at);
        t.deaths.clear();
    }

    /// Kiri itself is acting on the container until `until`: its deaths are expected.
    pub fn suppress(&mut self, container: &ContainerId, until: SystemTime) {
        let t = self.tracks.entry(container.clone()).or_default();
        t.suppressed_until = Some(until);
        t.deaths.clear();
    }

    fn is_critical(&self, name: &str, image: &str) -> bool {
        self.critical.iter().any(|c| name_matches(c, name, image))
    }

    pub fn observe(&mut self, o: Observation) -> Decision {
        if self
            .ignored
            .iter()
            .any(|i| kai_domain::voiceops::name_matches_strictly(i, &o.container_name, &o.image))
        {
            return Decision::Ignore("an ignored container (Kiri itself)");
        }
        if !self.monitored.is_empty()
            && !self
                .monitored
                .iter()
                .any(|m| name_matches(m, &o.container_name, &o.image))
        {
            return Decision::Ignore("not a monitored container");
        }
        let critical_container = self.is_critical(&o.container_name, &o.image);
        let (threshold, window, cooldown) = (self.threshold, self.window, self.cooldown);
        let t = self.tracks.entry(o.container_id.clone()).or_default();
        if t.suppressed_until.is_some_and(|until| o.at < until) {
            return Decision::Ignore("Kiri is acting on this container");
        }
        let name = &o.container_name;
        match o.signal {
            Signal::StopRequested => {
                t.stop_requested_at = Some(o.at);
                Decision::Ignore("stop requested")
            }
            Signal::Died { exit_code, oom } => {
                let intended = t
                    .stop_requested_at
                    .is_some_and(|s| o.at.duration_since(s).unwrap_or_default() <= INTENT_WINDOW);
                if intended && !oom {
                    return Decision::Ignore("stopped on purpose");
                }
                if exit_code == Some(0) && !oom {
                    return Decision::Ignore("clean exit");
                }
                t.deaths.push_back(o.at);
                while t
                    .deaths
                    .front()
                    .is_some_and(|d| o.at.duration_since(*d).unwrap_or_default() > window)
                {
                    t.deaths.pop_front();
                }
                let deaths = t.deaths.len() as u32;
                let looping = deaths >= threshold || o.restart_count >= threshold;
                let exited = exit_code.map_or_else(|| "crashed".to_owned(), |c| format!("exited with code {c}"));
                let mut evidence = vec![format!(
                    "{name} {exited} ({deaths} failure{} in the last {} min; restart count {})",
                    if deaths == 1 { "" } else { "s" },
                    window.as_secs().div_ceil(60),
                    o.restart_count
                )];
                if oom {
                    evidence.push(format!(
                        "{name} was killed by the kernel for running out of memory (OOM)"
                    ));
                }
                let severity = if oom || looping {
                    Severity::Critical
                } else {
                    Severity::Warning
                };
                let description = if oom {
                    format!("{name} was OOM-killed")
                } else if looping {
                    format!(
                        "{name} is repeatedly crashing ({deaths} failures, restart count {})",
                        o.restart_count
                    )
                } else {
                    match exit_code {
                        Some(c) => format!("{name} exited unexpectedly with code {c}"),
                        None => format!("{name} crashed and was restarted by Docker"),
                    }
                };
                Self::decide(t, cooldown, o.at, severity, description, evidence)
            }
            Signal::Unhealthy { output } => {
                let mut evidence = vec![format!("{name} failed its health check")];
                if let Some(out) = output {
                    evidence.push(format!("health check output: {out}"));
                }
                let severity = if critical_container {
                    Severity::Critical
                } else {
                    Severity::Warning
                };
                Self::decide(
                    t,
                    cooldown,
                    o.at,
                    severity,
                    format!("{name} is unhealthy"),
                    evidence,
                )
            }
        }
    }

    fn decide(
        t: &mut Track,
        cooldown: Duration,
        at: SystemTime,
        severity: Severity,
        description: String,
        evidence: Vec<String>,
    ) -> Decision {
        if let Some(open) = &t.open {
            return Decision::Update {
                incident_id: open.clone(),
                evidence,
                escalate_to: Some(severity),
                description: (severity == Severity::Critical).then_some(description),
            };
        }
        if t.closed_at
            .is_some_and(|c| at.duration_since(c).unwrap_or_default() < cooldown)
        {
            return Decision::Ignore("incident cooldown");
        }
        Decision::Open {
            severity,
            description,
            evidence,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> VoiceOpsConfig {
        VoiceOpsConfig {
            restart_threshold: 3,
            critical_containers: vec!["payment".into()],
            ..VoiceOpsConfig::default()
        }
    }

    fn t(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000 + secs)
    }

    fn obs(name: &str, signal: Signal, at: SystemTime, restarts: u32) -> Observation {
        Observation {
            container_id: ContainerId::new(name).unwrap(),
            container_name: name.into(),
            image: "busybox".into(),
            signal,
            at,
            restart_count: restarts,
        }
    }

    fn died(code: i64) -> Signal {
        Signal::Died {
            exit_code: Some(code),
            oom: false,
        }
    }

    #[test]
    fn a_single_crash_is_a_warning_and_a_loop_escalates_the_same_incident() {
        let mut d = Detector::new(&config());
        let first = d.observe(obs("inventory", died(1), t(0), 0));
        let Decision::Open { severity, .. } = first else {
            panic!("{first:?}")
        };
        assert_eq!(severity, Severity::Warning);
        let id = IncidentId::new("inc-1").unwrap();
        d.opened(&ContainerId::new("inventory").unwrap(), id.clone());
        d.observe(obs("inventory", died(1), t(5), 1));
        let third = d.observe(obs("inventory", died(1), t(10), 2));
        match third {
            Decision::Update {
                incident_id,
                escalate_to,
                ..
            } => {
                assert_eq!(incident_id, id, "same failure, same incident");
                assert_eq!(escalate_to, Some(Severity::Critical));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_restart_count_alone_reveals_a_loop() {
        let mut d = Detector::new(&config());
        let Decision::Open { severity, .. } = d.observe(obs("api", died(1), t(0), 7)) else {
            panic!()
        };
        assert_eq!(severity, Severity::Critical);
    }

    #[test]
    fn deaths_outside_the_window_do_not_count() {
        let mut d = Detector::new(&VoiceOpsConfig {
            restart_threshold: 2,
            restart_window: Duration::from_secs(60),
            ..VoiceOpsConfig::default()
        });
        let id = ContainerId::new("api").unwrap();
        d.observe(obs("api", died(1), t(0), 0));
        d.opened(&id, IncidentId::new("i").unwrap());
        let Decision::Update { escalate_to, .. } = d.observe(obs("api", died(1), t(120), 0)) else {
            panic!()
        };
        assert_eq!(escalate_to, Some(Severity::Warning));
    }

    #[test]
    fn intentional_stops_and_clean_exits_are_not_incidents() {
        let mut d = Detector::new(&config());
        d.observe(obs("web", Signal::StopRequested, t(0), 0));
        assert!(matches!(
            d.observe(obs("web", died(143), t(2), 0)),
            Decision::Ignore(_)
        ));
        assert!(matches!(
            d.observe(obs("job", died(0), t(2), 0)),
            Decision::Ignore(_)
        ));
    }

    #[test]
    fn oom_is_critical_even_once() {
        let mut d = Detector::new(&config());
        let Decision::Open {
            severity, evidence, ..
        } = d.observe(obs(
            "worker",
            Signal::Died {
                exit_code: Some(137),
                oom: true,
            },
            t(0),
            0,
        ))
        else {
            panic!()
        };
        assert_eq!(severity, Severity::Critical);
        assert!(evidence.iter().any(|e| e.contains("OOM")));
    }

    #[test]
    fn unhealthy_severity_depends_on_the_critical_list() {
        let mut d = Detector::new(&config());
        let u = || Signal::Unhealthy { output: None };
        let Decision::Open { severity, .. } = d.observe(obs("payment-service", u(), t(0), 0))
        else {
            panic!()
        };
        assert_eq!(severity, Severity::Critical);
        let Decision::Open { severity, .. } = d.observe(obs("inventory", u(), t(0), 0)) else {
            panic!()
        };
        assert_eq!(severity, Severity::Warning);
    }

    #[test]
    fn cooldown_after_close_and_suppression_during_kiris_own_action() {
        let mut d = Detector::new(&config());
        let id = ContainerId::new("api").unwrap();
        d.opened(&id, IncidentId::new("i").unwrap());
        d.closed(&id, t(0));
        assert_eq!(
            d.observe(obs("api", died(1), t(30), 0)),
            Decision::Ignore("incident cooldown")
        );
        assert!(matches!(
            d.observe(obs("api", died(1), t(600), 0)),
            Decision::Open { .. }
        ));
        d.suppress(&id, t(700));
        assert_eq!(
            d.observe(obs("api", died(137), t(650), 0)),
            Decision::Ignore("Kiri is acting on this container")
        );
    }

    #[test]
    fn kiri_never_watches_its_own_containers() {
        let mut d = Detector::new(&VoiceOpsConfig {
            ignored_containers: vec!["kiri-voiceops-server".into()],
            ..config()
        });
        assert!(matches!(
            d.observe(obs("kiri-voiceops-server-1", died(1), t(0), 9)),
            Decision::Ignore(_)
        ));
        assert!(matches!(
            d.observe(obs("payment-service", died(1), t(0), 9)),
            Decision::Open { .. }
        ));
    }

    #[test]
    fn unmonitored_containers_are_ignored() {
        let mut d = Detector::new(&VoiceOpsConfig {
            monitored_containers: vec!["payment".into()],
            ..config()
        });
        assert!(matches!(
            d.observe(obs("other", died(1), t(0), 9)),
            Decision::Ignore(_)
        ));
        assert!(matches!(
            d.observe(obs("payment-service", died(1), t(0), 9)),
            Decision::Open { .. }
        ));
    }
}
