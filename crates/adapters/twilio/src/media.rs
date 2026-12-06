//! One Twilio bidirectional Media Stream, bridged to a conversation.
//!
//! Twilio → Kiri: `connected`, `start` (with our `call_id` and one-time
//! `token` parameters), `media` (base64 μ-law 8 kHz), `dtmf`, `mark`, `stop`.
//! Kiri → Twilio: `media` in 20 ms frames, `clear` on barge-in, and a final
//! `mark` whose echo says the goodbye has been heard before the stream (and
//! so the call) ends.

use std::sync::Arc;
use std::sync::mpsc::TrySendError;
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use kai_domain::voiceops::{
    AudioChunk, CallId, ConversationInput, ConversationLink, ConversationOutput,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::Shared;
use crate::audio::{ToNarrowband, decode, encode};

/// 20 ms of μ-law at 8 kHz.
const FRAME: usize = 160;
const START_TIMEOUT: Duration = Duration::from_secs(10);
/// After the last words, how long to wait for Twilio to confirm playback.
const GOODBYE_WATCHDOG: Duration = Duration::from_secs(20);
const END_MARK: &str = "kiri-end";

/// What the `start` message must carry.
#[derive(Debug, PartialEq, Eq)]
pub struct StreamStart {
    pub stream_sid: String,
    pub call_id: CallId,
    pub token: String,
}

/// Parses and checks a `start` message.
pub fn parse_start(v: &Value) -> Result<StreamStart, String> {
    let start = &v["start"];
    let format = &start["mediaFormat"];
    if format["encoding"].as_str() != Some("audio/x-mulaw")
        || format["sampleRate"].as_u64() != Some(8000)
    {
        return Err(format!("unsupported media format: {format}"));
    }
    let stream_sid = start["streamSid"]
        .as_str()
        .or_else(|| v["streamSid"].as_str())
        .filter(|s| s.starts_with("MZ") && s.bytes().all(|b| b.is_ascii_alphanumeric()))
        .ok_or("start without a valid streamSid")?
        .to_owned();
    let params = &start["customParameters"];
    let call_id = params["call_id"]
        .as_str()
        .and_then(CallId::new)
        .ok_or("start without a call_id parameter")?;
    let token = params["token"]
        .as_str()
        .ok_or("start without a token")?
        .to_owned();
    Ok(StreamStart {
        stream_sid,
        call_id,
        token,
    })
}

fn media_message(stream_sid: &str, frame: &[u8]) -> Message {
    Message::Text(
        json!({"event": "media", "streamSid": stream_sid, "media": {"payload": STANDARD.encode(frame)}})
            .to_string()
            .into(),
    )
}

async fn send_json(ws: &mut WebSocket, v: Value) -> bool {
    ws.send(Message::Text(v.to_string().into())).await.is_ok()
}

async fn close(ws: &mut WebSocket) {
    let _ = ws.send(Message::Close(None)).await;
}

/// Waits for `start`, authenticates it, opens the conversation, then bridges.
pub async fn run(mut ws: WebSocket, shared: Arc<Shared>) {
    let start = match tokio::time::timeout(START_TIMEOUT, wait_for_start(&mut ws)).await {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            (shared.log)(format!("media stream refused: {e}"));
            close(&mut ws).await;
            return;
        }
        Err(_) => {
            (shared.log)("media stream refused: no start message".into());
            close(&mut ws).await;
            return;
        }
    };
    if !shared.take_token(&start.call_id, &start.token) {
        (shared.log)(format!(
            "media stream refused: bad or reused token for call {}",
            start.call_id
        ));
        close(&mut ws).await;
        return;
    }
    let gateway = shared.gateway.clone();
    let call_id = start.call_id.clone();
    let opened = tokio::task::spawn_blocking(move || gateway.open_conversation(&call_id))
        .await
        .unwrap_or_else(|e| Err(format!("conversation task failed: {e}")));
    let link = match opened {
        Ok(link) => link,
        Err(e) => {
            (shared.log)(format!(
                "call {}: conversation could not start: {e}",
                start.call_id
            ));
            close(&mut ws).await;
            return;
        }
    };
    bridge(ws, link, &start, &shared).await;
}

async fn wait_for_start(ws: &mut WebSocket) -> Result<StreamStart, String> {
    while let Some(msg) = ws.recv().await {
        let Ok(Message::Text(text)) = msg else {
            continue;
        };
        let v: Value = serde_json::from_str(&text).map_err(|_| "not JSON")?;
        match v["event"].as_str() {
            Some("connected") => continue,
            Some("start") => return parse_start(&v),
            other => return Err(format!("expected start, got {other:?}")),
        }
    }
    Err("closed before start".into())
}

