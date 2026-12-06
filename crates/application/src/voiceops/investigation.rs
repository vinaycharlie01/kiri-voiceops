//! IncidentInvestigation / Troubleshooting: gathers real Docker facts about
//! a failing container and derives evidence-based hypotheses.
//!
//! Facts are things Docker reported. Hypotheses are inferences and are
//! worded as such ("may", "likely"). A dependency mentioned in the logs is
//! checked against the actual container, so a running database is reported
//! as running, not blamed.

use std::time::{Duration, SystemTime};

use kai_domain::voiceops::{
    ContainerInspection, ContainerStats, DependencyHealth, HealthStatus, Investigation,
    dependencies_of,
};
use kai_domain::{Container, ContainerState, ExitDiagnostics};

use super::records::ObservedEvent;

/// Masks values that look like credentials in a log line.
pub fn redact(line: &str) -> String {
    const KEYS: [&str; 9] = [
        "password",
        "passwd",
        "pwd",
        "secret",
        "token",
        "apikey",
        "api_key",
        "authorization",
        "access_key",
    ];
    let mut out = String::with_capacity(line.len());
    let lower = line.to_ascii_lowercase();
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < line.len() {
        let rest_lower = &lower[i..];
        let key = KEYS.iter().find(|k| rest_lower.starts_with(*k));
        if let Some(k) = key {
            let mut j = i + k.len();
            // Skip to a separator: key=value, key: value, "key":"value".
            while j < line.len() && matches!(bytes[j], b'"' | b'\'' | b' ' | b'_' | b'-') {
                j += 1;
            }
            if j < line.len() && matches!(bytes[j], b'=' | b':') {
                j += 1;
                while j < line.len() && matches!(bytes[j], b' ' | b'"' | b'\'') {
                    j += 1;
                }
                // Keep "Bearer " visible, mask what follows.
                if lower[j..].starts_with("bearer ") {
                    j += 7;
                }
                let end = line[j..]
                    .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';' | '&'))
                    .map_or(line.len(), |e| j + e);
                out.push_str(&line[i..j]);
                out.push_str("[REDACTED]");
                i = end;
                continue;
            }
        }
        let ch = line[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    // Connection strings: scheme://user:password@host
    if let Some(at) = out.find('@')
        && let Some(scheme) = out[..at].find("://")
    {
        let creds = &out[scheme + 3..at];
        if let Some(colon) = creds.find(':') {
            let start = scheme + 3 + colon + 1;
            out.replace_range(start..at, "[REDACTED]");
        }
    }
    out
}

/// A known failure pattern in log text.
struct Pattern {
    needles: &'static [&'static str],
    hypothesis: &'static str,
}

const PATTERNS: [Pattern; 9] = [
    Pattern {
        needles: &[
            "connection timeout",
            "connection timed out",
            "timed out",
            "timeout",
        ],
        hypothesis: "a dependency is not answering in time (connection timeout)",
    },
    Pattern {
        needles: &["connection refused", "econnrefused"],
        hypothesis: "a dependency refused the connection (not listening, or the wrong host/port)",
    },
    Pattern {
        needles: &[
            "no such host",
            "name resolution",
            "could not resolve",
            "unknown host",
        ],
        hypothesis: "a hostname does not resolve (network or configuration problem)",
    },
    Pattern {
        needles: &[
            "authentication failed",
            "access denied",
            "permission denied",
            "unauthorized",
        ],
        hypothesis: "credentials or permissions are being rejected",
    },
    Pattern {
        needles: &["out of memory", "cannot allocate memory", "oom"],
        hypothesis: "the process is running out of memory",
    },
    Pattern {
        needles: &["address already in use", "eaddrinuse"],
        hypothesis: "the port it needs is already in use",
    },
    Pattern {
        needles: &["no such file", "not found", "enoent"],
        hypothesis: "a file or command it needs is missing",
    },
    Pattern {
        needles: &[
            "panic",
            "fatal",
            "unhandled exception",
            "traceback",
            "segmentation fault",
        ],
        hypothesis: "the application crashes with an unhandled error",
    },
    Pattern {
        needles: &["disk full", "no space left"],
        hypothesis: "the disk is full",
    },
];

