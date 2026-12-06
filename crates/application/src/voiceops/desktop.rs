//! DesktopVoice: the desktop channel. Microphone audio goes into the shared
//! conversation; the agent's audio comes back to the speakers, cleared at
//! once when the owner talks over it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{TrySendError, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard};

use kai_domain::voiceops::{
    AudioChunk, AudioDevice, AudioStream, Channel, ConversationId, ConversationInput,
    ConversationOutput, IncidentId,
};

use super::conversation::Conversations;

struct Session {
    conversation: ConversationId,
    stream: Arc<Mutex<Box<dyn AudioStream>>>,
    stop: Arc<AtomicBool>,
    hangup: std::sync::mpsc::SyncSender<ConversationInput>,
}

pub struct DesktopVoice {
    audio: Option<Arc<dyn AudioDevice>>,
    conversations: Arc<Conversations>,
    session: Mutex<Option<Session>>,
    last_error: Mutex<Option<String>>,
}

impl std::fmt::Debug for DesktopVoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DesktopVoice").finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Live levels for the waveform.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Levels {
    pub input: f32,
    pub output: f32,
}

impl DesktopVoice {
    pub fn new(audio: Option<Arc<dyn AudioDevice>>, conversations: Arc<Conversations>) -> Self {
        Self {
            audio,
            conversations,
            session: Mutex::new(None),
            last_error: Mutex::new(None),
        }
    }

    pub fn audio_available(&self) -> bool {
        self.audio.is_some()
    }

    pub fn conversation(&self) -> Option<ConversationId> {
        let mut s = lock(&self.session);
        if s.as_ref().is_some_and(|s| s.stop.load(Ordering::Acquire)) {
            *s = None;
        }
        s.as_ref().map(|s| s.conversation.clone())
    }

    pub fn last_error(&self) -> Option<String> {
        lock(&self.last_error).clone()
    }

    pub fn levels(&self) -> Levels {
        match lock(&self.session).as_ref() {
            Some(s) => {
                let st = lock(&s.stream);
                Levels {
                    input: st.input_level(),
                    output: st.output_level(),
                }
            }
            None => Levels::default(),
        }
    }

    /// Opens the microphone and speakers and starts a conversation about
    /// `incident` (if any). Blocks while the model session connects.
    pub fn start(&self, incident: Option<IncidentId>) -> Result<ConversationId, String> {
        if let Some(id) = self.conversation() {
            return Ok(id);
        }
        let result = self.start_inner(incident);
        *lock(&self.last_error) = result.as_ref().err().cloned();
        result
    }

    fn start_inner(&self, incident: Option<IncidentId>) -> Result<ConversationId, String> {
        let audio = self
            .audio
            .clone()
            .ok_or("no audio device support in this build")?;
        let (mic_tx, mic_rx) = sync_channel::<AudioChunk>(64);
        let stream = audio.open(mic_tx).map_err(|e| e.to_string())?;
        // The model resamples input; we tell it the device's rate per chunk,
        // but the session declares a nominal one: the first chunk's.
        let first = mic_rx
            .recv_timeout(std::time::Duration::from_secs(3))
            .map_err(|_| {
                "the microphone produced no audio (check microphone permission)".to_owned()
            })?;
        let link = self
            .conversations
            .start(Channel::Desktop, incident, None, first.sample_rate)?;
        let stream = Arc::new(Mutex::new(stream));
        let stop = Arc::new(AtomicBool::new(false));
        let input = link.input.clone();
        let _ = input.try_send(ConversationInput::Audio(first));
        {
            let stop = stop.clone();
            std::thread::Builder::new()
                .name("kiri-mic".into())
                .spawn(move || {
                    while let Ok(chunk) = mic_rx.recv() {
                        if stop.load(Ordering::Acquire) {
                            break;
                        }
                        match input.try_send(ConversationInput::Audio(chunk)) {
                            Ok(()) | Err(TrySendError::Full(_)) => {}
                            Err(TrySendError::Disconnected(_)) => break,
                        }
                    }
                })
                .map_err(|e| e.to_string())?;
        }
        {
            let stop = stop.clone();
            let stream = stream.clone();
            let output = link.output;
            std::thread::Builder::new()
                .name("kiri-speaker".into())
                .spawn(move || {
                    while let Ok(out) = output.recv() {
                        match out {
                            ConversationOutput::Audio(chunk) => lock(&stream).play(chunk),
                            ConversationOutput::ClearPlayback => lock(&stream).clear(),
                            ConversationOutput::EndCall => {}
                            ConversationOutput::Closed(_) => break,
                            ConversationOutput::Transcript { .. }
                            | ConversationOutput::State(_) => {}
                        }
                    }
                    stop.store(true, Ordering::Release);
                })
                .map_err(|e| e.to_string())?;
        }
        let id = link.id.clone();
        *lock(&self.session) = Some(Session {
            conversation: id.clone(),
            stream,
            stop,
            hangup: link.input,
        });
        Ok(id)
    }

    /// Ends the session: pending approvals in it are cancelled.
    pub fn stop(&self) {
        if let Some(s) = lock(&self.session).take() {
            s.stop.store(true, Ordering::Release);
            let _ = s.hangup.try_send(ConversationInput::Hangup);
            lock(&s.stream).clear();
            // Dropping the stream (when the last Arc goes) closes the devices.
        }
    }
}
