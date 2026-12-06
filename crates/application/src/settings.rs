//! Settings application service for reading and updating application preferences.

use std::sync::{Arc, Mutex};
use kai_domain::UserSettings;

#[derive(Debug, Clone)]
pub struct SettingsService {
    current: Arc<Mutex<UserSettings>>,
}

impl Default for SettingsService {
    fn default() -> Self {
        Self::new(UserSettings::default())
    }
}

impl SettingsService {
    pub fn new(settings: UserSettings) -> Self {
        Self {
            current: Arc::new(Mutex::new(settings)),
        }
    }

    pub fn get(&self) -> UserSettings {
        self.current.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn update_theme(&self, theme: &str) {
        let mut s = self.current.lock().unwrap_or_else(|e| e.into_inner());
        s.theme_preference = theme.to_ascii_lowercase();
    }

    pub fn update_auto_start(&self, auto_start: bool) {
        let mut s = self.current.lock().unwrap_or_else(|e| e.into_inner());
        s.auto_start_engine = auto_start;
    }

    pub fn update_confirm_destructive(&self, confirm: bool) {
        let mut s = self.current.lock().unwrap_or_else(|e| e.into_inner());
        s.confirm_destructive_actions = confirm;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_service_manages_preferences() {
        let svc = SettingsService::default();
        assert_eq!(svc.get().theme_preference, "system");

        svc.update_theme("dark");
        assert_eq!(svc.get().theme_preference, "dark");

        svc.update_auto_start(false);
        assert!(!svc.get().auto_start_engine);
    }
}
