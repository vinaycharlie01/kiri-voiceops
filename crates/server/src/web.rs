//! The web dashboard: a driving adapter over `VoiceOpsService`, like the
//! desktop UI. Pages are rendered in Rust (`pages`); actions are plain form
//! posts that redirect back.
//!
//! Security: HTTP Basic authentication on everything but `/healthz`
//! (required beyond localhost, compared in constant time), and form posts
//! must come from this site (`Sec-Fetch-Site` / `Origin`), so another site
//! cannot make a signed-in browser act.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Form, Path, Query, Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use kai_application::voiceops::VoiceOpsService;
use kai_domain::voiceops::{
    ApprovalId, AudioChunk, CallId, ConversationInput, ConversationLink, ConversationOutput,
    IncidentId, RestrictionId, Speaker,
};
use kiri_voiceops_bootstrap::Settings;
use serde::Deserialize;

use crate::pages;

#[derive(Clone)]
pub struct WebConfig {
    pub listen: SocketAddr,
    pub user: String,
    pub password: Option<String>,
    /// The port is published on localhost only (a container behind
    /// `127.0.0.1:8080:8080`): no password needed even on 0.0.0.0.
    pub local_only: bool,
}

impl std::fmt::Debug for WebConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebConfig")
            .field("listen", &self.listen)
            .field("user", &self.user)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

impl WebConfig {
    pub fn from_settings(settings: &Settings, listen: Option<SocketAddr>) -> Result<Self, String> {
        let listen = match listen {
            Some(l) => l,
            None => settings
                .get("KIRI_WEB_LISTEN")
                .map(|v| v.parse().map_err(|_| format!("KIRI_WEB_LISTEN: bad address {v}")))
                .transpose()?
                .unwrap_or_else(|| "127.0.0.1:8080".parse().expect("valid address")),
        };
        let c = Self {
            listen,
            user: settings
                .get("KIRI_WEB_USER")
                .unwrap_or_else(|| "admin".into()),
            password: settings.get("KIRI_WEB_PASSWORD"),
            local_only: settings
                .get("KIRI_WEB_LOCAL_ONLY")
                .is_some_and(|v| matches!(v.as_str(), "1" | "true" | "yes")),
        };
        c.check()?;
        Ok(c)
    }

    /// The dashboard can restart containers and place calls: beyond
    /// localhost it must have a password, and a real one.
    fn check(&self) -> Result<(), String> {
        match &self.password {
            None if !self.listen.ip().is_loopback() && !self.local_only => Err(format!(
                "the dashboard listens on {} but KIRI_WEB_PASSWORD is not set; set it (12+ characters) or listen on 127.0.0.1",
                self.listen
            )),
            Some(p) if p.len() < 12 => {
                Err("KIRI_WEB_PASSWORD must be at least 12 characters".into())
            }
            _ => Ok(()),
        }
    }
}

struct AppState {
    service: Arc<VoiceOpsService>,
    web: WebConfig,
}

type Shared = Arc<AppState>;

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// `Authorization: Basic …` matches the configured user and password.
pub fn authorized(headers: &HeaderMap, user: &str, password: Option<&str>) -> bool {
    let Some(password) = password else {
        return true; // localhost only: checked at startup
    };
    let Some(given) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Basic "))
        .and_then(|b| STANDARD.decode(b.trim()).ok())
    else {
        return false;
    };
    let expected = format!("{user}:{password}");
    constant_time_eq(&given, expected.as_bytes())
}

/// A state-changing request comes from this site.
pub fn same_site(headers: &HeaderMap) -> bool {
    let h = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    if let Some(site) = h("sec-fetch-site") {
        return matches!(site, "same-origin" | "none");
    }
    match (h("origin"), h("host")) {
        (Some(origin), Some(host)) => origin
            .split("://")
            .nth(1)
            .is_some_and(|o| o.trim_end_matches('/') == host),
        (None, _) => true, // not a browser form post (curl, scripts with credentials)
        _ => false,
    }
}

