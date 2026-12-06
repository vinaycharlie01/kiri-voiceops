//! One Asterisk AudioSocket connection, bridged to a conversation.
//!
//! The dialplan runs `AudioSocket(<id>,<kiri>)` once the owner answers.
//! Asterisk connects, sends the call's 128-bit ID (which only Kiri and
//! Asterisk know, single use), then signed-linear 16-bit 8 kHz audio in
//! 20 ms frames and DTMF digits. Kiri answers with audio frames, paced in
//! real time (Asterisk writes them to the line as they arrive), and a
//! hangup frame to end the call.
//!
//! Framing: `kind: u8`, `length: u16` (big-endian), `payload`.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::mpsc::TrySendError;
use std::time::Duration;

use kai_domain::voiceops::{AudioChunk, ConversationInput, ConversationLink, ConversationOutput};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::net::tcp::OwnedWriteHalf;
use tokio::sync::mpsc;

use crate::Shared;
use crate::audio::ToNarrowband;

pub const KIND_HANGUP: u8 = 0x00;
pub const KIND_ID: u8 = 0x01;
pub const KIND_DTMF: u8 = 0x03;
pub const KIND_AUDIO: u8 = 0x10;
pub const KIND_ERROR: u8 = 0xff;

/// 20 ms at 8 kHz.
const FRAME_SAMPLES: usize = 160;
/// Largest frame accepted from Asterisk (a second of audio is plenty).
const MAX_PAYLOAD: usize = 16_000;
const ID_TIMEOUT: Duration = Duration::from_secs(10);
/// Playback queued beyond this is dropped rather than grown.
const MAX_QUEUED_FRAMES: usize = 50 * 120;

#[derive(Debug, PartialEq, Eq)]
pub struct Frame {
    pub kind: u8,
    pub payload: Vec<u8>,
}

pub fn encode_frame(kind: u8, payload: &[u8]) -> Vec<u8> {
    let len = u16::try_from(payload.len()).expect("frames are small");
    let mut out = Vec::with_capacity(3 + payload.len());
    out.push(kind);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(payload);
    out
}

pub fn audio_frame(samples: &[i16]) -> Vec<u8> {
    let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
    encode_frame(KIND_AUDIO, &bytes)
}

pub fn decode_audio(payload: &[u8]) -> Vec<i16> {
    payload
        .chunks_exact(2)
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .collect()
}

async fn read_frame<R: AsyncReadExt + Unpin>(r: &mut R) -> std::io::Result<Frame> {
    let mut head = [0u8; 3];
    r.read_exact(&mut head).await?;
    let len = usize::from(u16::from_be_bytes([head[1], head[2]]));
    if len > MAX_PAYLOAD {
        return Err(std::io::Error::other("frame too large"));
    }
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload).await?;
    Ok(Frame {
        kind: head[0],
        payload,
    })
}

/// Waits for the ID frame, authenticates it, opens the conversation, bridges.
pub(crate) async fn run(stream: TcpStream, shared: Arc<Shared>) {
    let _ = stream.set_nodelay(true);
    let (mut reader, mut writer) = stream.into_split();
    let id = match tokio::time::timeout(ID_TIMEOUT, read_frame(&mut reader)).await {
        Ok(Ok(Frame {
            kind: KIND_ID,
            payload,
        })) if payload.len() == 16 => payload,
        _ => {
            (shared.log)("audiosocket refused: no call ID".into());
            return;
        }
    };
    let Some(call_id) = shared.take_audio_id(&id) else {
        (shared.log)("audiosocket refused: unknown or reused call ID".into());
        return;
    };
    let gateway = shared.gateway.clone();
    let cid = call_id.clone();
    let opened = tokio::task::spawn_blocking(move || gateway.open_conversation(&cid))
        .await
        .unwrap_or_else(|e| Err(format!("conversation task failed: {e}")));
    let link = match opened {
        Ok(link) => link,
        Err(e) => {
            (shared.log)(format!("call {call_id}: conversation could not start: {e}"));
            let _ = writer.write_all(&encode_frame(KIND_HANGUP, &[])).await;
            return;
        }
    };
    (shared.log)(format!("call {call_id}: audio connected"));
    // Keypad presses arrive through ARI events, not AudioSocket.
    shared.route_keypad(&call_id, link.input.clone());
    let (tx, mut frames) = mpsc::channel::<std::io::Result<Frame>>(256);
    tokio::spawn(async move {
        loop {
            let f = read_frame(&mut reader).await;
            let done = f.is_err();
            if tx.send(f).await.is_err() || done {
                break;
            }
        }
    });
    bridge(
        &mut writer,
        &mut frames,
        link,
        &shared,
        &call_id.to_string(),
    )
    .await;
    shared.unroute_keypad(&call_id);
    let _ = writer.write_all(&encode_frame(KIND_HANGUP, &[])).await;
    let _ = writer.shutdown().await;
}

