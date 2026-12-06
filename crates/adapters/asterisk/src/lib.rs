//! Kai's telephony adapter for a self-hosted Asterisk PBX.
//!
//! - [`AsteriskTelephony`] implements the domain's `Telephony` port: it
//!   originates a call to a SIP endpoint (the owner's softphone) through
//!   Asterisk's REST interface (ARI), then follows the channel's state
//!   (ringing, answered, gone) and reports it through `PhoneCallGateway`.
//! - When the owner answers, the dialplan runs `AudioSocket(<id>,<kiri>)`:
//!   Asterisk connects to Kiri's AudioSocket listener and streams the call's
//!   audio. `<id>` is 128 random bits issued per call and accepted once,
//!   so nothing else that reaches the listener can join a call.
//!
//! Audio is signed-linear 16-bit 8 kHz both ways; Gemini's 24 kHz output is
//! low-pass decimated to 8 kHz and paced in real time.
//!
//! AudioSocket does not carry keypad presses, so Kiri also follows ARI's
//! event stream (`/ari/events`, all channels) and routes each
//! `ChannelDtmfReceived` to the conversation of the call on that channel.

#![forbid(unsafe_code)]

pub mod audio;
pub mod audiosocket;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use std::sync::mpsc::SyncSender;

use futures_util::StreamExt;
use kai_domain::voiceops::{
    CallId, CallStatus, ConversationInput, ConversationLink, PhoneCallGateway, PhoneNumber,
    PlacedCall, ProviderCallUpdate, Telephony, TelephonyError,
};
use tokio_tungstenite::tungstenite::Message;
use serde_json::{Value, json};

/// IDs live this long (enough to ring and answer).
const ID_TTL: Duration = Duration::from_secs(15 * 60);
const POLL: Duration = Duration::from_millis(500);
/// The dialplan context that bridges an answered call to Kiri.
pub const CONTEXT: &str = "kiri-voiceops";

/// Settings from `KIRI_ASTERISK_*`.
#[derive(Clone)]
pub struct AsteriskConfig {
    /// e.g. `http://127.0.0.1:8088`
    pub ari_url: String,
    pub ari_user: String,
    pub ari_password: String,
    /// The channel to dial, e.g. `PJSIP/owner`.
    pub endpoint: String,
    /// Where Kiri's AudioSocket listener binds, e.g. `0.0.0.0:9092`.
    pub audiosocket_listen: SocketAddr,
    /// How Asterisk reaches that listener, e.g. `host.docker.internal:9092`.
    pub audiosocket_target: String,
    pub caller_id: String,
}

impl std::fmt::Debug for AsteriskConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AsteriskConfig")
            .field("ari_url", &self.ari_url)
            .field("ari_user", &self.ari_user)
            .field("ari_password", &"<redacted>")
            .field("endpoint", &self.endpoint)
            .field("audiosocket_listen", &self.audiosocket_listen)
            .field("audiosocket_target", &self.audiosocket_target)
            .finish()
    }
}

impl AsteriskConfig {
    pub fn validate(&self) -> Result<(), String> {
        if !(self.ari_url.starts_with("http://") || self.ari_url.starts_with("https://")) {
            return Err("KIRI_ASTERISK_ARI_URL must start with http:// or https://".into());
        }
        if !self.endpoint.contains('/') {
            return Err("KIRI_ASTERISK_ENDPOINT must look like PJSIP/owner".into());
        }
        let target_ok = self
            .audiosocket_target
            .rsplit_once(':')
            .is_some_and(|(h, p)| !h.is_empty() && p.parse::<u16>().is_ok());
        if !target_ok {
            return Err("KIRI_ASTERISK_AUDIOSOCKET_TARGET must be host:port".into());
        }
        Ok(())
    }

    fn base(&self) -> &str {
        self.ari_url.trim_end_matches('/')
    }
}

