//! Kai's telephony adapter for Twilio Voice.
//!
//! - [`TwilioTelephony`] implements the domain's `Telephony` port: it places
//!   an outbound call through Twilio's REST API with inline TwiML that
//!   `<Connect>`s a bidirectional Media Stream back to Kiri, and asks for
//!   status callbacks.
//! - [`TwilioServer`] is the public endpoint Twilio reaches (through a tunnel
//!   in development): `POST /twilio/status` (validated with
//!   `X-Twilio-Signature`) and `GET /twilio/media` (WebSocket; the handshake
//!   signature is checked when present, and every stream must present the
//!   per-call, single-use token that only Twilio received in the TwiML).
//!   It drives the application through the `PhoneCallGateway` port.
//!
//! Audio: Twilio streams μ-law 8 kHz; it is decoded to PCM16 8 kHz for the
//! conversation (Gemini resamples input itself), and the agent's 24 kHz
//! PCM is low-pass decimated to 8 kHz and μ-law encoded on the way back.

#![forbid(unsafe_code)]

pub mod audio;
mod media;
pub mod rest;
pub mod signature;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{OriginalUri, State, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use kai_domain::voiceops::{
    CallId, CallStatus, PhoneCallGateway, PhoneNumber, PlacedCall, ProviderCallUpdate, Telephony,
    TelephonyError,
};

pub use rest::Rest;

/// Tokens live this long (enough to ring and answer).
const TOKEN_TTL: Duration = Duration::from_secs(15 * 60);
/// Largest status callback body accepted.
const MAX_FORM: usize = 16 << 10;

/// Settings from `TWILIO_*` and `KIRI_PUBLIC_BASE_URL`.
#[derive(Clone)]
pub struct TwilioConfig {
    pub account_sid: String,
    pub auth_token: String,
    pub from: PhoneNumber,
    /// `https://…`, publicly reachable by Twilio (a tunnel in development).
    pub public_base_url: String,
    /// Where the webhook server listens locally, e.g. `127.0.0.1:8787`.
    pub listen: SocketAddr,
}

impl std::fmt::Debug for TwilioConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TwilioConfig")
            .field("from", &self.from)
            .field("public_base_url", &self.public_base_url)
            .field("listen", &self.listen)
            .finish_non_exhaustive()
    }
}

impl TwilioConfig {
    /// Checks the settings; errors never include secret values.
    pub fn validate(&self) -> Result<(), String> {
        if !(self.account_sid.starts_with("AC") && self.account_sid.len() == 34) {
            return Err("TWILIO_ACCOUNT_SID must look like AC… (34 characters)".into());
        }
        if self.auth_token.len() < 16 {
            return Err("TWILIO_AUTH_TOKEN looks wrong".into());
        }
        let base = self.public_base_url.trim_end_matches('/');
        if !base.starts_with("https://") || base.contains('?') || base.contains('#') {
            return Err(
                "KIRI_PUBLIC_BASE_URL must be an https:// URL Twilio can reach (e.g. your tunnel)"
                    .into(),
            );
        }
        Ok(())
    }

    fn base(&self) -> &str {
        self.public_base_url.trim_end_matches('/')
    }

    pub fn status_url(&self, call: &CallId) -> String {
        format!("{}/twilio/status?call={call}", self.base())
    }

    /// Where Twilio fetches the call's TwiML. Trial accounts may not send
    /// inline `Twiml`, so the call is created with this `Url` instead.
    pub fn twiml_url(&self, call: &CallId) -> String {
        format!("{}/twilio/twiml?call={call}", self.base())
    }

    pub fn media_url(&self) -> String {
        format!(
            "wss://{}/twilio/media",
            self.base().trim_start_matches("https://")
        )
    }
}

/// State shared by the REST side and the server.
pub(crate) struct Shared {
    pub gateway: Arc<dyn PhoneCallGateway>,
    pub auth_token: String,
    pub public_base: String,
    tokens: Mutex<HashMap<CallId, (String, Instant)>>,
    /// TwiML waiting for Twilio to fetch it from `/twilio/twiml`.
    twiml: Mutex<HashMap<CallId, (String, Instant)>>,
    pub log: Arc<dyn Fn(String) + Send + Sync>,
}

impl Shared {
    /// Single use, constant-time comparison, expiring.
    pub fn take_token(&self, call: &CallId, presented: &str) -> bool {
        let mut tokens = self.tokens.lock().unwrap_or_else(|e| e.into_inner());
        tokens.retain(|_, (_, at)| at.elapsed() < TOKEN_TTL);
        match tokens.remove(call) {
            Some((expected, _)) => {
                expected.len() == presented.len()
                    && expected
                        .bytes()
                        .zip(presented.bytes())
                        .fold(0u8, |acc, (a, b)| acc | (a ^ b))
                        == 0
            }
            None => false,
        }
    }

    fn issue_token(&self, call: &CallId) -> Result<String, String> {
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).map_err(|e| format!("no randomness: {e}"))?;
        let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        self.tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(call.clone(), (token.clone(), Instant::now()));
        Ok(token)
    }
}

