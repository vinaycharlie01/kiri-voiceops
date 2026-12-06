//! Global search service orchestrating search over navigation sections,
//! containers, and quick actions.

use kai_domain::{Container, QuickAction, SearchCategory, SearchItem};

#[derive(Debug)]
pub struct SearchService;

impl SearchService {
    /// Builds the standard navigation items available for search.
    pub fn default_navigation_items() -> Vec<SearchItem> {
        vec![
            SearchItem::new("nav:overview", "Overview", SearchCategory::Navigation)
                .subtitle("Dashboard summary of engine, containers and activity")
                .shortcut("⌘1"),
            SearchItem::new("nav:containers", "Containers", SearchCategory::Navigation)
                .subtitle("List, start, stop, pause, resume and remove containers")
                .shortcut("⌘2"),
            SearchItem::new("nav:images", "Images", SearchCategory::Navigation)
                .subtitle("Pull, build, tag and manage container images (Phase 4)"),
            SearchItem::new("nav:volumes", "Volumes", SearchCategory::Navigation)
                .subtitle("Persistent volume storage and disk usage (Phase 5)"),
            SearchItem::new("nav:networks", "Networks", SearchCategory::Navigation)
                .subtitle("Container network bridges, DNS and subnets (Phase 5)"),
            SearchItem::new("nav:machines", "Machines", SearchCategory::Navigation)
                .subtitle("Virtual machine configuration and hardware (Phase 6)"),
            SearchItem::new("nav:terminal", "Terminal", SearchCategory::Navigation)
                .subtitle("Embedded GPU terminal emulator and container exec (Phase 7)"),
            SearchItem::new("nav:logs", "Logs", SearchCategory::Navigation)
                .subtitle("Multi-stream log explorer and search (Phase 7)"),
            SearchItem::new("nav:agents", "Agents", SearchCategory::Navigation)
                .subtitle("AI agent instructions, memory and permissions (Phase 8)"),
            SearchItem::new("nav:models", "Models", SearchCategory::Navigation)
                .subtitle("LLM provider configuration and API keys (Phase 8)"),
            SearchItem::new("nav:mcp", "MCP Servers", SearchCategory::Navigation)
                .subtitle("Model Context Protocol tools and servers (Phase 9)"),
            SearchItem::new("nav:workflows", "Workflows", SearchCategory::Navigation)
                .subtitle("Visual multi-step automation workflow engine (Phase 10)"),
            SearchItem::new("nav:metrics", "Metrics", SearchCategory::Navigation)
                .subtitle("Prometheus CPU, memory and network metrics (Phase 11)"),
            SearchItem::new("nav:traces", "Traces", SearchCategory::Navigation)
                .subtitle("OpenTelemetry distributed tracing and spans (Phase 11)"),
            SearchItem::new("nav:kubernetes", "Kubernetes", SearchCategory::Navigation)
                .subtitle("Kubeconfig contexts, pods, services and logs (Phase 12)"),
            SearchItem::new("nav:security", "Security", SearchCategory::Navigation)
                .subtitle("macOS Keychain secrets and audit logging (Phase 13)"),
            SearchItem::new("nav:extensions", "Extensions", SearchCategory::Navigation)
                .subtitle("Plugin ecosystem and add-ons (Phase 14)"),
            SearchItem::new("nav:settings", "Settings", SearchCategory::Navigation)
                .subtitle("Application preferences and engine settings (Phase 15)"),
        ]
    }

    /// Builds search items for current containers.
    pub fn container_items(containers: &[Container]) -> Vec<SearchItem> {
        containers
            .iter()
            .map(|c| {
                let sub = format!(
                    "{} · {} · {}",
                    c.image,
                    c.state.label(),
                    c.id.short()
                );
                SearchItem::new(
                    format!("container:{}", c.id.as_str()),
                    &c.name,
                    SearchCategory::Container,
                )
                .subtitle(sub)
            })
            .collect()
    }

    /// Builds search items for quick actions.
    pub fn action_items() -> Vec<SearchItem> {
        QuickAction::ALL
            .iter()
            .map(|a| {
                let item = SearchItem::new(
                    format!("action:{:?}", a),
                    a.label(),
                    SearchCategory::Action,
                )
                .subtitle(a.description());
                if !a.shortcut().is_empty() {
                    item.shortcut(a.shortcut())
                } else {
                    item
                }
            })
            .collect()
    }

    /// Searches across navigation, active containers, and quick actions with the given query.
    pub fn search(query: &str, containers: &[Container]) -> Vec<SearchItem> {
        let mut results = Vec::new();
        let q = query.trim();

        // 1. Navigation items
        for item in Self::default_navigation_items() {
            if item.matches(q) {
                results.push(item);
            }
        }

        // 2. Action items
        for item in Self::action_items() {
            if item.matches(q) {
                results.push(item);
            }
        }

        // 3. Container items
        for item in Self::container_items(containers) {
            if item.matches(q) {
                results.push(item);
            }
        }

        results
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kai_domain::ContainerState;
    use kai_testkit::container;

    #[test]
    fn search_returns_all_on_empty_query() {
        let containers = vec![container("web", ContainerState::Running)];
        let results = SearchService::search("", &containers);
        assert!(results.len() > 10);
        assert!(results.iter().any(|r| r.title == "Overview"));
        assert!(results.iter().any(|r| r.title == "web"));
    }

    #[test]
    fn search_filters_by_container_name() {
        let containers = vec![
            container("web", ContainerState::Running),
            container("redis", ContainerState::Running),
        ];
        let results = SearchService::search("redis", &containers);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "redis");
        assert_eq!(results[0].category, SearchCategory::Container);
    }

    #[test]
    fn search_finds_navigation_destinations() {
        let containers = vec![];
        let results = SearchService::search("terminal", &containers);
        assert!(results.iter().any(|r| r.title == "Terminal"));
    }
}