/// State shared by the call side and the AudioSocket listener.
pub(crate) struct Shared {
    pub gateway: Arc<dyn PhoneCallGateway>,
    audio_ids: Mutex<HashMap<[u8; 16], (CallId, Instant)>>,
    /// Asterisk channel → Kiri call, for routing keypad events.
    channels: Mutex<HashMap<String, CallId>>,
    /// Live calls' conversation inputs, for keypad digits.
    keypads: Mutex<HashMap<CallId, SyncSender<ConversationInput>>>,
    pub log: Arc<dyn Fn(String) + Send + Sync>,
}

impl Shared {
    fn issue_audio_id(&self, call: &CallId) -> Result<[u8; 16], String> {
        let mut id = [0u8; 16];
        getrandom::fill(&mut id).map_err(|e| format!("no randomness: {e}"))?;
        let mut ids = self.audio_ids.lock().unwrap_or_else(|e| e.into_inner());
        ids.retain(|_, (_, at)| at.elapsed() < ID_TTL);
        ids.insert(id, (call.clone(), Instant::now()));
        Ok(id)
    }

    pub fn route_keypad(&self, call: &CallId, input: SyncSender<ConversationInput>) {
        self.keypads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(call.clone(), input);
    }

    pub fn unroute_keypad(&self, call: &CallId) {
        self.keypads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(call);
    }

    /// A digit pressed on `channel`; the digit itself is never logged (it
    /// may be part of the owner PIN).
    fn keypad(&self, channel: &str, digit: char) {
        let call = self
            .channels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(channel)
            .cloned();
        let Some(call) = call else { return };
        let input = self
            .keypads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&call)
            .cloned();
        if let Some(input) = input {
            (self.log)(format!("call {call}: keypad press received"));
            let _ = input.try_send(ConversationInput::Dtmf(digit));
        }
    }

    /// Single use, expiring.
    pub fn take_audio_id(&self, presented: &[u8]) -> Option<CallId> {
        let key: [u8; 16] = presented.try_into().ok()?;
        let mut ids = self.audio_ids.lock().unwrap_or_else(|e| e.into_inner());
        ids.retain(|_, (_, at)| at.elapsed() < ID_TTL);
        ids.remove(&key).map(|(call, _)| call)
    }
}

/// `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`, as `AudioSocket()` expects.
pub fn uuid_string(id: &[u8; 16]) -> String {
    let h: String = id.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

/// Two-phase construction, as for Twilio: the listener needs the gateway
/// (the application) and the application needs the telephony port.
pub struct GatewaySlot(Mutex<Option<Arc<dyn PhoneCallGateway>>>);

impl std::fmt::Debug for GatewaySlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GatewaySlot")
    }
}

impl PhoneCallGateway for GatewaySlot {
    fn call_status(&self, call_id: &CallId, update: ProviderCallUpdate) {
        if let Some(g) = self.0.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            g.call_status(call_id, update);
        }
    }

    fn open_conversation(&self, call_id: &CallId) -> Result<ConversationLink, String> {
        let g = self.0.lock().unwrap_or_else(|e| e.into_inner()).clone();
        g.ok_or("Kiri is still starting".to_owned())?
            .open_conversation(call_id)
    }
}

/// The Asterisk side of Kiri: the `Telephony` port plus the AudioSocket listener.
pub struct AsteriskTelephony {
    config: AsteriskConfig,
    http: reqwest::Client,
    shared: Arc<Shared>,
    runtime: Arc<tokio::runtime::Runtime>,
}

impl std::fmt::Debug for AsteriskTelephony {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AsteriskTelephony")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub struct AudioSocketServer {
    pub listening_on: SocketAddr,
}

fn ari_error(status: reqwest::StatusCode, body: &Value) -> TelephonyError {
    let message = body["message"]
        .as_str()
        .or_else(|| body["error"].as_str())
        .unwrap_or("no details");
    let m = format!("Asterisk ARI HTTP {}: {message}", status.as_u16());
    if status.is_server_error() {
        TelephonyError::Unavailable(m)
    } else {
        TelephonyError::Rejected(m)
    }
}

fn safe_channel_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