async fn guard(State(s): State<Shared>, req: Request, next: Next) -> Response {
    if req.uri().path() == "/healthz" {
        return next.run(req).await;
    }
    if !authorized(req.headers(), &s.web.user, s.web.password.as_deref()) {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Basic realm=\"Kiri VoiceOps\"")],
            "sign in required",
        )
            .into_response();
    }
    if req.method() == Method::POST && !same_site(req.headers()) {
        return (StatusCode::FORBIDDEN, "cross-site request refused").into_response();
    }
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    h.insert(header::X_FRAME_OPTIONS, "DENY".parse().expect("valid"));
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        "default-src 'self'; style-src 'unsafe-inline'; script-src 'self'; connect-src 'self'; media-src 'self'; form-action 'self'"
            .parse()
            .expect("valid"),
    );
    h.insert(header::CACHE_CONTROL, "no-store".parse().expect("valid"));
    res
}

#[derive(Deserialize)]
struct Flash {
    msg: Option<String>,
}

fn back(to: &str, msg: impl AsRef<str>) -> Redirect {
    let enc: String = msg
        .as_ref()
        .bytes()
        .take(200)
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect();
    Redirect::to(&format!("{to}?msg={enc}"))
}

/// Service calls can block (placing a call talks to the provider): never
/// on the async workers.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(f)
        .await
        .expect("service task panicked")
}

async fn dashboard(State(s): State<Shared>, Query(f): Query<Flash>) -> Html<String> {
    Html(pages::dashboard(&s.service.snapshot(), f.msg.as_deref()))
}

async fn voice(State(s): State<Shared>, Query(f): Query<Flash>) -> Html<String> {
    Html(pages::voice(&s.service.snapshot(), f.msg.as_deref()))
}

async fn voice_approvals(State(s): State<Shared>) -> Html<String> {
    Html(pages::voice_approvals(&s.service.snapshot()))
}

async fn phone(State(s): State<Shared>, Query(f): Query<Flash>) -> Html<String> {
    Html(pages::phone(&s.service.snapshot(), f.msg.as_deref()))
}

async fn incidents(State(s): State<Shared>, Query(f): Query<Flash>) -> Html<String> {
    let snap = s.service.snapshot();
    let selected = snap
        .incidents
        .iter()
        .find(|i| i.is_open())
        .or_else(|| snap.incidents.first());
    Html(pages::incidents(&snap, selected, f.msg.as_deref()))
}

async fn incident(
    State(s): State<Shared>,
    Path(id): Path<String>,
    Query(f): Query<Flash>,
) -> Response {
    let snap = s.service.snapshot();
    match snap.incidents.iter().find(|i| i.id.as_str() == id) {
        Some(i) => Html(pages::incidents(&snap, Some(i), f.msg.as_deref())).into_response(),
        None => (StatusCode::NOT_FOUND, "no such incident").into_response(),
    }
}

async fn voice_js() -> Response {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        include_str!("../static/voice.js"),
    )
        .into_response()
}

async fn live_js() -> Response {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        include_str!("../static/live.js"),
    )
        .into_response()
}

async fn decide(State(s): State<Shared>, Path((id, verb)): Path<(String, String)>) -> Response {
    let Some(approval) = ApprovalId::new(id) else {
        return (StatusCode::BAD_REQUEST, "bad approval id").into_response();
    };
    let approve = match verb.as_str() {
        "approve" => true,
        "deny" => false,
        _ => return (StatusCode::NOT_FOUND, "approve or deny").into_response(),
    };
    let svc = s.service.clone();
    match blocking(move || svc.decide_from_desktop(&approval, approve)).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => (StatusCode::CONFLICT, e).into_response(),
    }
}

async fn hang_up(State(s): State<Shared>, Path(id): Path<String>) -> Redirect {
    let Some(call) = CallId::new(id) else {
        return back("/phone", "bad call id");
    };
    let svc = s.service.clone();
    blocking(move || svc.hang_up(&call)).await;
    back("/phone", "Hanging up")
}

/// Browser voice: the page's microphone, as a conversation with Kiri.
async fn voice_ws(State(s): State<Shared>, headers: HeaderMap, ws: WebSocketUpgrade) -> Response {
    if !same_site(&headers) {
        return (StatusCode::FORBIDDEN, "cross-site request refused").into_response();
    }
    let svc = s.service.clone();
    ws.max_message_size(256 << 10)
        .on_upgrade(move |socket| voice_session(socket, svc))
}

/// Browser audio arrives as 16 kHz PCM16 (little-endian) binary frames.
const BROWSER_RATE: u32 = 16_000;

fn event(v: serde_json::Value) -> Message {
    Message::Text(v.to_string().into())
}

