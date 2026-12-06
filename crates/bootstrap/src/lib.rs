//! Composition of Kiri VoiceOps: reads its settings, builds the adapters
//! (Docker via the engine adapter, Gemini Live, Twilio or Asterisk, SQLite)
//! and starts the service. The server is its composition root. Missing
//! credentials disable a feature, never the service: VoiceOps still
//! monitors and investigates without them.
//!
//! Settings come from the environment, then from `~/.kiri/voiceops.env`
//! (`KEY=value` lines) for anything the environment does not set. Secrets
//! are never logged.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use kai_adapter_asterisk::{AsteriskConfig, AsteriskTelephony};
use kai_adapter_gemini::GeminiLive;
use kai_adapter_kiri::KiriEngine;
use kai_adapter_sqlite::SqliteStore;
use kai_adapter_twilio::{TwilioConfig, TwilioTelephony};
use kai_application::ContainerService;
use kai_application::voiceops::{MemoryStore, VoiceOpsConfig, VoiceOpsPorts, VoiceOpsService};
use kai_domain::Clock;
use kai_domain::voiceops::{
    AudioDevice, PhoneCallGateway, PhoneNumber, Telephony, VoiceModel, VoiceOpsStore,
};

/// The system clock, as the `Clock` port.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
}

/// Parses `KEY=value` lines; `#` comments and blank lines are skipped,
/// surrounding quotes removed.
pub fn parse_env_file(text: &str) -> HashMap<String, String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| {
            let l = l.strip_prefix("export ").unwrap_or(l);
            let (k, v) = l.split_once('=')?;
            let v = v.trim();
            let v = v
                .strip_prefix('"')
                .and_then(|x| x.strip_suffix('"'))
                .or_else(|| v.strip_prefix('\'').and_then(|x| x.strip_suffix('\'')))
                .unwrap_or(v);
            Some((k.trim().to_owned(), v.to_owned()))
        })
        .collect()
}

/// The settings file: `KIRI_VOICEOPS_ENV_FILE`, else `~/.kiri/voiceops.env`.
fn env_file() -> Option<PathBuf> {
    std::env::var_os("KIRI_VOICEOPS_ENV_FILE")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".kiri/voiceops.env")))
}

pub struct Settings {
    file: HashMap<String, String>,
}

/// Only the keys: values are credentials.
impl std::fmt::Debug for Settings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut keys: Vec<&String> = self.file.keys().collect();
        keys.sort();
        f.debug_struct("Settings").field("keys", &keys).finish()
    }
}

impl Settings {
    pub fn load(log: &dyn Fn(&str)) -> Self {
        let file = match env_file() {
            Some(path) if path.is_file() => {
                warn_if_readable_by_others(&path, log);
                match std::fs::read_to_string(&path) {
                    Ok(t) => {
                        log(&format!("voiceops settings from {}", path.display()));
                        parse_env_file(&t)
                    }
                    Err(e) => {
                        log(&format!("cannot read {}: {e}", path.display()));
                        HashMap::new()
                    }
                }
            }
            _ => HashMap::new(),
        };
        Self { file }
    }

    pub fn get(&self, key: &str) -> Option<String> {
        std::env::var(key)
            .ok()
            .or_else(|| self.file.get(key).cloned())
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    }
}

#[cfg(unix)]
fn warn_if_readable_by_others(path: &Path, log: &dyn Fn(&str)) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(m) = std::fs::metadata(path) {
        if m.permissions().mode() & 0o077 != 0 {
            log(&format!(
                "warning: {} holds credentials and is readable by others; run: chmod 600 {}",
                path.display(),
                path.display()
            ));
        }
    }
}

#[cfg(not(unix))]
fn warn_if_readable_by_others(_: &Path, _: &dyn Fn(&str)) {}

/// The Docker endpoint VoiceOps (and Kai) use when `--socket` is not given:
/// `KIRI_DOCKER_ENDPOINT` (`unix:///var/run/docker.sock` or a path).
pub fn docker_endpoint(settings: &Settings) -> Option<PathBuf> {
    settings
        .get("KIRI_DOCKER_ENDPOINT")
        .map(|e| PathBuf::from(e.strip_prefix("unix://").unwrap_or(&e)))
}

