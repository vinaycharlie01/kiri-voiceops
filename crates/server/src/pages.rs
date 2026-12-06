//! The web dashboard's pages, rendered in Rust from a `VoiceOpsSnapshot`:
//! the same four views as the Kiri VoiceOps desktop app (Dashboard, Voice,
//! Phone, Incidents). Pure functions; every value from incidents, logs, the
//! model or the owner is escaped.

use std::fmt::Write as _;
use std::time::SystemTime;

use kai_application::voiceops::VoiceOpsSnapshot;
use kai_domain::voiceops::{
    ApprovalStatus, Channel, CostEstimate, Incident, IncidentStage, Severity, Speaker,
};

/// HTML-escapes text and attribute values.
pub fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

fn ago(now: SystemTime, t: SystemTime) -> String {
    match now.duration_since(t) {
        Ok(d) if d.as_secs() < 60 => format!("{}s ago", d.as_secs()),
        Ok(d) if d.as_secs() < 3600 => format!("{}m ago", d.as_secs() / 60),
        Ok(d) if d.as_secs() < 86_400 => format!("{}h ago", d.as_secs() / 3600),
        Ok(d) => format!("{}d ago", d.as_secs() / 86_400),
        Err(_) => "just now".into(),
    }
}

fn millis(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms} ms")
    } else {
        format!("{:.1} s", ms as f64 / 1000.0)
    }
}

fn metric_label(name: &str) -> String {
    match name {
        "detection" => "Docker event → detection".into(),
        "investigation" => "Investigation".into(),
        "call_initiation" => "Call requested → placed".into(),
        "voice_first_response" => "Call answered → Kiri speaks".into(),
        "voice_response_latency" => "Voice response".into(),
        "last_tool_latency" => "Last tool call".into(),
        "approval_wait" => "Read-back → approval".into(),
        "recovery" => "Approval → recovered".into(),
        "resolution" => "Detected → resolved".into(),
        other => {
            let mut s = other.replace('_', " ");
            if let Some(f) = s.get_mut(0..1) {
                f.make_ascii_uppercase();
            }
            s
        }
    }
}

