//! Overview quick actions domain model.

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum QuickAction {
    Refresh,
    ToggleStopped,
    StartEngine,
}

impl QuickAction {
    pub const ALL: &[QuickAction] = &[
        QuickAction::Refresh,
        QuickAction::ToggleStopped,
        QuickAction::StartEngine,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Refresh => "Refresh",
            Self::ToggleStopped => "Toggle stopped",
            Self::StartEngine => "Start engine",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Refresh => "Re-read engine status and containers",
            Self::ToggleStopped => "Show or hide stopped containers",
            Self::StartEngine => "Start Kiri container engine",
        }
    }

    pub fn shortcut(self) -> &'static str {
        match self {
            Self::Refresh => "⌘R",
            Self::ToggleStopped => "⌘⇧A",
            Self::StartEngine => "",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quick_actions_have_labels() {
        for action in QuickAction::ALL {
            assert!(!action.label().is_empty());
            assert!(!action.description().is_empty());
        }
    }
}
