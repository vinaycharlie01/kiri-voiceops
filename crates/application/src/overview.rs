//! Overview application service: aggregates workspace state for the dashboard.

use std::sync::Arc;

use kai_domain::{
    AiSessionSummary, Clock, Container, ContainerState, ContainerStatsSummary, ImageSummary,
    NetworkSummary, OverviewSnapshot, ResourceMetrics,
};

use crate::activity::ActivityFeed;
use crate::containers::EngineStatus;

pub struct OverviewService {
    activity: Arc<ActivityFeed>,
    clock: Arc<dyn Clock>,
}

impl std::fmt::Debug for OverviewService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OverviewService").finish_non_exhaustive()
    }
}

impl OverviewService {
    pub fn new(activity: Arc<ActivityFeed>, clock: Arc<dyn Clock>) -> Self {
        Self { activity, clock }
    }

    /// Aggregates current engine and container state into an OverviewSnapshot.
    pub fn aggregate(
        &self,
        engine_status: Option<EngineStatus>,
        containers: &[Container],
    ) -> OverviewSnapshot {
        let mut running = 0;
        let mut stopped = 0;
        let mut paused = 0;

        let mut running_containers = Vec::new();

        for c in containers {
            match c.state {
                ContainerState::Running => {
                    running += 1;
                    if running_containers.len() < 5 {
                        running_containers.push(c.clone());
                    }
                }
                ContainerState::Paused => {
                    paused += 1;
                    if running_containers.len() < 5 {
                        running_containers.push(c.clone());
                    }
                }
                _ => stopped += 1,
            }
        }

        let container_stats = ContainerStatsSummary::new(containers.len(), running, stopped, paused);

        let recent_activity = self.activity.recent(10);

        let engine_info = match &engine_status {
            Some(EngineStatus::Connected(info)) => Some(info.clone()),
            _ => None,
        };

        OverviewSnapshot {
            engine_info,
            container_stats,
            running_containers,
            resources: ResourceMetrics::unavailable(
                "Host daemon metrics API active in Phase 11",
            ),
            images: ImageSummary::unavailable("Image registry adapter activates in Phase 4"),
            networks: NetworkSummary::unavailable(
                "Network topology adapter activates in Phase 5",
            ),
            ai_sessions: AiSessionSummary::unavailable(
                "AI workspace runtime activates in Phase 8",
            ),
            recent_activity,
            last_refreshed: self.clock.now(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kai_testkit::container;

    struct TestClock;
    impl Clock for TestClock {
        fn now(&self) -> std::time::SystemTime {
            std::time::SystemTime::UNIX_EPOCH
        }
    }

    #[test]
    fn aggregates_container_counts_correctly() {
        let activity = Arc::new(ActivityFeed::new(10));
        let clock = Arc::new(TestClock);
        let service = OverviewService::new(activity, clock);

        let containers = vec![
            container("web1", ContainerState::Running),
            container("web2", ContainerState::Running),
            container("db", ContainerState::Paused),
            container("old", ContainerState::Exited),
        ];

        let snapshot = service.aggregate(None, &containers);

        assert_eq!(snapshot.container_stats.total, 4);
        assert_eq!(snapshot.container_stats.running, 2);
        assert_eq!(snapshot.container_stats.paused, 1);
        assert_eq!(snapshot.container_stats.stopped, 1);
        assert_eq!(snapshot.running_containers.len(), 3);
        assert!(!snapshot.resources.status.is_available());
    }
}
