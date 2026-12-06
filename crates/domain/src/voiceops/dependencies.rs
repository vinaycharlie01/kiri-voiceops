//! Service dependencies between containers, from Docker Compose's own
//! labels: `com.docker.compose.depends_on` (on the dependent) and
//! `com.docker.compose.service`, within one Compose project.
//!
//! Used twice: the investigation reports the health of what a failing
//! container needs (upstream) and what needs it (downstream), and every
//! approval read-back names the services an action will affect.

use crate::container::{Container, ContainerState};

/// `postgres:service_healthy:false,redis:service_started:true` → the
/// service names (`postgres`, `redis`). Malformed entries are skipped.
pub fn parse_depends_on(label: &str) -> Vec<String> {
    label
        .split(',')
        .filter_map(|entry| entry.split(':').next())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

/// A container's health as its status line reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DependencyHealth {
    /// Running and, if it has a health check, healthy.
    Ok,
    /// Running but its health check is failing or still starting.
    Degraded,
    /// Not running.
    Down,
}

impl DependencyHealth {
    pub fn of(c: &Container) -> Self {
        if c.state != ContainerState::Running {
            Self::Down
        } else if c.status.contains("(unhealthy)") || c.status.contains("(health: starting)") {
            Self::Degraded
        } else {
            Self::Ok
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Ok => "healthy",
            Self::Degraded => "running but not healthy",
            Self::Down => "down",
        }
    }
}

/// The containers around one container in its Compose project.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Dependencies {
    /// Containers it depends on.
    pub upstream: Vec<Container>,
    /// Containers that depend on it.
    pub downstream: Vec<Container>,
    /// Services it declares but that have no container here.
    pub missing: Vec<String>,
}

impl Dependencies {
    /// Upstream containers that are not healthy: likely root causes.
    pub fn unhealthy_upstream(&self) -> Vec<&Container> {
        self.upstream
            .iter()
            .filter(|c| DependencyHealth::of(c) != DependencyHealth::Ok)
            .collect()
    }

    /// Downstream containers that are running: an action on the target
    /// affects them.
    pub fn running_downstream(&self) -> Vec<&Container> {
        self.downstream
            .iter()
            .filter(|c| c.state == ContainerState::Running)
            .collect()
    }

    pub fn is_empty(&self) -> bool {
        self.upstream.is_empty() && self.downstream.is_empty() && self.missing.is_empty()
    }
}

/// Upstream and downstream of `target` among `all`, within its Compose
/// project. A container outside any project has no known dependencies.
pub fn dependencies_of(target: &Container, all: &[Container]) -> Dependencies {
    let (Some(project), Some(service)) = (&target.compose_project, &target.compose_service) else {
        return Dependencies::default();
    };
    let same_project = || {
        all.iter()
            .filter(move |c| c.id != target.id && c.compose_project.as_ref() == Some(project))
    };
    let mut deps = Dependencies::default();
    for wanted in &target.depends_on {
        let found: Vec<Container> = same_project()
            .filter(|c| c.compose_service.as_ref() == Some(wanted))
            .cloned()
            .collect();
        if found.is_empty() {
            deps.missing.push(wanted.clone());
        }
        deps.upstream.extend(found);
    }
    deps.downstream = same_project()
        .filter(|c| c.depends_on.iter().any(|d| d == service))
        .cloned()
        .collect();
    deps
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::ContainerId;

    fn c(
        id: &str,
        service: &str,
        depends: &[&str],
        state: ContainerState,
        status: &str,
    ) -> Container {
        Container {
            id: ContainerId::new(format!("{id:0<12}")).unwrap(),
            name: format!("shop-{service}-1"),
            image: "busybox".into(),
            state,
            status: status.into(),
            ports: Vec::new(),
            created_unix: 0,
            compose_project: Some("shop".into()),
            compose_service: Some(service.into()),
            depends_on: depends.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    #[test]
    fn compose_labels_parse() {
        assert_eq!(
            parse_depends_on("postgres:service_healthy:false,redis:service_started:true"),
            ["postgres", "redis"]
        );
        assert!(parse_depends_on("").is_empty());
        assert_eq!(parse_depends_on("db"), ["db"]);
    }

    #[test]
    fn upstream_downstream_and_missing() {
        let pg = c(
            "a",
            "postgres",
            &[],
            ContainerState::Running,
            "Up 1 hour (healthy)",
        );
        let pay = c(
            "b",
            "payment",
            &["postgres", "cache"],
            ContainerState::Exited,
            "Exited (1)",
        );
        let inv = c(
            "c",
            "inventory",
            &["payment"],
            ContainerState::Running,
            "Up 1 hour",
        );
        let mut other = c("d", "payment", &[], ContainerState::Running, "Up");
        other.compose_project = Some("elsewhere".into());
        let all = vec![pg.clone(), pay.clone(), inv.clone(), other];

        let d = dependencies_of(&pay, &all);
        assert_eq!(d.upstream, [pg.clone()]);
        assert_eq!(d.downstream, [inv.clone()]);
        assert_eq!(d.missing, ["cache"]);
        assert!(d.unhealthy_upstream().is_empty());
        assert_eq!(d.running_downstream(), [&inv]);

        let d = dependencies_of(&inv, &all);
        assert_eq!(d.unhealthy_upstream(), [&pay]);
        assert_eq!(DependencyHealth::of(&pay), DependencyHealth::Down);
    }

    #[test]
    fn containers_outside_compose_have_none() {
        let mut lone = c("e", "x", &["y"], ContainerState::Running, "Up");
        lone.compose_project = None;
        assert!(dependencies_of(&lone, &[]).is_empty());
    }
}