impl AsteriskTelephony {
    pub fn new(
        config: AsteriskConfig,
        log: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Result<(Self, Arc<GatewaySlot>), String> {
        config.validate()?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("kiri-asterisk")
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .user_agent("kiri-voiceops")
            .build()
            .map_err(|e| e.to_string())?;
        let slot = Arc::new(GatewaySlot(Mutex::new(None)));
        let shared = Arc::new(Shared {
            gateway: slot.clone(),
            audio_ids: Mutex::new(HashMap::new()),
            channels: Mutex::new(HashMap::new()),
            keypads: Mutex::new(HashMap::new()),
            log,
        });
        Ok((
            Self {
                config,
                http,
                shared,
                runtime: Arc::new(runtime),
            },
            slot,
        ))
    }

    /// Connects the application and starts the AudioSocket listener.
    pub fn serve(
        &self,
        slot: &GatewaySlot,
        gateway: Arc<dyn PhoneCallGateway>,
    ) -> Result<AudioSocketServer, String> {
        *slot.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(gateway);
        let listener = self
            .runtime
            .block_on(tokio::net::TcpListener::bind(
                self.config.audiosocket_listen,
            ))
            .map_err(|e| format!("cannot listen on {}: {e}", self.config.audiosocket_listen))?;
        let listening_on = listener.local_addr().map_err(|e| e.to_string())?;
        self.runtime
            .spawn(follow_events(self.config.clone(), self.shared.clone()));
        let shared = self.shared.clone();
        self.runtime.spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, _)) => {
                        tokio::spawn(audiosocket::run(stream, shared.clone()));
                    }
                    Err(e) => {
                        (shared.log)(format!("audiosocket listener: {e}"));
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                }
            }
        });
        Ok(AudioSocketServer { listening_on })
    }

    async fn originate(
        &self,
        audio_id: &str,
        ring_timeout_secs: u32,
    ) -> Result<String, TelephonyError> {
        let timeout = ring_timeout_secs.to_string();
        let r = self
            .http
            .post(format!("{}/ari/channels", self.config.base()))
            .basic_auth(&self.config.ari_user, Some(&self.config.ari_password))
            .query(&[
                ("endpoint", self.config.endpoint.as_str()),
                ("extension", "s"),
                ("context", CONTEXT),
                ("priority", "1"),
                ("callerId", self.config.caller_id.as_str()),
                ("timeout", timeout.as_str()),
            ])
            .json(&json!({"variables": {
                "KIRI_AUDIOSOCKET_ID": audio_id,
                "KIRI_AUDIOSOCKET_TARGET": self.config.audiosocket_target,
            }}))
            .send()
            .await
            .map_err(|e| {
                TelephonyError::Unavailable(format!("Asterisk ARI: {}", e.without_url()))
            })?;
        let status = r.status();
        let body: Value = r.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            return Err(ari_error(status, &body));
        }
        body["id"]
            .as_str()
            .filter(|id| safe_channel_id(id))
            .map(str::to_owned)
            .ok_or_else(|| {
                TelephonyError::Unavailable("Asterisk answered without a channel id".into())
            })
    }

    /// Follows the channel until it is gone and reports each change.
    fn watch(&self, call_id: CallId, channel: String, max_duration: Duration) {
        let http = self.http.clone();
        let config = self.config.clone();
        let shared = self.shared.clone();
        self.runtime.spawn(async move {
            let report = |status: CallStatus| {
                let gateway = shared.gateway.clone();
                let call = call_id.clone();
                let update = ProviderCallUpdate {
                    provider_call_id: channel.clone(),
                    status,
                    at: SystemTime::now(),
                };
                tokio::task::spawn_blocking(move || gateway.call_status(&call, update))
            };
            let url = format!("{}/ari/channels/{channel}", config.base());
            let mut last = String::new();
            let mut answered_at: Option<Instant> = None;
            let mut misses = 0u32;
            loop {
                tokio::time::sleep(POLL).await;
                let r = http
                    .get(&url)
                    .basic_auth(&config.ari_user, Some(&config.ari_password))
                    .send()
                    .await;
                let r = match r {
                    Ok(r) => r,
                    Err(_) => {
                        misses += 1;
                        if misses > 20 {
                            let _ = report(CallStatus::Failed("Asterisk stopped answering".into()))
                                .await;
                            return;
                        }
                        continue;
                    }
                };
                misses = 0;
                if r.status() == reqwest::StatusCode::NOT_FOUND {
                    let end = if answered_at.is_some() {
                        CallStatus::Completed
                    } else {
                        CallStatus::NoAnswer
                    };
                    let _ = report(end).await;
                    return;
                }
                let body: Value = r.json().await.unwrap_or(Value::Null);
                let state = body["state"].as_str().unwrap_or("").to_owned();
                if state != last {
                    match state.as_str() {
                        "Ring" | "Ringing" => {
                            let _ = report(CallStatus::Ringing).await;
                        }
                        "Up" => {
                            answered_at = Some(Instant::now());
                            let _ = report(CallStatus::InProgress).await;
                        }
                        _ => {}
                    }
                    last = state;
                }
                if answered_at.is_some_and(|at| at.elapsed() > max_duration) {
                    (shared.log)(format!("call {call_id}: time limit reached, hanging up"));
                    let _ = http
                        .delete(&url)
                        .basic_auth(&config.ari_user, Some(&config.ari_password))
                        .send()
                        .await;
                }
            }
        });
    }
}

