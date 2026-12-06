//! Docker Engine API → the domain's diagnostics types: inspection, logs and
//! stats. Pure functions over bytes and JSON, tested on their own.
//!
//! Nothing here returns environment variables, labels' values or mounts:
//! the voice agent only ever sees state, health, exit codes and log text.

use std::time::{Duration, SystemTime};

use kai_domain::{
    ContainerId, ContainerInspection, ContainerState, ContainerStats, HealthStatus, RuntimeError,
};
use serde_json::Value;

/// Longest log line kept; longer ones are cut.
pub const MAX_LINE_CHARS: usize = 400;

/// `GET /containers/{id}/json` → inspection.
pub fn inspection(v: &Value) -> Result<ContainerInspection, RuntimeError> {
    let container_id = ContainerId::new(v["Id"].as_str().unwrap_or_default())
        .map_err(|e| RuntimeError::Engine(format!("engine inspected a container with {e}")))?;
    let state = &v["State"];
    let health = &state["Health"];
    let status = ContainerState::parse(state["Status"].as_str().unwrap_or(""));
    let running = state["Running"].as_bool().unwrap_or(false);
    let exit_code = state["ExitCode"].as_i64();
    let last_health_output = health["Log"]
        .as_array()
        .and_then(|log| log.last())
        .and_then(|entry| entry["Output"].as_str())
        .map(|s| cut(s.trim(), 300))
        .filter(|s| !s.is_empty());
    Ok(ContainerInspection {
        container_id,
        container_name: v["Name"]
            .as_str()
            .unwrap_or_default()
            .trim_start_matches('/')
            .to_owned(),
        image: v["Config"]["Image"].as_str().unwrap_or_default().to_owned(),
        state: status,
        running,
        // Docker reports 0 for a running container; only meaningful after exit.
        exit_code: if running { None } else { exit_code },
        restart_count: v["RestartCount"]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(0),
        oom_killed: state["OOMKilled"].as_bool().unwrap_or(false),
        health_status: HealthStatus::parse(health["Status"].as_str().unwrap_or("")),
        health_failing_streak: health["FailingStreak"]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(0),
        last_health_output,
        started_at: state["StartedAt"].as_str().and_then(parse_rfc3339),
        finished_at: state["FinishedAt"].as_str().and_then(parse_rfc3339),
        restart_policy: v["HostConfig"]["RestartPolicy"]["Name"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("no")
            .to_owned(),
        engine_error: state["Error"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(|s| cut(s, 300)),
        compose_service: v["Config"]["Labels"]["com.docker.compose.service"]
            .as_str()
            .map(str::to_owned),
    })
}

/// Docker's timestamps (`2026-12-01T10:15:30.123456789Z`, or with an
/// offset). The zero time (`0001-01-01T00:00:00Z`) means "never": `None`.
pub fn parse_rfc3339(s: &str) -> Option<SystemTime> {
    let s = s.trim();
    if s.len() < 20 || s.starts_with("0001-") {
        return None;
    }
    let num = |a: usize, b: usize| s.get(a..b)?.parse::<i64>().ok();
    let (year, month, day) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (hour, min, sec) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);
    if s.as_bytes()[4] != b'-' || s.as_bytes()[10] != b'T' {
        return None;
    }
    let rest = &s[19..];
    let (frac, zone) = match rest.strip_prefix('.') {
        Some(r) => {
            let end = r.find(|c: char| !c.is_ascii_digit()).unwrap_or(r.len());
            (&r[..end], &r[end..])
        }
        None => ("", rest),
    };
    let nanos: u32 = if frac.is_empty() {
        0
    } else {
        let digits = &frac[..frac.len().min(9)];
        digits.parse::<u32>().ok()? * 10u32.pow(9 - digits.len() as u32)
    };
    let offset_secs = match zone {
        "Z" | "z" => 0,
        z if z.len() == 6 && (z.starts_with('+') || z.starts_with('-')) => {
            let h: i64 = z[1..3].parse().ok()?;
            let m: i64 = z[4..6].parse().ok()?;
            let sign = if z.starts_with('-') { -1 } else { 1 };
            sign * (h * 3600 + m * 60)
        }
        _ => return None,
    };
    // Days from civil (Howard Hinnant's algorithm).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + hour * 3600 + min * 60 + sec - offset_secs;
    let secs = u64::try_from(secs).ok()?;
    Some(SystemTime::UNIX_EPOCH + Duration::new(secs, nanos))
}

fn cut(s: &str, max_chars: usize) -> String {
    match s.char_indices().nth(max_chars) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_owned(),
    }
}

