//! Search domain models for global workspace navigation and command palette.

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SearchCategory {
    Navigation,
    Container,
    Action,
    Setting,
}

impl SearchCategory {
    pub fn label(self) -> &'static str {
        match self {
            Self::Navigation => "Navigation",
            Self::Container => "Containers",
            Self::Action => "Actions",
            Self::Setting => "Settings",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchItem {
    pub id: String,
    pub title: String,
    pub subtitle: Option<String>,
    pub category: SearchCategory,
    pub shortcut: Option<String>,
}

impl SearchItem {
    pub fn new(id: impl Into<String>, title: impl Into<String>, category: SearchCategory) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            subtitle: None,
            category,
            shortcut: None,
        }
    }

    pub fn subtitle(mut self, sub: impl Into<String>) -> Self {
        self.subtitle = Some(sub.into());
        self
    }

    pub fn shortcut(mut self, shortcut: impl Into<String>) -> Self {
        self.shortcut = Some(shortcut.into());
        self
    }

    /// Case-insensitive match on title, subtitle, or category name.
    pub fn matches(&self, query: &str) -> bool {
        let q = query.trim().to_ascii_lowercase();
        if q.is_empty() {
            return true;
        }
        self.title.to_ascii_lowercase().contains(&q)
            || self
                .subtitle
                .as_ref()
                .is_some_and(|s| s.to_ascii_lowercase().contains(&q))
            || self.category.label().to_ascii_lowercase().contains(&q)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_item_matches_title_and_subtitle() {
        let item = SearchItem::new("containers", "Containers", SearchCategory::Navigation)
            .subtitle("Manage active and stopped containers");
        assert!(item.matches("container"));
        assert!(item.matches("manage"));
        assert!(item.matches("NAV"));
        assert!(!item.matches("kubernetes"));
    }

    #[test]
    fn empty_query_matches_all() {
        let item = SearchItem::new("item", "Title", SearchCategory::Action);
        assert!(item.matches(""));
        assert!(item.matches("   "));
    }
}