const STYLE: &str = r#"
:root{--bg:#0f1117;--panel:#161922;--card:#191c26;--line:#2a2e3b;--text:#e6e8ee;--muted:#8a91a3;--dim:#5d6476;
--accent:#8b5cf6;--accent2:#6d4bd1;--ok:#3ecf74;--okbg:#10301f;--warn:#f0a83a;--warnbg:#3a2a10;--bad:#ff5b52;--badbg:#3d1714;--info:#38bdf8;--link:#a78bfa}
*{box-sizing:border-box}html,body{margin:0;background:var(--bg);color:var(--text);font:14px/1.5 Inter,system-ui,-apple-system,Segoe UI,sans-serif}
a{color:var(--link);text-decoration:none}
.top{padding:18px 24px 0;border-bottom:1px solid var(--line);background:var(--panel)}
.row{display:flex;align-items:flex-start;justify-content:space-between;gap:16px;flex-wrap:wrap}
.title{display:flex;align-items:center;gap:10px;font-size:20px;font-weight:700}.dot{width:10px;height:10px;border-radius:50%;background:var(--accent);display:inline-block}
.sub{color:var(--muted);margin:2px 0 12px}
.pills{display:flex;gap:8px;flex-wrap:wrap}.pill{display:inline-flex;align-items:center;gap:6px;padding:4px 10px;border-radius:99px;border:1px solid var(--line);font-size:12.5px;background:var(--card)}
.pill i{width:7px;height:7px;border-radius:50%;background:var(--dim)}.pill.on{border-color:#1f5a37;background:var(--okbg)}.pill.on i{background:var(--ok)}.pill.warn i{background:var(--warn)}
.tabs{display:flex;gap:4px;margin-top:4px}.tab{padding:8px 14px;border-radius:8px 8px 0 0;color:var(--muted);font-weight:500}.tab.active{background:var(--card);color:var(--text)}
.badge{display:inline-block;min-width:18px;padding:0 5px;margin-left:6px;border-radius:99px;background:var(--bad);color:#fff;font-size:11px;text-align:center;line-height:18px}
main{padding:22px 24px;max-width:1240px}
.grid{display:grid;gap:14px}.g4{grid-template-columns:repeat(auto-fit,minmax(210px,1fr))}.g2{grid-template-columns:minmax(0,1.9fr) minmax(0,1fr)}.g2e{grid-template-columns:minmax(0,1fr) minmax(0,1fr)}.gside{grid-template-columns:260px minmax(0,1fr)}
@media(max-width:860px){.g2,.g2e,.gside{grid-template-columns:1fr}}
.card{background:var(--card);border:1px solid var(--line);border-radius:10px;padding:16px 18px;min-width:0}
.card h3{margin:0 0 10px;font-size:12px;letter-spacing:.06em;text-transform:uppercase;color:var(--muted);font-weight:600}
.stat{font-size:26px;font-weight:700;margin:2px 0}.note{color:var(--dim);font-size:12.5px}
.ok{color:var(--ok)}.warn{color:var(--warn)}.bad{color:var(--bad)}.muted{color:var(--muted)}.info{color:var(--info)}
.chip{display:inline-block;padding:2px 8px;border-radius:5px;font-size:11.5px;font-weight:700;letter-spacing:.03em}
.chip.bad{background:var(--badbg);color:var(--bad)}.chip.warn{background:var(--warnbg);color:var(--warn)}.chip.ok{background:var(--okbg);color:var(--ok)}.chip.muted{background:#232734;color:var(--muted)}
.kv{display:flex;justify-content:space-between;gap:12px;padding:5px 0}.kv span:last-child{text-align:right;overflow:hidden;text-overflow:ellipsis}
.inc{display:flex;gap:12px;align-items:center;padding:8px;border-radius:8px}.inc:hover{background:#20242f}.inc .grow{flex:1;min-width:0}.inc .name{font-weight:600;color:var(--text)}
.ell{white-space:nowrap;overflow:hidden;text-overflow:ellipsis}
.audit{display:grid;grid-template-columns:80px 170px minmax(0,1fr);gap:4px 12px;font-size:13px}.audit .k{color:var(--link)}
button,.btn{font:inherit;font-size:13px;padding:6px 12px;border-radius:7px;border:1px solid var(--line);background:#1f2330;color:var(--text);cursor:pointer}
button.primary{background:var(--accent2);border-color:var(--accent2);color:#fff}button.ghost{background:none;border-color:transparent;color:var(--muted)}button.danger{border-color:#5a2420;color:var(--bad)}
form{display:inline}.actions{display:flex;gap:8px;flex-wrap:wrap;margin-top:10px}
ul.facts{list-style:none;margin:6px 0;padding:0}ul.facts li{position:relative;padding:3px 0 3px 16px}ul.facts li:before{content:"";position:absolute;left:2px;top:11px;width:6px;height:6px;border-radius:50%;background:var(--info)}
ul.hyp li:before{background:var(--warn)}
.pipeline{display:flex;justify-content:space-between;gap:4px;overflow-x:auto}.step{display:flex;flex-direction:column;align-items:center;gap:6px;min-width:84px;text-align:center;font-size:11.5px;color:var(--dim)}
.step i{width:20px;height:20px;border-radius:50%;border:2px solid var(--dim)}.step.done{color:var(--text)}.step.done i{background:#6b5a22;border-color:var(--warn)}.step.now{color:var(--text);font-weight:700}.step.now i{background:var(--warn);border-color:var(--warn)}.step.good i{background:var(--ok);border-color:var(--ok)}
pre{white-space:pre-wrap;word-break:break-word;font:12px/1.45 ui-monospace,Menlo,monospace;background:#11131a;border:1px solid var(--line);padding:10px;border-radius:8px;max-height:300px;overflow:auto;margin:0}
.list a{display:block;padding:10px;border-radius:8px;color:var(--text)}.list a.sel,.list a:hover{background:#20242f}
.mic{display:flex;flex-direction:column;align-items:center;gap:14px;padding:20px 0}
.ring{width:132px;height:132px;border-radius:50%;border:1px solid var(--line);display:flex;align-items:center;justify-content:center}
#mic{width:86px;height:86px;border-radius:50%;border:none;background:#3a3f4f;font-size:30px;cursor:pointer;color:#fff}#mic.live{background:var(--accent2);box-shadow:0 0 0 10px rgba(139,92,246,.18)}
.levels{display:flex;gap:28px;align-items:flex-end;height:40px}.lvl{width:120px;height:4px;border-radius:2px;background:repeating-linear-gradient(90deg,var(--info) 0 3px,transparent 3px 6px);opacity:.35;transition:all .08s}.lvl.k{background:repeating-linear-gradient(90deg,var(--accent) 0 3px,transparent 3px 6px)}
.chips{display:flex;gap:8px;flex-wrap:wrap;justify-content:center}.lang{padding:3px 10px;border-radius:99px;border:1px solid #4b3a86;background:#211a3a;font-size:12.5px}.lang.i{border-color:#1d5b73;background:#10293a}
.transcript{display:flex;flex-direction:column;gap:8px;max-height:520px;overflow:auto}.msg{padding:8px 12px;border-radius:10px;max-width:85%}.msg.you{align-self:flex-end;background:#2b2450}.msg.kiri{align-self:flex-start;background:#1f2b3a}.msg.sys{align-self:center;color:var(--dim);font-size:12px}
.flash{padding:10px 14px;border:1px solid var(--accent2);border-radius:8px;background:#1d1830;margin-bottom:14px}
.tl{display:flex;flex-direction:column;gap:10px;font-size:12.5px}.tl .e{border-left:2px solid var(--line);padding-left:10px}.tl .h{display:flex;gap:10px;align-items:baseline}.tl .s{font-size:11px;font-weight:700;letter-spacing:.03em}
"#;

fn pill(on: bool, warn: bool, text: &str) -> String {
    format!(
        "<span class=\"pill{}\"><i></i>{}</span>",
        if on {
            " on"
        } else if warn {
            " warn"
        } else {
            ""
        },
        esc(text)
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    Dashboard,
    Voice,
    Phone,
    Incidents,
}

/// Header (title, status pills, tabs) around a view.
fn shell(snap: &VoiceOpsSnapshot, tab: Tab, body: &str, flash: Option<&str>, refresh: bool) -> String {
    let open = snap.incidents.iter().filter(|i| i.is_open()).count();
    let phone = match (snap.calls_configured, snap.calls_enabled) {
        (false, _) => pill(false, false, "Phone not configured"),
        (true, true) => pill(true, false, "Phone calls on"),
        (true, false) => pill(false, true, "Phone calls off"),
    };
    let voice = match &snap.phone_conversation {
        Some(c) => pill(true, false, &format!("On a call · {}", c.state.label())),
        None => pill(false, false, "Voice idle"),
    };
    let tabs = [
        (Tab::Dashboard, "/", "Dashboard"),
        (Tab::Voice, "/voice", "Voice"),
        (Tab::Phone, "/phone", "Phone"),
        (Tab::Incidents, "/incidents", "Incidents"),
    ]
    .iter()
    .map(|(t, href, label)| {
        let badge = if *t == Tab::Incidents && open > 0 {
            format!("<span class=\"badge\">{open}</span>")
        } else {
            String::new()
        };
        format!(
            "<a class=\"tab{}\" href=\"{href}\">{label}{badge}</a>",
            if *t == tab { " active" } else { "" }
        )
    })
    .collect::<String>();
    let flash = flash
        .map(|m| format!("<div class=\"flash\">{}</div>", esc(m)))
        .unwrap_or_default();
    let scripts = if tab == Tab::Voice {
        "<script src=\"/static/voice.js\" defer></script>"
    } else if refresh {
        "<script src=\"/static/live.js\" defer></script>"
    } else {
        ""
    };
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
<meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
<title>Kiri VoiceOps</title><style>{STYLE}</style>{scripts}</head><body>\
<div class=\"top\"><div class=\"row\"><div><div class=\"title\"><span class=\"dot\"></span>Kiri VoiceOps</div>\
<div class=\"sub\">Your server breaks. Kiri calls you. You talk. Kiri fixes it.</div></div>\
<div class=\"pills\">{}{}{}{}</div></div><nav class=\"tabs\">{tabs}</nav></div>\
<main>{flash}{body}</main></body></html>",
        pill(snap.monitor.following_events, false, if snap.monitor.following_events { "Docker monitoring" } else { "Docker not followed" }),
        match &snap.model {
            Some(m) => pill(true, false, m),
            None => pill(false, false, "Gemini not configured"),
        },
        voice,
        phone,
    )
}

fn severity_chip(s: Severity) -> String {
    let class = match s {
        Severity::Critical => "bad",
        Severity::Warning => "warn",
        _ => "muted",
    };
    format!("<span class=\"chip {class}\">{}</span>", s.label())
}

fn stage_chip(s: IncidentStage) -> String {
    let class = match s {
        IncidentStage::Recovered | IncidentStage::Resolved => "ok",
        IncidentStage::RecoveryFailed => "bad",
        IncidentStage::Dismissed => "muted",
        _ => "warn",
    };
    format!("<span class=\"chip {class}\">{}</span>", s.label())
}

fn button(action: &str, label: &str, class: &str) -> String {
    format!(
        "<form method=\"post\" action=\"{}\"><button class=\"{class}\">{}</button></form>",
        esc(action),
        esc(label)
    )
}

fn kv(k: &str, v: &str) -> String {
    format!("<div class=\"kv\"><span class=\"muted\">{}</span><span>{}</span></div>", esc(k), esc(v))
}

fn facts(items: &[String], class: &str) -> String {
    if items.is_empty() {
        return "<p class=\"note\">–</p>".into();
    }
    let mut s = format!("<ul class=\"facts {class}\">");
    for i in items {
        let _ = write!(s, "<li>{}</li>", esc(i));
    }
    s.push_str("</ul>");
    s
}

fn audit(snap: &VoiceOpsSnapshot, n: usize) -> String {
    let mut b = String::from("<div class=\"audit\">");
    for e in snap.audit.iter().take(n) {
        let _ = write!(
            b,
            "<span class=\"note\">{}</span><span class=\"k ell\">{}</span><span class=\"ell\" title=\"{}\">{}</span>",
            ago(snap.now, e.at),
            e.kind.code(),
            esc(&e.detail),
            esc(&e.detail)
        );
    }
    if snap.audit.is_empty() {
        b.push_str("<span class=\"note\" style=\"grid-column:1/-1\">Nothing yet.</span>");
    }
    b.push_str("</div>");
    b
}

// ── Dashboard ────────────────────────────────────────────────────────

pub fn dashboard(snap: &VoiceOpsSnapshot, flash: Option<&str>) -> String {
    let infra = &snap.infra;
    let open: Vec<&Incident> = snap.incidents.iter().filter(|i| i.is_open()).collect();
    let critical = open.iter().any(|i| i.severity == Severity::Critical);
    let (state, class) = if !infra.engine_reachable {
        ("Unreachable", "bad")
    } else if critical {
        ("Critical", "bad")
    } else if !open.is_empty() || !infra.unhealthy.is_empty() {
        ("Degraded", "warn")
    } else {
        ("Healthy", "ok")
    };
    let mut b = format!(
        "<div class=\"grid g4\">\
<div class=\"card\"><h3>Infrastructure</h3><div class=\"stat {class}\">{state}</div><div class=\"note\">from live Docker state</div></div>\
<div class=\"card\"><h3>Running</h3><div class=\"stat\">{} / {}</div><div class=\"note\">containers running / total</div></div>\
<div class=\"card\"><h3>Unhealthy</h3><div class=\"stat {}\">{}</div><div class=\"note ell\">{}</div></div>\
<div class=\"card\"><h3>Active incidents</h3><div class=\"stat {}\">{}</div><div class=\"note\">{} total recorded</div></div></div>",
        infra.running,
        infra.total,
        if infra.unhealthy.is_empty() { "ok" } else { "warn" },
        infra.unhealthy.len(),
        if infra.unhealthy.is_empty() { "none".into() } else { esc(&infra.unhealthy.join(", ")) },
        if open.is_empty() { "ok" } else { "bad" },
        open.len(),
        snap.incidents.len(),
    );
    b.push_str("<div class=\"grid g2\" style=\"margin-top:14px\"><div class=\"card\"><h3>Recent incidents</h3>");
    if snap.incidents.is_empty() {
        b.push_str("<p class=\"note\">No incidents. Kiri is watching every container.</p>");
    }
    for i in snap.incidents.iter().take(6) {
        let _ = write!(
            b,
            "<a class=\"inc\" href=\"/incidents/{}\">{}<div class=\"grow\"><div class=\"name ell\">{}</div><div class=\"note ell\">{}</div></div>{}<span class=\"note\">{}</span></a>",
            esc(i.id.as_str()),
            severity_chip(i.severity),
            esc(&i.container_name),
            esc(&i.description),
            stage_chip(i.stage),
            ago(snap.now, i.detected_at)
        );
    }
    let mon = &snap.monitor;
    let _ = write!(
        b,
        "</div><div class=\"card\"><h3>Connections</h3>{}{}{}{}{}</div></div>",
        kv(
            "Docker events",
            &if mon.following_events {
                format!("following · {} events seen", mon.events_seen)
            } else {
                mon.last_error.clone().unwrap_or_else(|| "not following".into())
            }
        ),
        kv("Voice model", snap.model.as_deref().unwrap_or("not configured (GEMINI_API_KEY)")),
        kv("Browser voice", if snap.model.is_some() { "ready" } else { "needs the voice model" }),
        kv("Phone", &snap.telephony),
        kv("Access", &snap.access_policy),
    );
    for w in &snap.config_warnings {
        let _ = write!(b, "<div class=\"card warn\" style=\"margin-top:14px\">{}</div>", esc(w));
    }
    let _ = write!(
        b,
        "<div class=\"card\" style=\"margin-top:14px\"><h3>Audit trail</h3>{}</div>",
        audit(snap, 14)
    );
    shell(snap, Tab::Dashboard, &b, flash, true)
}

// ── Voice ────────────────────────────────────────────────────────────

/// The pending approvals of browser conversations, with Approve / Deny.
/// Also served alone (`/voice/approvals`) for the page to refresh in place.
pub fn voice_approvals(snap: &VoiceOpsSnapshot) -> String {
    let pending: Vec<_> = snap
        .approvals
        .iter()
        .filter(|a| a.status == ApprovalStatus::Pending && a.channel == Channel::Desktop)
        .collect();
    if pending.is_empty() {
        return "<p class=\"note\">State-changing actions need your explicit yes. Kiri reads the exact action back first.</p>".into();
    }
    let mut b = String::new();
    for a in pending {
        let _ = write!(
            b,
            "<p>{}</p><div class=\"actions\"><button class=\"primary\" data-approve=\"{}\">Approve</button><button class=\"danger\" data-deny=\"{}\">Deny</button></div>",
            esc(&a.readback),
            esc(a.id.as_str()),
            esc(a.id.as_str())
        );
    }
    b
}

pub fn voice(snap: &VoiceOpsSnapshot, flash: Option<&str>) -> String {
    let ready = snap.model.is_some();
    let b = format!(
        "<div class=\"grid g2e\"><div><div class=\"card\"><div class=\"mic\">\
<div class=\"ring\"><button id=\"mic\" {} title=\"Talk to Kiri\">🎙</button></div>\
<div id=\"voice-status\" class=\"stat\" style=\"font-size:17px\">{}</div>\
<div class=\"levels\"><div><div id=\"lvl-you\" class=\"lvl\"></div><div class=\"note\" style=\"text-align:center\">you</div></div>\
<div><div id=\"lvl-kiri\" class=\"lvl k\"></div><div class=\"note\" style=\"text-align:center\">Kiri</div></div></div>\
<div class=\"chips\"><span class=\"lang\">ಕನ್ನಡ · English · mixed</span><span class=\"lang i\">Interrupt any time</span></div>\
<div class=\"note\">Kiri attaches to the newest open incident when you start. Your browser microphone stays on this page only.</div>\
</div></div><div class=\"card\" style=\"margin-top:14px\"><h3>Pending approval</h3><div id=\"approvals\">{}</div></div></div>\
<div class=\"card\"><h3>Conversation</h3><div id=\"transcript\" class=\"transcript\">\
<p class=\"note\">Say \"Kiri, server alli yenu problem ide?\" — Kiri answers from live Docker data.</p></div></div></div>",
        if ready { "" } else { "disabled" },
        if ready { "Tap to talk to Kiri" } else { "Set GEMINI_API_KEY to talk to Kiri" },
        voice_approvals(snap),
    );
    shell(snap, Tab::Voice, &b, flash, false)
}

// ── Phone ────────────────────────────────────────────────────────────

pub fn phone(snap: &VoiceOpsSnapshot, flash: Option<&str>) -> String {
    let mut b = String::from("<div class=\"grid g2e\"><div class=\"card\"><h3>Phone calling</h3>");
    b.push_str(&kv("Calling", if snap.calls_enabled { "enabled" } else { "disabled" }));
    b.push_str(&kv(
        "Owner number",
        snap.owner_phone_masked.as_deref().unwrap_or("not set (KIRI_OWNER_PHONE_NUMBER)"),
    ));
    b.push_str(&kv("Provider", &snap.telephony));
    b.push_str(&kv("Access", &snap.access_policy));
    b.push_str("<p class=\"note\">Kiri calls only for incidents at or above the configured severity, respects the cooldown, and retries a limited number of times.</p>");
    if !snap.calls_configured {
        b.push_str("<div class=\"card warn\" style=\"background:var(--warnbg)\">To place calls, configure Asterisk (KIRI_TELEPHONY=asterisk) or Twilio, and KIRI_OWNER_PHONE_NUMBER (see docs/voiceops.md).</div>");
    }
    let toggle = format!(
        "<form method=\"post\" action=\"/calls\"><input type=\"hidden\" name=\"enabled\" value=\"{}\"><button class=\"primary\">{}</button></form>",
        if snap.calls_enabled { "off" } else { "on" },
        if snap.calls_enabled { "Turn calls off" } else { "Turn calls on" }
    );
    let _ = write!(
        b,
        "<div class=\"actions\">{toggle}{}</div></div><div class=\"card\"><h3>Current call</h3>",
        if snap.calls_configured { button("/calls/test", "Test call", "") } else { String::new() }
    );
    match &snap.phone_conversation {
        None => b.push_str("<p class=\"note\">No call in progress.</p>"),
        Some(c) => {
            b.push_str(&kv("State", c.state.label()));
            b.push_str(&kv("Duration", &ago(snap.now, c.started_at).replace(" ago", "")));
            if let Some(ms) = c.first_response_ms {
                b.push_str(&kv("First response", &millis(ms)));
            }
            b.push_str("<div class=\"transcript\" style=\"margin-top:10px\">");
            for (speaker, text) in c.transcript.iter().rev().take(30).rev() {
                let class = match speaker {
                    Speaker::User => "you",
                    Speaker::Agent => "kiri",
                    Speaker::System => "sys",
                };
                let _ = write!(b, "<div class=\"msg {class}\">{}</div>", esc(text));
            }
            b.push_str("</div>");
            if let Some(call) = &c.call {
                b.push_str(&format!(
                    "<div class=\"actions\">{}</div>",
                    button(&format!("/calls/{}/hangup", call.as_str()), "Hang up", "danger")
                ));
            }
        }
    }
    b.push_str("</div></div><div class=\"card\" style=\"margin-top:14px\"><h3>Call history</h3>");
    if snap.calls.is_empty() {
        b.push_str("<p class=\"note\">No calls yet.</p>");
    } else {
        b.push_str("<div class=\"tl\">");
        for c in snap.calls.iter().take(20) {
            let _ = write!(
                b,
                "<div class=\"e\"><div class=\"h\"><span class=\"s\">{}</span><span class=\"note\">{} · attempt {} · {}</span></div></div>",
                esc(&c.status.label()),
                ago(snap.now, c.requested_at),
                c.attempt,
                esc(&c.to_masked)
            );
        }
        b.push_str("</div>");
    }
    b.push_str("</div>");
    shell(snap, Tab::Phone, &b, flash, true)
}

// ── Incidents ────────────────────────────────────────────────────────

fn pipeline(i: &Incident) -> String {
    let reached = |s: IncidentStage| {
        i.timeline.iter().any(|e| {
            e.stage == s || (s == IncidentStage::Investigating && e.stage == IncidentStage::Investigated)
        }) || i.stage == s
    };
    let current = match i.stage {
        IncidentStage::Investigated => IncidentStage::Investigating,
        s => s,
    };
    let mut b = String::from("<div class=\"pipeline\">");
    for s in IncidentStage::PIPELINE {
        let class = if s == current && s == IncidentStage::Recovered {
            "step good"
        } else if s == current {
            "step now"
        } else if reached(s) {
            "step done"
        } else {
            "step"
        };
        let _ = write!(b, "<div class=\"{class}\"><i></i>{}</div>", s.label());
    }
    b.push_str("</div>");
    b
}

fn incident_detail(snap: &VoiceOpsSnapshot, i: &Incident) -> String {
    let id = esc(i.id.as_str());
    let open = i.is_open();
    let mut b = format!(
        "<div style=\"display:flex;gap:10px;align-items:center;flex-wrap:wrap\">{}<span style=\"font-size:19px;font-weight:700\">{}</span>{}</div>\
<p style=\"margin:8px 0 2px\">{}</p><p class=\"note\">detected {} · restart count {} · owner: {} · recovery: {}</p><div class=\"actions\">{}{}{}</div>",
        severity_chip(i.severity),
        esc(&i.container_name),
        stage_chip(i.stage),
        esc(&i.description),
        ago(snap.now, i.detected_at),
        i.restart_count,
        esc(&i.notification.label()),
        esc(&i.recovery.label()),
        if open { button(&format!("/incidents/{id}/call"), "Call owner now", "primary") } else { String::new() },
        button(&format!("/incidents/{id}/investigate"), "Investigate again", ""),
        if open { button(&format!("/incidents/{id}/dismiss"), "Dismiss", "ghost") } else { String::new() },
    );
    let _ = write!(
        b,
        "<div class=\"card\" style=\"margin-top:14px\"><h3>Action timeline</h3>{}</div>",
        pipeline(i)
    );
    let inv = i.investigation.as_ref();
    let _ = write!(
        b,
        "<div class=\"grid g2\" style=\"margin-top:14px\"><div><div class=\"card\"><h3>AI investigation</h3><p>{}</p>\
<h3 style=\"margin-top:14px\">Facts (from Docker)</h3>{}<h3 style=\"margin-top:14px\">Hypotheses</h3>{}\
<h3 style=\"margin-top:14px\">Suggested next step</h3><p>{}</p></div>\
<div class=\"card\" style=\"margin-top:14px\"><h3>Latest logs (redacted)</h3><pre>{}</pre></div></div><div>",
        esc(inv.map(|v| v.summary.as_str()).unwrap_or("Investigating…")),
        facts(&inv.map(|v| v.facts.clone()).unwrap_or_default(), ""),
        facts(&inv.map(|v| v.hypotheses.clone()).unwrap_or_default(), "hyp"),
        esc(inv.and_then(|v| v.suggested_action.as_deref()).unwrap_or("–")),
        esc(&inv.map(|v| v.log_excerpt.join("\n")).unwrap_or_default()),
    );

    b.push_str("<div class=\"card\"><h3>Approvals</h3>");
    let approvals: Vec<_> = snap
        .approvals
        .iter()
        .filter(|a| a.incident_id.as_ref() == Some(&i.id))
        .collect();
    if approvals.is_empty() {
        b.push_str("<p class=\"note\">No action requested yet.</p>");
    }
    for a in approvals {
        let class = match a.status {
            ApprovalStatus::Executed | ApprovalStatus::Approved | ApprovalStatus::Executing => "ok",
            ApprovalStatus::Denied | ApprovalStatus::Expired | ApprovalStatus::Cancelled => "bad",
            ApprovalStatus::Pending => "warn",
        };
        let _ = write!(
            b,
            "<div style=\"margin:8px 0\"><span class=\"chip {class}\">{}</span> {} {}{}<div class=\"note\">{} · {}</div></div>",
            a.status.label().to_uppercase(),
            a.operation,
            esc(&a.target_name),
            if a.requires_owner_pin { " · <span class=\"warn\">owner PIN</span>" } else { "" },
            a.channel.label(),
            esc(&a.confirmation_context)
        );
    }
    let cost = CostEstimate::new(i.usage, &snap.cost_rates);
    let _ = write!(
        b,
        "</div><div class=\"card\" style=\"margin-top:14px\"><h3>Measurements &amp; cost</h3>{}",
        kv(
            "Incident cost",
            &if cost.rates_configured {
                format!("≈ {:.3} {}", cost.total, cost.currency)
            } else {
                "rates not set".into()
            }
        )
    );
    for m in &i.measurements {
        b.push_str(&kv(&metric_label(&m.name), &millis(m.millis)));
    }
    let _ = write!(b, "<p class=\"note\">{}</p></div>", esc(&cost.describe()));
    b.push_str("<div class=\"card\" style=\"margin-top:14px\"><h3>Timeline</h3><div class=\"tl\">");
    for e in i.timeline.iter().rev().take(25) {
        let _ = write!(
            b,
            "<div class=\"e\"><div class=\"h\"><span class=\"s warn\">{}</span><span class=\"note\">{}</span></div><div>{}</div></div>",
            e.stage.label(),
            ago(snap.now, e.at),
            esc(&e.note)
        );
    }
    b.push_str("</div></div></div></div>");
    b
}

pub fn incidents(snap: &VoiceOpsSnapshot, selected: Option<&Incident>, flash: Option<&str>) -> String {
    let mut b = String::from("<div class=\"grid gside\"><div class=\"card list\">");
    if snap.incidents.is_empty() {
        b.push_str("<p class=\"note\">No incidents yet.</p>");
    }
    for i in snap.incidents.iter().take(40) {
        let sel = selected.is_some_and(|s| s.id == i.id);
        let dot = match (i.is_open(), i.severity) {
            (true, Severity::Critical) => "bad",
            (true, _) => "warn",
            _ => "ok",
        };
        let _ = write!(
            b,
            "<a href=\"/incidents/{}\" class=\"{}\"><div class=\"ell\"><span class=\"{dot}\">●</span> <b>{}</b></div>\
<div style=\"display:flex;justify-content:space-between\"><span class=\"warn\" style=\"font-size:12px\">{}</span><span class=\"note\">{}</span></div></a>",
            esc(i.id.as_str()),
            if sel { "sel" } else { "" },
            esc(&i.container_name),
            i.stage.label(),
            ago(snap.now, i.detected_at)
        );
    }
    b.push_str("</div><div>");
    match selected {
        Some(i) => b.push_str(&incident_detail(snap, i)),
        None => b.push_str("<div class=\"card\"><p class=\"note\">When a container fails, the incident appears here with its investigation, approvals, timeline and cost.</p></div>"),
    }
    b.push_str("</div></div>");
    shell(snap, Tab::Incidents, &b, flash, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everything_is_escaped() {
        assert_eq!(
            esc("<script>alert('x')</script> & \"q\""),
            "&lt;script&gt;alert(&#39;x&#39;)&lt;/script&gt; &amp; &quot;q&quot;"
        );
    }

    #[test]
    fn relative_times_and_labels() {
        let t = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(10_000);
        let later = |s| t + std::time::Duration::from_secs(s);
        assert_eq!(ago(later(5), t), "5s ago");
        assert_eq!(ago(later(180), t), "3m ago");
        assert_eq!(ago(t, later(5)), "just now");
        assert_eq!(millis(1600), "1.6 s");
        assert_eq!(metric_label("detection"), "Docker event → detection");
        assert_eq!(metric_label("some_metric"), "Some metric");
    }
}