async fn voice_session(mut socket: WebSocket, service: Arc<VoiceOpsService>) {
    let opened = blocking(move || service.open_remote_voice(BROWSER_RATE)).await;
    let ConversationLink { input, output, .. } = match opened {
        Ok(link) => link,
        Err(e) => {
            let _ = socket
                .send(event(serde_json::json!({"type": "closed", "error": e})))
                .await;
            return;
        }
    };
    // The conversation's output is a blocking channel: relay it.
    let (tx, mut rx) = tokio::sync::mpsc::channel::<ConversationOutput>(512);
    std::thread::spawn(move || {
        while let Ok(o) = output.recv() {
            let closed = matches!(o, ConversationOutput::Closed(_));
            if tx.blocking_send(o).is_err() || closed {
                break;
            }
        }
    });
    loop {
        tokio::select! {
            msg = socket.recv() => {
                match msg {
                    Some(Ok(Message::Binary(bytes))) => {
                        let samples: Vec<i16> = bytes
                            .chunks_exact(2)
                            .map(|b| i16::from_le_bytes([b[0], b[1]]))
                            .collect();
                        let chunk = AudioChunk { sample_rate: BROWSER_RATE, samples };
                        if let Err(std::sync::mpsc::TrySendError::Disconnected(_)) =
                            input.try_send(ConversationInput::Audio(chunk))
                        {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    Some(Ok(_)) => {}
                }
            }
            out = rx.recv() => {
                let sent = match out {
                    Some(ConversationOutput::Audio(chunk)) => {
                        let mut frame = Vec::with_capacity(4 + chunk.samples.len() * 2);
                        frame.extend_from_slice(&chunk.sample_rate.to_le_bytes());
                        for s in &chunk.samples {
                            frame.extend_from_slice(&s.to_le_bytes());
                        }
                        socket.send(Message::Binary(frame.into())).await
                    }
                    Some(ConversationOutput::ClearPlayback) => {
                        socket.send(event(serde_json::json!({"type": "clear"}))).await
                    }
                    Some(ConversationOutput::Transcript { speaker, text }) => {
                        let who = match speaker {
                            Speaker::User => "you",
                            Speaker::Agent => "kiri",
                            Speaker::System => "sys",
                        };
                        socket
                            .send(event(serde_json::json!({"type": "transcript", "speaker": who, "text": text})))
                            .await
                    }
                    Some(ConversationOutput::State(state)) => {
                        socket
                            .send(event(serde_json::json!({"type": "state", "state": state.label()})))
                            .await
                    }
                    Some(ConversationOutput::EndCall) => {
                        socket.send(event(serde_json::json!({"type": "end"}))).await
                    }
                    Some(ConversationOutput::Closed(error)) => {
                        let _ = socket
                            .send(event(serde_json::json!({"type": "closed", "error": error})))
                            .await;
                        break;
                    }
                    None => break,
                };
                if sent.is_err() {
                    break;
                }
            }
        }
    }
    let _ = input.try_send(ConversationInput::Hangup);
}

async fn call_now(State(s): State<Shared>, Path(id): Path<String>) -> Redirect {
    let Some(incident) = IncidentId::new(id.clone()) else {
        return back("/", "bad incident id");
    };
    let svc = s.service.clone();
    let msg = match blocking(move || svc.call_now(&incident)).await {
        Ok(call) => format!("Call {call} requested"),
        Err(e) => format!("Call not placed: {e}"),
    };
    back(&format!("/incidents/{id}"), msg)
}

async fn investigate(State(s): State<Shared>, Path(id): Path<String>) -> Redirect {
    let Some(incident) = IncidentId::new(id.clone()) else {
        return back("/", "bad incident id");
    };
    let svc = s.service.clone();
    blocking(move || svc.investigate(&incident)).await;
    back(&format!("/incidents/{id}"), "Investigation re-run")
}

async fn dismiss(State(s): State<Shared>, Path(id): Path<String>) -> Redirect {
    let Some(incident) = IncidentId::new(id) else {
        return back("/", "bad incident id");
    };
    let svc = s.service.clone();
    blocking(move || svc.dismiss(&incident)).await;
    back("/", "Incident dismissed")
}

#[derive(Deserialize)]
struct CallsForm {
    enabled: String,
}

async fn set_calls(State(s): State<Shared>, Form(f): Form<CallsForm>) -> Redirect {
    let on = f.enabled == "on";
    let svc = s.service.clone();
    blocking(move || svc.set_calls_enabled(on)).await;
    back("/phone", if on { "Calls enabled" } else { "Calls disabled" })
}

async fn test_call(State(s): State<Shared>) -> Redirect {
    let svc = s.service.clone();
    let msg = match blocking(move || svc.test_call()).await {
        Ok(call) => format!("Test call {call} requested"),
        Err(e) => format!("Test call not placed: {e}"),
    };
    back("/phone", msg)
}

async fn lift(State(s): State<Shared>, Path(id): Path<String>) -> Redirect {
    let Some(r) = RestrictionId::new(id) else {
        return back("/", "bad restriction id");
    };
    let svc = s.service.clone();
    blocking(move || svc.lift_restriction(&r)).await;
    back("/", "Restriction lifted")
}

pub fn router(service: Arc<VoiceOpsService>, web: WebConfig) -> Router {
    let state = Arc::new(AppState { service, web });
    Router::new()
        .route("/", get(dashboard))
        .route("/voice", get(voice))
        .route("/voice/approvals", get(voice_approvals))
        .route("/voice/ws", get(voice_ws))
        .route("/phone", get(phone))
        .route("/incidents", get(incidents))
        .route("/incidents/{id}", get(incident))
        .route("/approvals/{id}/{verb}", post(decide))
        .route("/calls/{id}/hangup", post(hang_up))
        .route("/static/voice.js", get(voice_js))
        .route("/static/live.js", get(live_js))
        .route("/incidents/{id}/call", post(call_now))
        .route("/incidents/{id}/investigate", post(investigate))
        .route("/incidents/{id}/dismiss", post(dismiss))
        .route("/calls", post(set_calls))
        .route("/calls/test", post(test_call))
        .route("/restrictions/{id}/lift", post(lift))
        .route("/healthz", get(|| async { "ok" }))
        .layer(middleware::from_fn_with_state(state.clone(), guard))
        .with_state(state)
}

pub async fn serve(web: WebConfig, service: Arc<VoiceOpsService>) -> Result<(), String> {
    let listener = tokio::net::TcpListener::bind(web.listen)
        .await
        .map_err(|e| format!("cannot listen on {}: {e}", web.listen))?;
    eprintln!(
        "kiri-voiceops: dashboard on http://{}{}",
        web.listen,
        if web.password.is_some() {
            " (sign-in required)"
        } else {
            " (local only, no sign-in)"
        }
    );
    axum::serve(listener, router(service, web))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .map_err(|e| format!("dashboard stopped: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(*k, v.parse().unwrap());
        }
        h
    }

    #[test]
    fn basic_auth_is_checked() {
        let good = format!("Basic {}", STANDARD.encode("admin:correct horse battery"));
        let bad = format!("Basic {}", STANDARD.encode("admin:wrong"));
        let pw = Some("correct horse battery");
        assert!(authorized(&headers(&[("authorization", &good)]), "admin", pw));
        assert!(!authorized(&headers(&[("authorization", &bad)]), "admin", pw));
        assert!(!authorized(&HeaderMap::new(), "admin", pw));
        assert!(authorized(&HeaderMap::new(), "admin", None));
    }

    #[test]
    fn cross_site_posts_are_refused() {
        assert!(same_site(&headers(&[("sec-fetch-site", "same-origin")])));
        assert!(!same_site(&headers(&[("sec-fetch-site", "cross-site")])));
        assert!(same_site(&headers(&[
            ("origin", "http://vm.example:8080"),
            ("host", "vm.example:8080")
        ])));
        assert!(!same_site(&headers(&[
            ("origin", "https://evil.example"),
            ("host", "vm.example:8080")
        ])));
    }

    #[test]
    fn a_public_dashboard_needs_a_real_password() {
        let c = |listen: &str, pw: Option<&str>| WebConfig {
            listen: listen.parse().unwrap(),
            user: "admin".into(),
            password: pw.map(str::to_owned),
            local_only: false,
        };
        assert!(c("127.0.0.1:8080", None).check().is_ok());
        assert!(c("0.0.0.0:8080", None).check().is_err());
        assert!(c("0.0.0.0:8080", Some("short")).check().is_err());
        assert!(c("0.0.0.0:8080", Some("a long enough secret")).check().is_ok());
        let mut local = c("0.0.0.0:8080", None);
        local.local_only = true;
        assert!(local.check().is_ok(), "published on localhost only");
        assert!(!format!("{:?}", c("0.0.0.0:8080", Some("a long enough secret"))).contains("secret"));
    }
}