/// The Twilio side of Kiri: the `Telephony` port plus the webhook server.
pub struct TwilioTelephony {
    config: TwilioConfig,
    rest: Rest,
    shared: Arc<Shared>,
    runtime: Arc<tokio::runtime::Runtime>,
}

impl std::fmt::Debug for TwilioTelephony {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TwilioTelephony")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

/// The running webhook server.
#[derive(Debug)]
pub struct TwilioServer {
    pub listening_on: SocketAddr,
}

/// Two-phase construction: the server needs the gateway (the application),
/// and the application needs the telephony port. Build the port first,
/// then [`TwilioTelephony::serve`] once the application exists.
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

    fn open_conversation(
        &self,
        call_id: &CallId,
    ) -> Result<kai_domain::voiceops::ConversationLink, String> {
        let g = self.0.lock().unwrap_or_else(|e| e.into_inner()).clone();
        g.ok_or("Kiri is still starting".to_owned())?
            .open_conversation(call_id)
    }
}

impl TwilioTelephony {
    pub fn new(
        config: TwilioConfig,
        log: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Result<(Self, Arc<GatewaySlot>), String> {
        config.validate()?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("kiri-twilio")
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        let slot = Arc::new(GatewaySlot(Mutex::new(None)));
        let shared = Arc::new(Shared {
            gateway: slot.clone(),
            auth_token: config.auth_token.clone(),
            public_base: config.base().to_owned(),
            tokens: Mutex::new(HashMap::new()),
            twiml: Mutex::new(HashMap::new()),
            log,
        });
        let rest = Rest::new(config.account_sid.clone(), config.auth_token.clone())?;
        Ok((
            Self {
                config,
                rest,
                shared,
                runtime: Arc::new(runtime),
            },
            slot,
        ))
    }

    /// Connects the application and starts listening.
    pub fn serve(
        &self,
        slot: &GatewaySlot,
        gateway: Arc<dyn PhoneCallGateway>,
    ) -> Result<TwilioServer, String> {
        *slot.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(gateway);
        let listener = self
            .runtime
            .block_on(tokio::net::TcpListener::bind(self.config.listen))
            .map_err(|e| format!("cannot listen on {}: {e}", self.config.listen))?;
        let listening_on = listener.local_addr().map_err(|e| e.to_string())?;
        let app = router(self.shared.clone());
        let log = self.shared.log.clone();
        self.runtime.spawn(async move {
            if let Err(e) = axum::serve(listener, app).await {
                log(format!("twilio webhook server stopped: {e}"));
            }
        });
        Ok(TwilioServer { listening_on })
    }
}

impl Telephony for TwilioTelephony {
    fn place_call(
        &self,
        call_id: &CallId,
        to: &PhoneNumber,
        ring_timeout_secs: u32,
        max_duration_secs: u32,
    ) -> Result<PlacedCall, TelephonyError> {
        let token = self
            .shared
            .issue_token(call_id)
            .map_err(TelephonyError::Unavailable)?;
        let twiml = rest::connect_twiml(&self.config.media_url(), call_id, &token);
        {
            let mut pending = self.shared.twiml.lock().unwrap_or_else(|e| e.into_inner());
            pending.retain(|_, (_, at)| at.elapsed() < TOKEN_TTL);
            pending.insert(call_id.clone(), (twiml, Instant::now()));
        }
        let twiml_url = self.config.twiml_url(call_id);
        let status_url = self.config.status_url(call_id);
        self.runtime.block_on(self.rest.create_call(
            to.as_e164(),
            self.config.from.as_e164(),
            &twiml_url,
            &status_url,
            ring_timeout_secs,
            max_duration_secs,
        ))
    }

    fn hang_up(&self, provider_call_id: &str) -> Result<(), TelephonyError> {
        self.runtime.block_on(self.rest.end_call(provider_call_id))
    }