/// The body of `GET /containers/{id}/logs`: Docker multiplexes stdout and
/// stderr into 8-byte-headed frames unless the container has a TTY, in
/// which case the body is the raw text. Returns lines (bounded) and whether
/// anything was cut.
pub fn log_lines(body: &[u8], max_lines: usize) -> (Vec<String>, bool) {
    let text = if is_multiplexed(body) {
        let mut out = Vec::with_capacity(body.len());
        let mut rest = body;
        while rest.len() >= 8 {
            let size = u32::from_be_bytes([rest[4], rest[5], rest[6], rest[7]]) as usize;
            let end = (8 + size).min(rest.len());
            out.extend_from_slice(&rest[8..end]);
            rest = &rest[end..];
        }
        out
    } else {
        body.to_vec()
    };
    let text = String::from_utf8_lossy(&text);
    let mut truncated = false;
    let mut lines: Vec<String> = text
        .lines()
        .map(|l| l.trim_end())
        .filter(|l| !l.is_empty())
        .map(|l| {
            let c = cut(l, MAX_LINE_CHARS);
            if c.len() != l.len() {
                truncated = true;
            }
            c
        })
        .collect();
    if lines.len() > max_lines {
        truncated = true;
        lines.drain(..lines.len() - max_lines);
    }
    (lines, truncated)
}

fn is_multiplexed(body: &[u8]) -> bool {
    body.len() >= 8 && matches!(body[0], 0..=2) && body[1..4] == [0, 0, 0]
}