fn store_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("KIRI_VOICEOPS_DB") {
        return Some(PathBuf::from(p));
    }
    let home = PathBuf::from(std::env::var_os("HOME")?);
    Some(if cfg!(target_os = "macos") {
        home.join("Library/Application Support/Kiri VoiceOps/voiceops.db")
    } else {
        home.join(".kiri/voiceops.db")
    })
}

/// Builds and starts VoiceOps. `log` is the app's log (no secrets go in).
/// `audio` is a local microphone and speakers, when the host has them; a
/// server passes `None` (phone calls are its voice channel).
pub fn start(
    settings: &Settings,
    engine: &KiriEngine,
    containers: Arc<ContainerService>,
    clock: Arc<dyn Clock>,
    log: Arc<dyn Fn(String) + Send + Sync>,
    audio: Option<Arc<dyn AudioDevice>>,
) -> Arc<VoiceOpsService> {
    let (config, warnings) = VoiceOpsConfig::from_lookup(|k| settings.get(k));
    for w in &warnings {
        log(format!("voiceops config: {w}"));
    }

    let store: Arc<dyn VoiceOpsStore> =
        match store_path().map(|p| SqliteStore::open(&p).map(|s| (s, p))) {
            Some(Ok((s, p))) => {
                log(format!("voiceops history at {}", p.display()));
                Arc::new(s)
            }
            Some(Err(e)) => {
                log(format!(
                    "voiceops history not durable ({e}); keeping it in memory"
                ));
                Arc::new(MemoryStore::default())
            }
            None => Arc::new(MemoryStore::default()),
        };

    let voice: Option<Arc<dyn VoiceModel>> = match settings.get("GEMINI_API_KEY") {
        Some(key) => match GeminiLive::new(key, settings.get("GEMINI_LIVE_MODEL")) {
            Ok(g) => {
                log(format!("voice model: {}", g.describe()));
                Some(Arc::new(g))
            }
            Err(e) => {
                log(format!("voice model unavailable: {e}"));
                None
            }
        },
        None => {
            log("voice model off: GEMINI_API_KEY is not set".into());
            None
        }
    };

    let telephony_parts = if settings
        .get("KIRI_TELEPHONY")
        .is_some_and(|t| t.eq_ignore_ascii_case("asterisk"))
    {
        asterisk_telephony(settings, &log)
    } else {
        twilio_telephony(settings, &log)
    };
    let telephony_port = telephony_parts.as_ref().map(|(t, _)| t.clone());

    let engine = Arc::new(engine.clone());
    let service = VoiceOpsService::new(
        VoiceOpsPorts {
            runtime: engine.clone(),
            diagnostics: engine.clone(),
            events: engine,
            containers,
            voice,
            telephony: telephony_port,
            audio,
            store,
            clock,
            log: log.clone(),
        },
        config,
        warnings,
    );
    if let Some((_, serve)) = telephony_parts {
        serve(service.phone_gateway());
    }
    service.start();
    service
}

/// A telephony port and the function that starts its server once the
/// application (the gateway) exists.
type TelephonyParts = (
    Arc<dyn Telephony>,
    Box<dyn FnOnce(Arc<dyn PhoneCallGateway>)>,
);