    fn describe(&self) -> String {
        format!(
            "Twilio from {} via {}",
            self.config.from.masked(),
            self.config.base()
        )
    }
}

fn router(shared: Arc<Shared>) -> Router {
    Router::new()
        .route("/twilio/status", post(status_callback))
        .route("/twilio/twiml", post(twiml_fetch))
        .route("/twilio/media", get(media_stream))
        .route("/health", get(|| async { "ok" }))
        .with_state(shared)
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

/// Serves the TwiML for a call Kiri placed. Signed like status callbacks.
async fn twiml_fetch(
    State(shared): State<Arc<Shared>>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if body.len() > MAX_FORM {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    }
    let params: Vec<(String, String)> = form_urlencoded::parse(&body).into_owned().collect();
    let url = format!(
        "{}{}",
        shared.public_base,
        uri.path_and_query().map_or("", |p| p.as_str())
    );
    let valid = header(&headers, "x-twilio-signature")
        .is_some_and(|sig| signature::is_valid(&shared.auth_token, &url, &params, sig));
    if !valid {
        (shared.log)("rejected a TwiML fetch with a missing or invalid Twilio signature".into());
        return StatusCode::FORBIDDEN.into_response();
    }
    let call = uri
        .query()
        .and_then(|q| {
            form_urlencoded::parse(q.as_bytes())
                .find(|(k, _)| k == "call")
                .map(|(_, v)| v.into_owned())
        })
        .and_then(CallId::new);
    let twiml = call.and_then(|c| {
        let pending = shared.twiml.lock().unwrap_or_else(|e| e.into_inner());
        pending
            .get(&c)
            .filter(|(_, at)| at.elapsed() < TOKEN_TTL)
            .map(|(t, _)| t.clone())
    });
    match twiml {
        Some(t) => ([("content-type", "text/xml")], t).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn status_callback(
    State(shared): State<Arc<Shared>>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if body.len() > MAX_FORM {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    }
    let params: Vec<(String, String)> = form_urlencoded::parse(&body).into_owned().collect();
    // Twilio signs the URL it called: our public base plus path and query.
    let url = format!(
        "{}{}",
        shared.public_base,
        uri.path_and_query().map_or("", |p| p.as_str())
    );
    let valid = header(&headers, "x-twilio-signature")
        .is_some_and(|sig| signature::is_valid(&shared.auth_token, &url, &params, sig));
    if !valid {
        (shared.log)(
            "rejected a status callback with a missing or invalid Twilio signature".into(),
        );
        return StatusCode::FORBIDDEN.into_response();
    }
    let call = uri
        .query()
        .and_then(|q| {
            form_urlencoded::parse(q.as_bytes())
                .find(|(k, _)| k == "call")
                .map(|(_, v)| v.into_owned())
        })
        .and_then(CallId::new);
    let field = |k: &str| {
        params
            .iter()
            .find(|(name, _)| name == k)
            .map(|(_, v)| v.as_str())
    };
    let (Some(call), Some(sid), Some(status)) = (call, field("CallSid"), field("CallStatus"))
    else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let update = ProviderCallUpdate {
        provider_call_id: sid.to_owned(),
        status: CallStatus::parse(status),
        at: SystemTime::now(),
    };
    let gateway = shared.gateway.clone();
    let _ = tokio::task::spawn_blocking(move || gateway.call_status(&call, update)).await;
    StatusCode::NO_CONTENT.into_response()
}

async fn media_stream(
    State(shared): State<Arc<Shared>>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    // Twilio signs the handshake; check it when present. Every stream must
    // still present its call's one-time token, checked in `media::run`.
    if let Some(sig) = header(&headers, "x-twilio-signature") {
        let path = uri.path_and_query().map_or("/twilio/media", |p| p.as_str());
        let host = shared.public_base.trim_start_matches("https://");
        let candidates = [
            format!("wss://{host}{path}"),
            format!("https://{host}{path}"),
        ];
        if !candidates
            .iter()
            .any(|u| signature::is_valid(&shared.auth_token, u, &[], sig))
        {
            (shared.log)("rejected a media stream with an invalid Twilio signature".into());
            return StatusCode::FORBIDDEN.into_response();
        }
    }
    ws.max_message_size(256 << 10)
        .on_upgrade(move |socket| media::run(socket, shared))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> TwilioConfig {
        TwilioConfig {
            account_sid: format!("AC{}", "0".repeat(32)),
            auth_token: "0123456789abcdef0123".into(),
            from: PhoneNumber::parse("+15550002222").unwrap(),
            public_base_url: "https://kiri.example/".into(),
            listen: "127.0.0.1:0".parse().unwrap(),
        }
    }

    #[test]
    fn urls_follow_the_public_base() {
        let c = config();
        assert!(c.validate().is_ok());
        assert_eq!(
            c.status_url(&CallId::new("call-1").unwrap()),
            "https://kiri.example/twilio/status?call=call-1"
        );
        assert_eq!(c.media_url(), "wss://kiri.example/twilio/media");
        let insecure = TwilioConfig {
            public_base_url: "http://localhost:8787".into(),
            ..config()
        };
        assert!(
            insecure.validate().is_err(),
            "Twilio needs a public https endpoint"
        );
        assert!(!format!("{:?}", config()).contains("0123456789abcdef"));
    }

    #[test]
    fn tokens_are_single_use_and_exact() {
        let shared = Shared {
            gateway: Arc::new(GatewaySlot(Mutex::new(None))),
            auth_token: String::new(),
            public_base: String::new(),
            tokens: Mutex::new(HashMap::new()),
            twiml: Mutex::new(HashMap::new()),
            log: Arc::new(|_| {}),
        };
        let call = CallId::new("call-9").unwrap();
        let token = shared.issue_token(&call).unwrap();
        assert_eq!(token.len(), 64);
        assert!(!shared.take_token(&call, "wrong"));
        // A wrong guess burns the token: no brute force.
        assert!(!shared.take_token(&call, &token));
        let token = shared.issue_token(&call).unwrap();
        assert!(shared.take_token(&call, &token));
        assert!(!shared.take_token(&call, &token), "single use");
    }
}