/// `GET /containers/{id}/stats?stream=false` → one sample, computed the
/// way `docker stats` does.
pub fn stats(id: &ContainerId, v: &Value) -> Result<ContainerStats, RuntimeError> {
    if !v.is_object() {
        return Err(RuntimeError::Engine(
            "stats answer is not a JSON object".into(),
        ));
    }
    let f = |x: &Value| x.as_f64().unwrap_or(0.0);
    let cpu_delta = f(&v["cpu_stats"]["cpu_usage"]["total_usage"])
        - f(&v["precpu_stats"]["cpu_usage"]["total_usage"]);
    let system_delta =
        f(&v["cpu_stats"]["system_cpu_usage"]) - f(&v["precpu_stats"]["system_cpu_usage"]);
    let cpus = v["cpu_stats"]["online_cpus"]
        .as_f64()
        .filter(|n| *n > 0.0)
        .or_else(|| {
            v["cpu_stats"]["cpu_usage"]["percpu_usage"]
                .as_array()
                .map(|a| a.len() as f64)
        })
        .unwrap_or(1.0);
    let cpu_percent = if cpu_delta > 0.0 && system_delta > 0.0 {
        cpu_delta / system_delta * cpus * 100.0
    } else {
        0.0
    };
    let usage = v["memory_stats"]["usage"].as_u64().unwrap_or(0);
    // Page cache is not the application's memory (cgroup v2: inactive_file).
    let cache = v["memory_stats"]["stats"]["inactive_file"]
        .as_u64()
        .or_else(|| v["memory_stats"]["stats"]["total_inactive_file"].as_u64())
        .unwrap_or(0);
    let used = usage.saturating_sub(cache);
    let limit = v["memory_stats"]["limit"].as_u64().unwrap_or(0);
    Ok(ContainerStats {
        container_id: id.clone(),
        cpu_percent: (cpu_percent * 10.0).round() / 10.0,
        memory_usage_bytes: used,
        memory_limit_bytes: limit,
        memory_percent: if limit > 0 {
            ((used as f64 / limit as f64) * 1000.0).round() / 10.0
        } else {
            0.0
        },
        pids: v["pids_stats"]["current"].as_u64().unwrap_or(0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn inspection_reads_state_health_and_restarts_but_no_env() {
        let v = json!({
            "Id": "abc123",
            "Name": "/demo-payment-service-1",
            "RestartCount": 8,
            "Config": {"Image": "busybox:1.36", "Env": ["DB_PASSWORD=hunter2"],
                       "Labels": {"com.docker.compose.service": "payment-service"}},
            "HostConfig": {"RestartPolicy": {"Name": "on-failure"}},
            "State": {"Status": "exited", "Running": false, "ExitCode": 1, "OOMKilled": false,
                      "StartedAt": "2026-12-01T10:00:00.5Z", "FinishedAt": "2026-12-01T10:00:02Z",
                      "Health": {"Status": "unhealthy", "FailingStreak": 3,
                                 "Log": [{"Output": "wget: server returned error\n"}]}}
        });
        let i = inspection(&v).unwrap();
        assert_eq!(i.container_name, "demo-payment-service-1");
        assert_eq!(i.restart_count, 8);
        assert_eq!(i.exit_code, Some(1));
        assert_eq!(i.health_status, HealthStatus::Unhealthy);
        assert_eq!(
            i.last_health_output.as_deref(),
            Some("wget: server returned error")
        );
        assert_eq!(i.compose_service.as_deref(), Some("payment-service"));
        assert!(!format!("{i:?}").contains("hunter2"));
        let started = i.started_at.unwrap();
        let finished = i.finished_at.unwrap();
        assert_eq!(finished.duration_since(started).unwrap().as_millis(), 1500);
    }

    #[test]
    fn rfc3339_parses_docker_forms() {
        let t = parse_rfc3339("1970-01-02T00:00:01Z").unwrap();
        assert_eq!(
            t.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs(),
            86_401
        );
        let t = parse_rfc3339("2026-12-01T10:15:30.123456789Z").unwrap();
        assert_eq!(
            t.duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
            1_796_120_130_123
        );
        let offset = parse_rfc3339("2026-12-01T15:45:30+05:30").unwrap();
        assert_eq!(
            offset
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
            1_796_120_130
        );
        assert_eq!(parse_rfc3339("0001-01-01T00:00:00Z"), None);
        assert_eq!(parse_rfc3339("garbage"), None);
    }

    #[test]
    fn multiplexed_logs_are_demuxed_and_bounded() {
        let mut body = Vec::new();
        for (stream, text) in [(1u8, "starting\n"), (2, "ERROR db timeout\n"), (1, "bye\n")] {
            body.extend_from_slice(&[stream, 0, 0, 0]);
            body.extend_from_slice(&(text.len() as u32).to_be_bytes());
            body.extend_from_slice(text.as_bytes());
        }
        let (lines, truncated) = log_lines(&body, 10);
        assert_eq!(lines, ["starting", "ERROR db timeout", "bye"]);
        assert!(!truncated);
        let (lines, truncated) = log_lines(&body, 2);
        assert_eq!(lines, ["ERROR db timeout", "bye"]);
        assert!(truncated);
        let (raw, _) = log_lines(b"tty line one\ntty line two\n", 10);
        assert_eq!(raw, ["tty line one", "tty line two"]);
    }

    #[test]
    fn stats_compute_cpu_and_memory_like_docker_stats() {
        let id = ContainerId::new("abc").unwrap();
        let v = json!({
            "cpu_stats": {"cpu_usage": {"total_usage": 300_000_000u64}, "system_cpu_usage": 2_000_000_000u64, "online_cpus": 2},
            "precpu_stats": {"cpu_usage": {"total_usage": 100_000_000u64}, "system_cpu_usage": 1_000_000_000u64},
            "memory_stats": {"usage": 150_000_000u64, "limit": 1_000_000_000u64, "stats": {"inactive_file": 50_000_000u64}},
            "pids_stats": {"current": 7}
        });
        let s = stats(&id, &v).unwrap();
        assert_eq!(s.cpu_percent, 40.0);
        assert_eq!(s.memory_usage_bytes, 100_000_000);
        assert_eq!(s.memory_percent, 10.0);
        assert_eq!(s.pids, 7);
    }
}
