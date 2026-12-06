//! Read-only facts about a container, as the investigation tools see them.
//! None of these carry environment variable values or other secrets.

use std::time::SystemTime;

use crate::container::{ContainerId, ContainerState};

/// A container's Docker health check result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HealthStatus {
    /// The image defines no health check.
    None,
    Starting,
    Healthy,
    Unhealthy,
    Unknown(String),
}

impl HealthStatus {
    pub fn parse(word: &str) -> Self {
        match word.to_ascii_lowercase().as_str() {
            "" | "none" => Self::None,
            "starting" => Self::Starting,
            "healthy" => Self::Healthy,
            "unhealthy" => Self::Unhealthy,
            other => Self::Unknown(other.to_owned()),
        }
    }

    pub fn label(&self) -> &str {
        match self {
            Self::None => "no healthcheck",
            Self::Starting => "starting",
            Self::Healthy => "healthy",
            Self::Unhealthy => "unhealthy",
            Self::Unknown(s) => s,
        }
    }
}

/// `inspect_container`: the state that matters for operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContainerInspection {
    pub container_id: ContainerId,
    pub container_name: String,
    pub image: String,
    pub state: ContainerState,
    pub running: bool,
    pub exit_code: Option<i64>,
    pub restart_count: u32,
    pub oom_killed: bool,
    pub health_status: HealthStatus,
    pub health_failing_streak: u32,
    /// The last health check's output, trimmed and bounded.
    pub last_health_output: Option<String>,
    pub started_at: Option<SystemTime>,
    pub finished_at: Option<SystemTime>,
    pub restart_policy: String,
    /// The engine's own error for the container (failed start), if any.
    pub engine_error: Option<String>,
    pub compose_service: Option<String>,
}

impl ContainerInspection {
    /// Up and, when it has a health check, healthy.
    pub fn is_healthy_and_running(&self) -> bool {
        self.running
            && self.state == ContainerState::Running
            && matches!(
                self.health_status,
                HealthStatus::None | HealthStatus::Healthy
            )
    }

    /// One line for a voice answer or a timeline.
    pub fn summary(&self) -> String {
        let mut s = format!("{} is {}", self.container_name, self.state);
        if self.health_status != HealthStatus::None {
            s.push_str(&format!(", health {}", self.health_status.label()));
        }
        if !self.running
            && let Some(code) = self.exit_code {
                s.push_str(&format!(", last exit code {code}"));
            }
        if self.restart_count > 0 {
            s.push_str(&format!(", restarted {} times", self.restart_count));
        }
        s
    }
}

/// What `get_container_logs` asks for. Always bounded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LogQuery {
    /// Last N lines (the adapter caps it).
    pub tail: usize,
    /// Only lines after this time.
    pub since: Option<SystemTime>,
}

impl LogQuery {
    pub const MAX_TAIL: usize = 200;

    pub fn tail(n: usize) -> Self {
        Self {
            tail: n.clamp(1, Self::MAX_TAIL),
            since: None,
        }
    }
}

/// `get_container_logs`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContainerLogs {
    pub container_id: ContainerId,
    pub retrieved_at: SystemTime,
    pub log_lines: Vec<String>,
    /// Lines or characters were cut to stay within the bounds.
    pub truncated: bool,
    pub error: Option<String>,
}

/// `get_container_stats`: one sample.
#[derive(Clone, Debug, PartialEq)]
pub struct ContainerStats {
    pub container_id: ContainerId,
    pub cpu_percent: f64,
    pub memory_usage_bytes: u64,
    pub memory_limit_bytes: u64,
    pub memory_percent: f64,
    pub pids: u64,
}