/// Words that name a dependency in logs, and how to find its container.
const DEPENDENCIES: [(&str, &str); 7] = [
    ("postgres", "postgres"),
    ("mysql", "mysql"),
    ("redis", "redis"),
    ("mongo", "mongo"),
    ("rabbitmq", "rabbit"),
    ("kafka", "kafka"),
    ("elasticsearch", "elastic"),
];

fn is_error_line(l: &str) -> bool {
    let l = l.to_ascii_lowercase();
    [
        "error",
        "fatal",
        "panic",
        "exception",
        "fail",
        "timeout",
        "refused",
        "denied",
    ]
    .iter()
    .any(|w| l.contains(w))
}

/// Everything gathered about the failing container.
#[derive(Debug)]
pub struct Gathered<'a> {
    pub inspection: &'a ContainerInspection,
    pub logs: &'a [String],
    pub stats: Option<&'a ContainerStats>,
    /// Every container the engine lists (for dependency checks).
    pub others: &'a [Container],
    pub events: &'a [ObservedEvent],
    pub started: SystemTime,
    pub now: SystemTime,
}

/// Derives the investigation from gathered facts. Pure.
pub fn analyze(g: Gathered<'_>) -> Investigation {
    let i = g.inspection;
    let name = &i.container_name;
    let mut facts = Vec::new();
    let mut hypotheses = Vec::new();

    facts.push(format!(
        "{name} is currently {} (image {})",
        i.state, i.image
    ));
    if i.restart_count > 0 {
        facts.push(format!(
            "Docker restarted it {} times (policy: {})",
            i.restart_count, i.restart_policy
        ));
    }
    let deaths = g.events.iter().filter(|e| e.action == "die").count();
    if deaths > 0 {
        facts.push(format!("{deaths} crash events for {name} recently"));
    }
    if let Some(code) = i.exit_code {
        let diag = ExitDiagnostics {
            exit_code: code,
            oom_killed: i.oom_killed,
            error_message: i.engine_error.clone(),
        };
        facts.push(format!("Latest exit code: {code}. {}", diag.explanation()));
    }
    if i.oom_killed {
        hypotheses.push("The container exceeded its memory limit (OOM-killed); it may need more memory or has a leak.".into());
    }
    match &i.health_status {
        HealthStatus::None => {}
        h => {
            let mut f = format!("Health check: {}", h.label());
            if i.health_failing_streak > 0 {
                f.push_str(&format!(" ({} failures in a row)", i.health_failing_streak));
            }
            facts.push(f);
            if let Some(out) = &i.last_health_output {
                facts.push(format!("Last health check output: {}", redact(out)));
            }
        }
    }
    if let Some(err) = &i.engine_error {
        facts.push(format!("Engine error: {}", redact(err)));
    }
    if let Some(s) = g.stats.filter(|s| s.memory_limit_bytes > 0) {
        facts.push(format!(
            "CPU {:.1}%, memory {} MiB of {} MiB ({:.1}%)",
            s.cpu_percent,
            s.memory_usage_bytes / (1 << 20),
            s.memory_limit_bytes / (1 << 20),
            s.memory_percent
        ));
        if s.memory_percent >= 90.0 {
            hypotheses.push("Memory use is close to its limit.".into());
        }
    }

    let error_lines: Vec<&String> = g.logs.iter().filter(|l| is_error_line(l)).collect();
    if let Some(last) = error_lines.last() {
        facts.push(format!("Latest error in logs: {}", redact(last)));
    }
    let lower_logs: Vec<String> = error_lines.iter().map(|l| l.to_ascii_lowercase()).collect();
    for p in &PATTERNS {
        if lower_logs
            .iter()
            .any(|l| p.needles.iter().any(|n| l.contains(n)))
        {
            hypotheses.push(format!("Logs suggest {}.", p.hypothesis));
        }
    }
    // Dependencies named in error lines: report their actual state.
    for (word, container_hint) in DEPENDENCIES {
        if !lower_logs.iter().any(|l| l.contains(word)) {
            continue;
        }
        let dep = g.others.iter().find(|c| {
            c.name != *name
                && (c.name.to_ascii_lowercase().contains(container_hint)
                    || c.image.to_ascii_lowercase().contains(container_hint))
        });
        match dep {
            Some(d) => {
                let healthy = if d.status.contains("(unhealthy)") {
                    ", but unhealthy"
                } else if d.status.contains("(healthy)") {
                    " and healthy"
                } else {
                    ""
                };
                facts.push(format!(
                    "The logs mention {word}; container {} is {}{healthy}",
                    d.name, d.state
                ));
                if d.state == ContainerState::Running && healthy != ", but unhealthy" {
                    hypotheses.push(format!(
                        "Because {} itself is running, the problem is more likely {name}'s connectivity or configuration towards it than {word} being down.",
                        d.name
                    ));
                } else {
                    hypotheses.push(format!(
                        "{} is not healthy; {name} may be failing because of it.",
                        d.name
                    ));
                }
            }
            None => facts.push(format!(
                "The logs mention {word}, but no {word} container is running here"
            )),
        }
    }
    // Declared Compose dependencies: what it needs, and what needs it.
    let mut upstream_culprit: Option<String> = None;
    if let Some(me) = g.others.iter().find(|c| c.id == i.container_id) {
        let deps = dependencies_of(me, g.others);
        for up in &deps.upstream {
            let health = DependencyHealth::of(up);
            facts.push(format!(
                "{name} depends on {} (Compose), which is {}",
                up.name,
                health.label()
            ));
            if health != DependencyHealth::Ok && upstream_culprit.is_none() {
                upstream_culprit = Some(up.name.clone());
                hypotheses.insert(
                    0,
                    format!(
                        "{} is {} and {name} depends on it: it is the likely root cause; fix it first.",
                        up.name,
                        health.label()
                    ),
                );
            }
        }
        for missing in &deps.missing {
            facts.push(format!(
                "{name} declares a dependency on service {missing}, but no container runs it"
            ));
            hypotheses.push(format!(
                "Service {missing}, which {name} depends on, is missing."
            ));
        }
        let affected: Vec<&str> = deps.downstream.iter().map(|c| c.name.as_str()).collect();
        if !affected.is_empty() {
            facts.push(format!(
                "{} {} on {name} and may be affected (impact)",
                affected.join(", "),
                if affected.len() == 1 { "depends" } else { "depend" }
            ));
        }
        if !deps.upstream.is_empty()
            && deps.unhealthy_upstream().is_empty()
            && deps.missing.is_empty()
        {
            facts.push(format!("All services {name} depends on are healthy"));
        }
    }
    if hypotheses.is_empty() {
        hypotheses.push("No known failure pattern in the logs; the cause is not yet clear.".into());
    }

    let suggested_action = match (&upstream_culprit, &i.state) {
        (Some(up), _) => Some(format!(
            "Fix or restart {up} first (with the owner's approval); then check {name} again."
        )),
        (None, state) => match state {
            ContainerState::Exited | ContainerState::Dead | ContainerState::Restarting => Some(
                format!("Restart {name} (with the owner's approval) and verify it stays healthy."),
            ),
            ContainerState::Running if i.health_status == HealthStatus::Unhealthy => Some(format!(
                "Restart {name} (with the owner's approval); if it fails again, the cause needs fixing first."
            )),
            _ => None,
        },
    };

    let headline = lower_logs
        .iter()
        .zip(&error_lines)
        .next_back()
        .map(|(_, l)| redact(l))
        .map_or_else(String::new, |l| format!(" Latest log error: \"{l}\"."));
    let summary = format!(
        "{name} is {}{}{}.{headline} {}",
        i.state,
        if i.restart_count > 0 {
            format!(" after {} restarts", i.restart_count)
        } else {
            String::new()
        },
        i.exit_code
            .map_or_else(String::new, |c| format!(", last exit code {c}")),
        hypotheses.first().cloned().unwrap_or_default()
    );

    let log_excerpt = g
        .logs
        .iter()
        .rev()
        .take(15)
        .rev()
        .map(|l| redact(l))
        .collect();
    Investigation {
        summary: summary.trim().to_owned(),
        facts,
        hypotheses,
        suggested_action,
        log_excerpt,
        completed_at: g.now,
        duration_ms: g
            .now
            .duration_since(g.started)
            .unwrap_or(Duration::ZERO)
            .as_millis() as u64,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kai_domain::ContainerId;

    #[test]
    fn credentials_are_masked() {
        assert_eq!(
            redact("login password=hunter2 ok"),
            "login password=[REDACTED] ok"
        );
        assert_eq!(
            redact(r#"{"api_key": "abc123"}"#),
            r#"{"api_key": "[REDACTED]"}"#
        );
        assert_eq!(
            redact("Authorization: Bearer eyJhbGciOi"),
            "Authorization: Bearer [REDACTED]"
        );
        assert_eq!(
            redact("dial postgres://app:s3cret@postgres:5432/db"),
            "dial postgres://app:[REDACTED]@postgres:5432/db"
        );
        assert_eq!(redact("nothing secret here"), "nothing secret here");
    }

    fn inspection() -> ContainerInspection {
        ContainerInspection {
            container_id: ContainerId::new("pay").unwrap(),
            container_name: "demo-payment-service-1".into(),
            image: "busybox".into(),
            state: ContainerState::Exited,
            running: false,
            exit_code: Some(1),
            restart_count: 8,
            oom_killed: false,
            health_status: HealthStatus::Unhealthy,
            health_failing_streak: 3,
            last_health_output: None,
            started_at: None,
            finished_at: None,
            restart_policy: "on-failure".into(),
            engine_error: None,
            compose_service: None,
        }
    }

    fn postgres(status: &str) -> Container {
        Container {
            id: ContainerId::new("pg").unwrap(),
            name: "demo-postgres-1".into(),
            image: "postgres:16-alpine".into(),
            state: ContainerState::Running,
            status: status.into(),
            ports: vec![],
            created_unix: 0,
            compose_project: None,
            compose_service: None,
            depends_on: Vec::new(),
        }
    }

    #[test]
    fn a_running_database_is_not_blamed_for_the_apps_timeouts() {
        let logs = vec![
            "payment-service starting".to_string(),
            "ERROR database connection timeout after 5000ms (host=postgres:5432 password=x)".into(),
        ];
        let others = [postgres("Up 10 minutes (healthy)")];
        let inv = analyze(Gathered {
            inspection: &inspection(),
            logs: &logs,
            stats: None,
            others: &others,
            events: &[],
            started: SystemTime::UNIX_EPOCH,
            now: SystemTime::UNIX_EPOCH + Duration::from_millis(420),
        });
        assert_eq!(inv.duration_ms, 420);
        assert!(inv.facts.iter().any(|f| f.contains("restarted it 8 times")));
        assert!(
            inv.facts
                .iter()
                .any(|f| f.contains("demo-postgres-1 is running and healthy"))
        );
        assert!(
            inv.hypotheses
                .iter()
                .any(|h| h.contains("connection timeout"))
        );
        assert!(inv.hypotheses.iter().any(|h| h.contains("more likely")));
        assert!(inv.summary.contains("8 restarts"));
        assert!(!inv.summary.contains("password=x"), "{}", inv.summary);
        assert!(inv.suggested_action.unwrap().starts_with("Restart"));
    }

    #[test]
    fn no_pattern_is_said_plainly() {
        let inv = analyze(Gathered {
            inspection: &inspection(),
            logs: &[],
            stats: None,
            others: &[],
            events: &[],
            started: SystemTime::UNIX_EPOCH,
            now: SystemTime::UNIX_EPOCH,
        });
        assert!(inv.hypotheses[0].contains("not yet clear"));
    }
}