async fn bridge(
    writer: &mut OwnedWriteHalf,
    frames: &mut mpsc::Receiver<std::io::Result<Frame>>,
    link: ConversationLink,
    shared: &Shared,
    call: &str,
) {
    let ConversationLink { input, output, .. } = link;
    let (tx, mut rx) = mpsc::channel::<ConversationOutput>(512);
    std::thread::spawn(move || {
        while let Ok(o) = output.recv() {
            let closed = matches!(o, ConversationOutput::Closed(_));
            if tx.blocking_send(o).is_err() || closed {
                break;
            }
        }
    });
    let mut narrow = ToNarrowband::new(24_000);
    let mut partial: Vec<i16> = Vec::new();
    let mut queue: VecDeque<Vec<i16>> = VecDeque::new();
    let mut ending = false;
    let (mut frames_in, mut frames_out, mut model_chunks) = (0u64, 0u64, 0u64);
    let mut tick = tokio::time::interval(Duration::from_millis(20));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            f = frames.recv() => {
                let Some(Ok(f)) = f else { break };
                match f.kind {
                    KIND_AUDIO => {
                        frames_in += 1;
                        let chunk = AudioChunk { sample_rate: 8000, samples: decode_audio(&f.payload) };
                        if let Err(TrySendError::Disconnected(_)) = input.try_send(ConversationInput::Audio(chunk)) {
                            break;
                        }
                    }
                    KIND_DTMF => {
                        // The digit is not logged: it may be part of the owner PIN.
                        (shared.log)(format!("call {call}: keypad press received"));
                        if let Some(&d) = f.payload.first() {
                            let _ = input.try_send(ConversationInput::Dtmf(char::from(d)));
                        }
                    }
                    KIND_HANGUP => break,
                    KIND_ERROR => {
                        (shared.log)(format!("call {call}: asterisk reported an audiosocket error"));
                        break;
                    }
                    _ => {}
                }
            }
            out = rx.recv() => {
                match out {
                    Some(ConversationOutput::Audio(chunk)) => {
                        model_chunks += 1;
                        if narrow.input_rate() != chunk.sample_rate.max(8000) {
                            narrow = ToNarrowband::new(chunk.sample_rate);
                        }
                        partial.extend(narrow.process(&chunk.samples));
                        let whole = partial.len() / FRAME_SAMPLES * FRAME_SAMPLES;
                        for frame in partial[..whole].chunks(FRAME_SAMPLES) {
                            if queue.len() < MAX_QUEUED_FRAMES {
                                queue.push_back(frame.to_vec());
                            }
                        }
                        partial.drain(..whole);
                    }
                    Some(ConversationOutput::ClearPlayback) => {
                        queue.clear();
                        partial.clear();
                        narrow.reset();
                    }
                    Some(ConversationOutput::EndCall) => {
                        if !partial.is_empty() {
                            let mut last = std::mem::take(&mut partial);
                            last.resize(FRAME_SAMPLES, 0);
                            queue.push_back(last);
                        }
                        ending = true;
                    }
                    Some(ConversationOutput::Closed(reason)) => {
                        if let Some(r) = reason {
                            (shared.log)(format!("call {call} conversation closed: {r}"));
                        }
                        break;
                    }
                    Some(_) => {}
                    None => break,
                }
            }
            _ = tick.tick() => {
                if let Some(frame) = queue.pop_front() {
                    frames_out += 1;
                    if writer.write_all(&audio_frame(&frame)).await.is_err() {
                        break;
                    }
                } else if ending {
                    // The goodbye has been played in full.
                    break;
                }
            }
        }
    }
    let _ = input.try_send(ConversationInput::Hangup);
    (shared.log)(format!(
        "call {call}: audio frames from phone {frames_in}, model audio chunks {model_chunks}, frames to phone {frames_out}"
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip() {
        let bytes = audio_frame(&[1, -2, 300]);
        assert_eq!(bytes[0], KIND_AUDIO);
        assert_eq!(u16::from_be_bytes([bytes[1], bytes[2]]), 6);
        assert_eq!(decode_audio(&bytes[3..]), [1, -2, 300]);
        assert_eq!(encode_frame(KIND_HANGUP, &[]), [0, 0, 0]);
    }

    #[tokio::test]
    async fn oversized_frames_are_refused() {
        let mut data: &[u8] = &[KIND_AUDIO, 0xff, 0xff];
        assert!(read_frame(&mut data).await.is_err());
        let mut ok: &[u8] = &[KIND_DTMF, 0, 1, b'1'];
        assert_eq!(
            read_frame(&mut ok).await.unwrap(),
            Frame {
                kind: KIND_DTMF,
                payload: vec![b'1']
            }
        );
    }
}
