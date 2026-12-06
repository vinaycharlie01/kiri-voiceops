//! Domain models for the Kai Overview dashboard workspace.

use std::time::SystemTime;

use crate::container::Container;
use crate::engine::EngineInfo;
use crate::event::DomainEvent;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ModuleStatus {
    #[default]
    Available,
    Unavailable(&'static str),
}

impl ModuleStatus {
    pub fn is_available(&self) -> bool {
        matches!(self, Self::Available)
    }

    pub fn message(&self) -> &'static str {
        match self {
            Self::Available => "Active",
            Self::Unavailable(m) => m,
        }
    }
}

/// Container counts summary for dashboard breakdown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ContainerStatsSummary {
    pub total: usize,
    pub running: usize,
    pub stopped: usize,
    pub paused: usize,
}

impl ContainerStatsSummary {
    pub fn new(total: usize, running: usize, stopped: usize, paused: usize) -> Self {
        Self {
            total,
            running,
            stopped,
            paused,
        }
    }

    /// Running percentage [0.0, 1.0].
    pub fn running_ratio(&self) -> f32 {
        if self.total == 0 {
            0.0
        } else {
            self.running as f32 / self.total as f32
        }
    }
}

/// System and host resource consumption metrics.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ResourceMetrics {
    pub cpu_percent: Option<f32>,
    pub memory_used_bytes: Option<u64>,
    pub memory_total_bytes: Option<u64>,
    pub disk_used_bytes: Option<u64>,
    pub disk_total_bytes: Option<u64>,
    pub status: ModuleStatus,
}

impl ResourceMetrics {
    pub fn unavailable(reason: &'static str) -> Self {
        Self {
            cpu_percent: None,
            memory_used_bytes: None,
            memory_total_bytes: None,
            disk_used_bytes: None,
            disk_total_bytes: None,
            status: ModuleStatus::Unavailable(reason),
        }
    }
}

/// Image cache and storage footprint summary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageSummary {
    pub total_images: Option<usize>,
    pub total_size_bytes: Option<u64>,
    pub status: ModuleStatus,
}

impl ImageSummary {
    pub fn active(total: usize, bytes: u64) -> Self {
        Self {
            total_images: Some(total),
            total_size_bytes: Some(bytes),
            status: ModuleStatus::Available,
        }
    }

    pub fn unavailable(reason: &'static str) -> Self {
        Self {
            total_images: None,
            total_size_bytes: None,
            status: ModuleStatus::Unavailable(reason),
        }
    }
}

/// Virtual network connectivity summary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetworkSummary {
    pub total_networks: Option<usize>,
    pub driver_summary: Option<String>,
    pub status: ModuleStatus,
}

impl NetworkSummary {
    pub fn unavailable(reason: &'static str) -> Self {
        Self {
            total_networks: None,
            driver_summary: None,
            status: ModuleStatus::Unavailable(reason),
        }
    }
}

/// Active AI agent sessions summary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AiSessionSummary {
    pub active_sessions: Option<usize>,
    pub provider_name: Option<String>,
    pub status: ModuleStatus,
}

impl AiSessionSummary {
    pub fn unavailable(reason: &'static str) -> Self {
        Self {
            active_sessions: None,
            provider_name: None,
            status: ModuleStatus::Unavailable(reason),
        }
    }
}

/// Complete aggregated overview snapshot of the workspace.
#[derive(Clone, Debug, PartialEq)]
pub struct OverviewSnapshot {
    pub engine_info: Option<EngineInfo>,
    pub container_stats: ContainerStatsSummary,
    pub running_containers: Vec<Container>,
    pub resources: ResourceMetrics,
    pub images: ImageSummary,
    pub networks: NetworkSummary,
    pub ai_sessions: AiSessionSummary,
    pub recent_activity: Vec<DomainEvent>,
    pub last_refreshed: SystemTime,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn container_stats_ratio_calculation() {
        let stats = ContainerStatsSummary::new(10, 5, 4, 1);
        assert!((stats.running_ratio() - 0.5).abs() < 1e-6);

        let empty = ContainerStatsSummary::new(0, 0, 0, 0);
        assert_eq!(empty.running_ratio(), 0.0);
    }

    #[test]
    fn unavailable_modules_report_reasons() {
        let images = ImageSummary::unavailable("Phase 4");
        assert!(!images.status.is_available());
        assert_eq!(images.status.message(), "Phase 4");
    }
}