fn twilio_telephony(
    settings: &Settings,
    log: &Arc<dyn Fn(String) + Send + Sync>,
) -> Option<TelephonyParts> {
    let (Some(sid), Some(token), Some(from), Some(base)) = (
        settings.get("TWILIO_ACCOUNT_SID"),
        settings.get("TWILIO_AUTH_TOKEN"),
        settings.get("TWILIO_PHONE_NUMBER"),
        settings.get("KIRI_PUBLIC_BASE_URL"),
    ) else {
        log("telephony off: set TWILIO_ACCOUNT_SID, TWILIO_AUTH_TOKEN, TWILIO_PHONE_NUMBER and KIRI_PUBLIC_BASE_URL (or KIRI_TELEPHONY=asterisk)".into());
        return None;
    };
    let listen: SocketAddr = settings
        .get("KIRI_TWILIO_LISTEN")
        .and_then(|l| l.parse().ok())
        .unwrap_or_else(|| "127.0.0.1:8787".parse().expect("valid address"));
    let from = match PhoneNumber::parse(&from) {
        Ok(f) => f,
        Err(e) => {
            log(format!("telephony off: TWILIO_PHONE_NUMBER: {e}"));
            return None;
        }
    };
    let config = TwilioConfig {
        account_sid: sid,
        auth_token: token,
        from,
        public_base_url: base,
        listen,
    };
    let l = log.clone();
    let (telephony, slot) = match TwilioTelephony::new(config, Arc::new(move |m| l(m))) {
        Ok(parts) => parts,
        Err(e) => {
            log(format!("telephony off: {e}"));
            return None;
        }
    };
    let telephony = Arc::new(telephony);
    let log = log.clone();
    let t = telephony.clone();
    Some((
        telephony,
        Box::new(move |gateway| match t.serve(&slot, gateway) {
            Ok(server) => log(format!(
                "twilio webhooks listening on {} (expose it at KIRI_PUBLIC_BASE_URL through your tunnel)",
                server.listening_on
            )),
            Err(e) => log(format!("twilio webhooks not started: {e}")),
        }),
    ))
}

fn asterisk_telephony(
    settings: &Settings,
    log: &Arc<dyn Fn(String) + Send + Sync>,
) -> Option<TelephonyParts> {
    let (Some(ari_user), Some(ari_password)) = (
        settings.get("KIRI_ASTERISK_ARI_USER"),
        settings.get("KIRI_ASTERISK_ARI_PASSWORD"),
    ) else {
        log("telephony off: set KIRI_ASTERISK_ARI_USER and KIRI_ASTERISK_ARI_PASSWORD".into());
        return None;
    };
    let listen: SocketAddr = settings
        .get("KIRI_ASTERISK_AUDIOSOCKET_LISTEN")
        .and_then(|l| l.parse().ok())
        .unwrap_or_else(|| "0.0.0.0:9092".parse().expect("valid address"));
    let config = AsteriskConfig {
        ari_url: settings
            .get("KIRI_ASTERISK_ARI_URL")
            .unwrap_or_else(|| "http://127.0.0.1:8088".into()),
        ari_user,
        ari_password,
        endpoint: settings
            .get("KIRI_ASTERISK_ENDPOINT")
            .unwrap_or_else(|| "PJSIP/owner".into()),
        audiosocket_listen: listen,
        audiosocket_target: settings
            .get("KIRI_ASTERISK_AUDIOSOCKET_TARGET")
            .unwrap_or_else(|| format!("host.docker.internal:{}", listen.port())),
        caller_id: settings
            .get("KIRI_ASTERISK_CALLER_ID")
            .unwrap_or_else(|| "Kiri VoiceOps <kiri>".into()),
    };
    let l = log.clone();
    let (telephony, slot) = match AsteriskTelephony::new(config, Arc::new(move |m| l(m))) {
        Ok(parts) => parts,
        Err(e) => {
            log(format!("telephony off: {e}"));
            return None;
        }
    };
    log(format!("telephony: {}", telephony.describe()));
    let telephony = Arc::new(telephony);
    let log = log.clone();
    let t = telephony.clone();
    Some((
        telephony,
        Box::new(move |gateway| match t.serve(&slot, gateway) {
            Ok(server) => log(format!(
                "asterisk audiosocket listening on {}",
                server.listening_on
            )),
            Err(e) => log(format!("asterisk audiosocket not started: {e}")),
        }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_files_parse_like_dotenv() {
        let m = parse_env_file(
            "# comment\nexport GEMINI_API_KEY=\"abc\"\nKIRI_CALL_ENABLED = true\n\nKIRI_OWNER_NAME='Vinay'\nbroken line\n",
        );
        assert_eq!(m["GEMINI_API_KEY"], "abc");
        assert_eq!(m["KIRI_CALL_ENABLED"], "true");
        assert_eq!(m["KIRI_OWNER_NAME"], "Vinay");
        assert_eq!(m.len(), 3);
    }
}
