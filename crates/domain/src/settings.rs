//! Domain models for user settings and preferences.

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserSettings {
    pub theme_preference: String, // "system", "dark", "light"
    pub auto_start_engine: bool,
    pub confirm_destructive_actions: bool,
    pub poll_interval_secs: u64,
    pub custom_socket_path: Option<String>,
}

impl Default for UserSettings {
    fn default() -> Self {
        Self {
            theme_preference: "system".to_owned(),
            auto_start_engine: true,
            confirm_destructive_actions: true,
            poll_interval_secs: 5,
            custom_socket_path: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_settings_are_sensible() {
        let s = UserSettings::default();
        assert_eq!(s.theme_preference, "system");
        assert!(s.auto_start_engine);
        assert!(s.confirm_destructive_actions);
        assert_eq!(s.poll_interval_secs, 5);
        assert_eq!(s.custom_socket_path, None);
    }
}