/// `ws(s)://…/ari/events?app=kiri&subscribeAll=true&api_key=user:password`
fn events_url(config: &AsteriskConfig) -> String {
    let base = config.base();
    let ws = base
        .strip_prefix("https://")
        .map(|r| format!("wss://{r}"))
        .or_else(|| base.strip_prefix("http://").map(|r| format!("ws://{r}")))
        .unwrap_or_else(|| base.to_owned());
    let enc = |s: &str| -> String {
        s.bytes()
            .map(|b| {
                if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                    (b as char).to_string()
                } else {
                    format!("%{b:02X}")
                }
            })
            .collect()
    };
    format!(
        "{ws}/ari/events?app=kiri&subscribeAll=true&api_key={}:{}",
        enc(&config.ari_user),
        enc(&config.ari_password)
    )
}

/// The digit of a `ChannelDtmfReceived` event, and its channel.
fn dtmf_event(text: &str) -> Option<(String, char)> {
    let v: Value = serde_json::from_str(text).ok()?;
    if v["type"].as_str()? != "ChannelDtmfReceived" {
        return None;
    }
    let digit = v["digit"].as_str()?.chars().next()?;
    let channel = v["channel"]["id"].as_str()?.to_owned();
    Some((channel, digit))
}

/// Follows ARI's event stream for keypad presses; reconnects with backoff.
async fn follow_events(config: AsteriskConfig, shared: Arc<Shared>) {
    let url = events_url(&config);
    let mut delay = Duration::from_secs(1);
    let mut reported = false;
    loop {
        match tokio_tungstenite::connect_async(url.as_str()).await {
            Ok((mut ws, _)) => {
                (shared.log)("asterisk events connected (keypad)".into());
                delay = Duration::from_secs(1);
                reported = false;
                while let Some(msg) = ws.next().await {
                    match msg {
                        Ok(Message::Text(text)) => {
                            if let Some((channel, digit)) = dtmf_event(&text) {
                                shared.keypad(&channel, digit);
                            }
                        }
                        Ok(Message::Close(_)) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
                (shared.log)("asterisk events disconnected; reconnecting".into());
            }
            Err(_) if !reported => {
                (shared.log)("asterisk events unavailable (keypad off until it connects)".into());
                reported = true;
            }
            Err(_) => {}
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(30));
    }
}

impl Telephony for AsteriskTelephony {
    fn place_call(
        &self,
        call_id: &CallId,
        _to: &PhoneNumber,
        ring_timeout_secs: u32,
        max_duration_secs: u32,
    ) -> Result<PlacedCall, TelephonyError> {
        let id = self
            .shared
            .issue_audio_id(call_id)
            .map_err(TelephonyError::Unavailable)?;
        let channel = self
            .runtime
            .block_on(self.originate(&uuid_string(&id), ring_timeout_secs))?;
        {
            let mut channels = self.shared.channels.lock().unwrap_or_else(|e| e.into_inner());
            if channels.len() > 64 {
                channels.clear();
            }
            channels.insert(channel.clone(), call_id.clone());
        }
        self.watch(
            call_id.clone(),
            channel.clone(),
            Duration::from_secs(u64::from(max_duration_secs.max(60))),
        );
        Ok(PlacedCall {
            provider_call_id: channel,
            status: CallStatus::Queued,
        })
    }

    fn hang_up(&self, provider_call_id: &str) -> Result<(), TelephonyError> {
        if !safe_channel_id(provider_call_id) {
            return Err(TelephonyError::Rejected(
                "not an Asterisk channel id".into(),
            ));
        }
        let url = format!("{}/ari/channels/{provider_call_id}", self.config.base());
        self.runtime.block_on(async {
            let r = self
                .http
                .delete(&url)
                .basic_auth(&self.config.ari_user, Some(&self.config.ari_password))
                .send()
                .await
                .map_err(|e| {
                    TelephonyError::Unavailable(format!("Asterisk ARI: {}", e.without_url()))
                })?;
            let status = r.status();
            if status.is_success() || status == reqwest::StatusCode::NOT_FOUND {
                Ok(())
            } else {
                let body: Value = r.json().await.unwrap_or(Value::Null);
                Err(ari_error(status, &body))
            }
        })
    }

    fn describe(&self) -> String {
        format!(
            "Asterisk {} via {}",
            self.config.endpoint,
            self.config.base()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> AsteriskConfig {
        AsteriskConfig {
            ari_url: "http://127.0.0.1:8088/".into(),
            ari_user: "kiri".into(),
            ari_password: "secret".into(),
            endpoint: "PJSIP/owner".into(),
            audiosocket_listen: "127.0.0.1:0".parse().unwrap(),
            audiosocket_target: "host.docker.internal:9092".into(),
            caller_id: "Kiri".into(),
        }
    }

    #[test]
    fn config_is_checked_and_never_shows_the_password() {
        assert!(config().validate().is_ok());
        assert!(!format!("{:?}", config()).contains("secret"));
        let mut c = config();
        c.endpoint = "owner".into();
        assert!(c.validate().is_err());
        let mut c = config();
        c.audiosocket_target = "nohost".into();
        assert!(c.validate().is_err());
        assert_eq!(config().base(), "http://127.0.0.1:8088");
    }

    #[test]
    fn uuids_are_formatted_for_asterisk() {
        let id = [
            0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0x01, 0x23, 0x45, 0x67, 0x89, 0xab,
            0xcd, 0xef,
        ];
        assert_eq!(uuid_string(&id), "01234567-89ab-cdef-0123-456789abcdef");
    }

    #[test]
    fn keypad_events_are_parsed_and_the_url_is_encoded() {
        let ev = r#"{"type":"ChannelDtmfReceived","digit":"7","duration_ms":120,"channel":{"id":"1733.5","name":"PJSIP/owner-1"}}"#;
        assert_eq!(dtmf_event(ev), Some(("1733.5".into(), '7')));
        assert_eq!(dtmf_event(r#"{"type":"StasisStart"}"#), None);
        let mut c = config();
        c.ari_password = "p@ss word".into();
        assert_eq!(
            events_url(&c),
            "ws://127.0.0.1:8088/ari/events?app=kiri&subscribeAll=true&api_key=kiri:p%40ss%20word"
        );
    }

    #[test]
    fn channel_ids_are_restricted() {
        assert!(safe_channel_id("1733400000.12"));
        assert!(!safe_channel_id("../asterisk/info"));
        assert!(!safe_channel_id(""));
    }
}