async fn bridge(mut ws: WebSocket, link: ConversationLink, start: &StreamStart, shared: &Shared) {
    let ConversationLink { input, output, .. } = link;
    // The conversation's output is a blocking std channel: relay it.
    let (tx, mut rx) = mpsc::channel::<ConversationOutput>(512);
    std::thread::spawn(move || {
        while let Ok(o) = output.recv() {
            let closed = matches!(o, ConversationOutput::Closed(_));
            if tx.blocking_send(o).is_err() || closed {
                break;
            }
        }
    });
    let sid = start.stream_sid.as_str();
    let mut narrow = ToNarrowband::new(24_000);
    let mut pending: Vec<u8> = Vec::new();
    let mut ending: Option<tokio::time::Instant> = None;
    loop {
        let watchdog = async {
            match ending {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            msg = ws.recv() => {
                let Some(Ok(msg)) = msg else { break };
                let Message::Text(text) = msg else { continue };
                let Ok(v) = serde_json::from_str::<Value>(&text) else { continue };
                match v["event"].as_str() {
                    Some("media") => {
                        if v["media"]["track"].as_str().is_some_and(|t| t != "inbound") {
                            continue;
                        }
                        let Some(bytes) = v["media"]["payload"].as_str().and_then(|p| STANDARD.decode(p).ok()) else { continue };
                        let chunk = AudioChunk { sample_rate: 8000, samples: decode(&bytes) };
                        if let Err(TrySendError::Disconnected(_)) = input.try_send(ConversationInput::Audio(chunk)) {
                            break;
                        }
                    }
                    Some("dtmf") => {
                        if let Some(d) = v["dtmf"]["digit"].as_str().and_then(|d| d.chars().next()) {
                            let _ = input.try_send(ConversationInput::Dtmf(d));
                        }
                    }
                    Some("mark") if v["mark"]["name"].as_str() == Some(END_MARK) => break,
                    Some("stop") => break,
                    _ => {}
                }
            }
            out = rx.recv() => {
                match out {
                    Some(ConversationOutput::Audio(chunk)) => {
                        if narrow.input_rate() != chunk.sample_rate.max(8000) {
                            narrow = ToNarrowband::new(chunk.sample_rate);
                        }
                        pending.extend(encode(&narrow.process(&chunk.samples)));
                        let whole = pending.len() / FRAME * FRAME;
                        let mut ok = true;
                        for frame in pending[..whole].chunks(FRAME) {
                            if ws.send(media_message(sid, frame)).await.is_err() {
                                ok = false;
                                break;
                            }
                        }
                        pending.drain(..whole);
                        if !ok { break; }
                    }
                    Some(ConversationOutput::ClearPlayback) => {
                        pending.clear();
                        narrow.reset();
                        if !send_json(&mut ws, json!({"event": "clear", "streamSid": sid})).await { break; }
                    }
                    Some(ConversationOutput::EndCall) => {
                        if !pending.is_empty() {
                            let rest = std::mem::take(&mut pending);
                            let _ = ws.send(media_message(sid, &rest)).await;
                        }
                        // Ends when Twilio has played everything before the mark.
                        if !send_json(&mut ws, json!({"event": "mark", "streamSid": sid, "mark": {"name": END_MARK}})).await { break; }
                        ending = Some(tokio::time::Instant::now() + GOODBYE_WATCHDOG);
                    }
                    Some(ConversationOutput::Closed(reason)) => {
                        if let Some(r) = reason {
                            (shared.log)(format!("call {} conversation closed: {r}", start.call_id));
                        }
                        break;
                    }
                    Some(_) => {}
                    None => break,
                }
            }
            () = watchdog => break,
        }
    }
    let _ = input.try_send(ConversationInput::Hangup);
    drop(input);
    // Closing the stream ends <Connect>, and with no more TwiML the call ends.
    close(&mut ws).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn start(encoding: &str, rate: u64, token: Option<&str>) -> Value {
        let mut params = json!({"call_id": "call-1-1"});
        if let Some(t) = token {
            params["token"] = json!(t);
        }
        json!({
            "event": "start",
            "streamSid": "MZ0123456789abcdef",
            "start": {
                "streamSid": "MZ0123456789abcdef",
                "callSid": "CA0123",
                "customParameters": params,
                "mediaFormat": {"encoding": encoding, "sampleRate": rate, "channels": 1}
            }
        })
    }

    #[test]
    fn a_good_start_carries_call_and_token() {
        let s = parse_start(&start("audio/x-mulaw", 8000, Some("t0k"))).unwrap();
        assert_eq!(s.call_id.as_str(), "call-1-1");
        assert_eq!(s.token, "t0k");
        assert_eq!(s.stream_sid, "MZ0123456789abcdef");
    }

    #[test]
    fn wrong_formats_and_missing_tokens_are_refused() {
        assert!(parse_start(&start("audio/l16", 8000, Some("t"))).is_err());
        assert!(parse_start(&start("audio/x-mulaw", 16000, Some("t"))).is_err());
        assert!(parse_start(&start("audio/x-mulaw", 8000, None)).is_err());
    }
}
