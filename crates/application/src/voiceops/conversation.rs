//! AgentOrchestration: the one Kiri agent behind every channel.
//!
//! A conversation joins a channel (desktop microphone, phone line) to a
//! voice model session. Audio flows straight through; tool calls run on
//! their own threads through the shared [`Toolbox`] and [`Guard`], so the
//! desktop and the phone get exactly the same tools, rules and audit.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use kai_domain::voiceops::{
    ApprovalId, AuditKind, CallId, Channel, ConversationId, ConversationInput, ConversationLink,
    ConversationOutput, Correlation, IncidentId, IncidentUsage, ModelInput, ModelOutput, Speaker,
    VoiceModel, VoiceSetup, VoiceState,
};

use super::config::VoiceOpsConfig;
use super::prompt;
use super::records::Records;
use super::safety::{Confirmation, Guard, PinOutcome, Requester};
use super::tools::{self, ConversationHooks, Toolbox};

/// Bounds: real-time audio is dropped rather than queued without limit.
const INPUT_QUEUE: usize = 100;
const OUTPUT_QUEUE: usize = 1500;
const MAX_TRANSCRIPT: usize = 200;
/// Input louder than this counts as the person speaking (for latency).
const SPEECH_LEVEL: f32 = 0.02;

/// What the UI shows of one conversation.
#[derive(Clone, Debug, PartialEq)]
pub struct ConversationView {
    pub id: ConversationId,
    pub channel: Channel,
    pub incident: Option<IncidentId>,
    pub call: Option<CallId>,
    pub state: VoiceState,
    pub started_at: SystemTime,
    pub transcript: Vec<(Speaker, String)>,
    pub first_response_ms: Option<u64>,
    pub last_response_ms: Option<u64>,
    pub error: Option<String>,
}

struct Live {
    who: Requester,
    call: Option<CallId>,
    started_at: SystemTime,
    started: Instant,
    model: SyncSender<ModelInput>,
    out: SyncSender<ConversationOutput>,
    heard: Mutex<Vec<(SystemTime, String)>>,
    transcript: Mutex<VecDeque<(Speaker, String)>>,
    state: Mutex<VoiceState>,
    agent_turn_open: AtomicBool,
    last_speech: Mutex<Option<Instant>>,
    first_response_ms: Mutex<Option<u64>>,
    last_response_ms: Mutex<Option<u64>>,
    error: Mutex<Option<String>>,
    ended: AtomicBool,
    /// Keypad digits of an owner PIN being typed (never logged).
    pin: Mutex<String>,
    /// Usage, for the incident's cost estimate.
    audio_in_ms: AtomicU64,
    audio_out_ms: AtomicU64,
    tool_calls: AtomicU32,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Live {
    fn set_state(&self, s: VoiceState) {
        let mut st = lock(&self.state);
        if *st != s && *st != VoiceState::Ended {
            *st = s;
            let _ = self.out.try_send(ConversationOutput::State(s));
        }
    }

    fn say(&self, speaker: Speaker, text: &str) {
        if text.is_empty() {
            return;
        }
        {
            let mut t = lock(&self.transcript);
            match t.back_mut() {
                // Transcription arrives in fragments: join a speaker's run.
                Some((s, last)) if *s == speaker && speaker != Speaker::System => {
                    last.push_str(text)
                }
                _ => {
                    if t.len() >= MAX_TRANSCRIPT {
                        t.pop_front();
                    }
                    t.push_back((speaker, text.trim_start().to_owned()));
                }
            }
        }
        let _ = self.out.try_send(ConversationOutput::Transcript {
            speaker,
            text: text.to_owned(),
        });
    }

    fn view(&self) -> ConversationView {
        ConversationView {
            id: self.who.conversation.clone(),
            channel: self.who.channel,
            incident: self.who.incident.clone(),
            call: self.call.clone(),
            state: *lock(&self.state),
            started_at: self.started_at,
            transcript: lock(&self.transcript).iter().cloned().collect(),
            first_response_ms: *lock(&self.first_response_ms),
            last_response_ms: *lock(&self.last_response_ms),
            error: lock(&self.error).clone(),
        }
    }
}

impl Live {
    fn usage(&self) -> IncidentUsage {
        IncidentUsage {
            call_connected_ms: if self.who.channel == Channel::Phone {
                self.started.elapsed().as_millis() as u64
            } else {
                0
            },
            model_audio_in_ms: self.audio_in_ms.load(Ordering::Relaxed),
            model_audio_out_ms: self.audio_out_ms.load(Ordering::Relaxed),
            conversations: 1,
            tool_calls: self.tool_calls.load(Ordering::Relaxed),
        }
    }
}

impl ConversationHooks for Live {
    fn usage_so_far(&self) -> IncidentUsage {
        self.usage()
    }

    fn heard_since(&self, since: SystemTime) -> String {
        // The answer comes after the read-back is spoken; transcription may
        // trail the model's tool call slightly, so wait a little for it.
        let after = since + Duration::from_millis(1200);
        let collect = || {
            lock(&self.heard)
                .iter()
                .filter(|(at, _)| *at >= after)
                .map(|(_, t)| t.as_str())
                .collect::<Vec<_>>()
                .join(" ")
        };
        let deadline = Instant::now() + Duration::from_millis(2500);
        loop {
            let text = collect();
            if !text.trim().is_empty() || Instant::now() >= deadline {
                return text.trim().to_owned();
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn end_conversation(&self) {
        let _ = self.out.try_send(ConversationOutput::EndCall);
    }
}

pub struct Conversations {
    records: Arc<Records>,
    model: Option<Arc<dyn VoiceModel>>,
    toolbox: Arc<Toolbox>,
    guard: Arc<Guard>,
    config: VoiceOpsConfig,
    live: Mutex<HashMap<ConversationId, Arc<Live>>>,
    recent: Mutex<VecDeque<ConversationView>>,
}

impl std::fmt::Debug for Conversations {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Conversations").finish_non_exhaustive()
    }
}

impl Conversations {
    pub fn new(
        records: Arc<Records>,
        model: Option<Arc<dyn VoiceModel>>,
        toolbox: Arc<Toolbox>,
        guard: Arc<Guard>,
        config: VoiceOpsConfig,
    ) -> Self {
        Self {
            records,
            model,
            toolbox,
            guard,
            config,
            live: Mutex::new(HashMap::new()),
            recent: Mutex::new(VecDeque::new()),
        }
    }

    pub fn model_description(&self) -> Option<String> {
        self.model.as_ref().map(|m| m.describe())
    }

    pub fn view(&self, id: &ConversationId) -> Option<ConversationView> {
        if let Some(l) = lock(&self.live).get(id) {
            return Some(l.view());
        }
        lock(&self.recent).iter().find(|v| &v.id == id).cloned()
    }

    pub fn active(&self) -> Vec<ConversationView> {
        lock(&self.live).values().map(|l| l.view()).collect()
    }

    /// Starts a conversation on `channel`. Blocks until the model session
    /// is set up (or failed). The returned link is the channel's to drive.
    pub fn start(
        self: &Arc<Self>,
        channel: Channel,
        incident: Option<IncidentId>,
        call: Option<CallId>,
        input_sample_rate: u32,
    ) -> Result<ConversationLink, String> {
        let model = self
            .model
            .clone()
            .ok_or("the voice model is not configured (set GEMINI_API_KEY)")?;
        let id = self.records.new_conversation_id();
        let incident_record = incident.as_ref().and_then(|i| self.records.incident(i));
        let restrictions = self.records.restrictions_for(incident.as_ref());
        let setup = VoiceSetup {
            system_instruction: prompt::system_instruction(
                channel,
                &self.config.owner_name,
                incident_record.as_ref(),
                &restrictions,
            ),
            tools: tools::specs(),
            input_sample_rate,
            voice_name: self.config.voice_name.clone(),
            language_codes: self.config.language_codes.clone(),
        };
        let correlation = Correlation {
            incident_id: incident.clone(),
            call_id: call.clone(),
            conversation_id: Some(id.clone()),
            approval_id: None,
        };
        let link = model.connect(setup).map_err(|e| {
            self.records.audit(
                AuditKind::ConversationEnded,
                correlation.clone(),
                format!("could not start: {e}"),
            );
            e.to_string()
        })?;
        let (in_tx, in_rx) = sync_channel::<ConversationInput>(INPUT_QUEUE);
        let (out_tx, out_rx) = sync_channel::<ConversationOutput>(OUTPUT_QUEUE);
        let live = Arc::new(Live {
            who: Requester {
                conversation: id.clone(),
                channel,
                incident,
                role: match channel {
                    Channel::Phone => self.config.phone_role,
                    Channel::Desktop => self.config.desktop_role,
                },
            },
            call,
            started_at: self.records.now(),
            started: Instant::now(),
            model: link.input,
            out: out_tx,
            heard: Mutex::new(Vec::new()),
            transcript: Mutex::new(VecDeque::new()),
            state: Mutex::new(VoiceState::Connecting),
            agent_turn_open: AtomicBool::new(false),
            last_speech: Mutex::new(None),
            first_response_ms: Mutex::new(None),
            last_response_ms: Mutex::new(None),
            error: Mutex::new(None),
            ended: AtomicBool::new(false),
            pin: Mutex::new(String::new()),
            audio_in_ms: AtomicU64::new(0),
            audio_out_ms: AtomicU64::new(0),
            tool_calls: AtomicU32::new(0),
        });
        lock(&self.live).insert(id.clone(), live.clone());
        self.records.audit(
            AuditKind::ConversationStarted,
            correlation,
            format!("{} conversation with {}", channel.label(), model.describe()),
        );
        let me = self.clone();
        let l = live.clone();
        std::thread::Builder::new()
            .name("kiri-conv-in".into())
            .spawn(move || me.pump_input(&l, in_rx))
            .map_err(|e| e.to_string())?;
        let me = self.clone();
        let l = live;
        let model_rx = link.output;
        std::thread::Builder::new()
            .name("kiri-conv-out".into())
            .spawn(move || me.pump_output(&l, model_rx))
            .map_err(|e| e.to_string())?;
        Ok(ConversationLink {
            id,
            input: in_tx,
            output: out_rx,
        })
    }

    fn pump_input(self: &Arc<Self>, live: &Arc<Live>, rx: Receiver<ConversationInput>) {
        while let Ok(input) = rx.recv() {
            if live.ended.load(Ordering::Acquire) {
                break;
            }
            match input {
                ConversationInput::Audio(chunk) => {
                    live.audio_in_ms
                        .fetch_add(chunk.duration_ms(), Ordering::Relaxed);
                    if chunk.level() > SPEECH_LEVEL {
                        *lock(&live.last_speech) = Some(Instant::now());
                    }
                    match live.model.try_send(ModelInput::Audio(chunk)) {
                        Ok(()) | Err(TrySendError::Full(_)) => {}
                        Err(TrySendError::Disconnected(_)) => break,
                    }
                }
                ConversationInput::Dtmf(digit) => self.keypad(live, digit),
                ConversationInput::Hangup => break,
            }
        }
        self.end(live, None);
    }

    fn keypad(&self, live: &Arc<Live>, digit: char) {
        let Some(pending) = self.guard.pending_for(&live.who.conversation) else {
            return;
        };
        if pending.requires_owner_pin {
            self.pin_digit(live, &pending.id, digit);
            return;
        }
        let answer = match digit {
            '1' => Confirmation::Affirmative,
            '2' => Confirmation::Negative,
            _ => return,
        };
        let heard = format!("keypad {digit}");
        if self
            .guard
            .decide(&live.who, &pending.id, answer, &heard)
            .is_ok()
        {
            live.say(Speaker::System, &format!("Owner pressed {digit}"));
            let text = if answer == Confirmation::Affirmative {
                format!(
                    "[The owner pressed 1 on the keypad to approve. Call confirm_action with approval_id {} now.]",
                    pending.id
                )
            } else {
                "[The owner pressed 2 on the keypad: declined. Nothing was changed. Acknowledge briefly.]".to_owned()
            };
            let _ = live.model.try_send(ModelInput::Text(text));
        }
    }

    /// A digit of the owner PIN: digits collect, `#` submits, `*` clears.
    /// The model is told the outcome, never the digits.
    fn pin_digit(&self, live: &Arc<Live>, id: &ApprovalId, digit: char) {
        let entered = {
            let mut pin = lock(&live.pin);
            match digit {
                '*' => {
                    pin.clear();
                    return;
                }
                '#' => std::mem::take(&mut *pin),
                d if d.is_ascii_digit() => {
                    if pin.len() < 12 {
                        pin.push(d);
                    }
                    return;
                }
                _ => return,
            }
        };
        let text = match self.guard.verify_owner_pin(&live.who, id, &entered) {
            Ok(PinOutcome::Approved(_)) => {
                live.say(Speaker::System, "Owner PIN verified");
                format!(
                    "[The owner PIN was verified on the keypad. Call confirm_action with approval_id {id} now.]"
                )
            }
            Ok(PinOutcome::Wrong { attempts_left }) => {
                live.say(Speaker::System, "Wrong owner PIN");
                format!(
                    "[The PIN typed on the keypad was wrong; {attempts_left} attempt(s) left. Ask them to type it again, then the hash key. Never ask them to say it aloud.]"
                )
            }
            Ok(PinOutcome::Locked) => {
                live.say(Speaker::System, "Owner PIN locked");
                "[Too many wrong PINs: the action is denied and nothing was changed. Say so; it can be done from the desktop app.]".to_owned()
            }
            Err(e) => format!("[Keypad PIN not accepted: {e}]"),
        };
        let _ = live.model.try_send(ModelInput::Text(text));
    }

    /// The desktop's Approve button: an explicit, local, human approval of
    /// a pending request in a live desktop conversation.
    pub fn approve_from_desktop(&self, id: &ApprovalId, approve: bool) -> Result<(), String> {
        let a = self.records.approval(id).ok_or("no such approval")?;
        if a.channel != Channel::Desktop {
            return Err("only desktop conversations can be approved with the button".into());
        }
        let live = lock(&self.live)
            .get(&a.conversation_id)
            .cloned()
            .ok_or("that conversation has ended; the approval is void")?;
        let answer = if approve {
            Confirmation::Affirmative
        } else {
            Confirmation::Negative
        };
        self.guard.decide(&live.who, id, answer, "desktop button")?;
        let text = if approve {
            format!(
                "[The owner clicked Approve in the desktop app. Call confirm_action with approval_id {id} now.]"
            )
        } else {
            "[The owner clicked Deny in the desktop app. Nothing was changed. Acknowledge briefly.]"
                .to_owned()
        };
        let _ = live.model.try_send(ModelInput::Text(text));
        Ok(())
    }

    fn pump_output(self: &Arc<Self>, live: &Arc<Live>, rx: Receiver<ModelOutput>) {
        let mut error = None;
        while let Ok(event) = rx.recv() {
            if live.ended.load(Ordering::Acquire) {
                break;
            }
            match event {
                ModelOutput::Ready => {
                    live.set_state(VoiceState::Listening);
                    if live.who.channel == Channel::Phone {
                        let _ = live.model.try_send(ModelInput::Text(prompt::phone_kickoff(
                            &self.config.owner_name,
                        )));
                        live.set_state(VoiceState::Thinking);
                    }
                }
                ModelOutput::Audio(chunk) => {
                    live.audio_out_ms
                        .fetch_add(chunk.duration_ms(), Ordering::Relaxed);
                    if !live.agent_turn_open.swap(true, Ordering::AcqRel) {
                        self.agent_started_speaking(live);
                    }
                    live.set_state(VoiceState::Speaking);
                    // Full: the channel is not keeping up; dropping keeps memory bounded.
                    let _ = live.out.try_send(ConversationOutput::Audio(chunk));
                }
                ModelOutput::Interrupted => {
                    live.agent_turn_open.store(false, Ordering::Release);
                    let _ = live.out.try_send(ConversationOutput::ClearPlayback);
                    live.set_state(VoiceState::Listening);
                }
                ModelOutput::TurnComplete => {
                    live.agent_turn_open.store(false, Ordering::Release);
                    live.set_state(VoiceState::Listening);
                }
                ModelOutput::UserTranscript(text) => {
                    lock(&live.heard).push((self.records.now(), text.clone()));
                    live.say(Speaker::User, &text);
                }
                ModelOutput::AgentTranscript(text) => live.say(Speaker::Agent, &text),
                ModelOutput::ToolCall(call) => {
                    live.set_state(VoiceState::Thinking);
                    live.say(Speaker::System, &format!("⚙ {}", call.name));
                    let me = self.clone();
                    let l = live.clone();
                    let _ = std::thread::Builder::new()
                        .name("kiri-tool".into())
                        .spawn(move || me.run_tool(&l, call));
                }
                ModelOutput::ToolCallCancelled(ids) => {
                    // Read-only tools are harmless to finish; an executing
                    // action is never abandoned half-way.
                    live.say(
                        Speaker::System,
                        &format!("model cancelled {} tool call(s)", ids.len()),
                    );
                }
                ModelOutput::Reconnecting => {
                    live.say(Speaker::System, "Reconnecting to the voice model…")
                }
                ModelOutput::Closed(reason) => {
                    error = reason;
                    break;
                }
            }
        }
        self.end(live, error);
    }

    fn agent_started_speaking(&self, live: &Live) {
        let now = Instant::now();
        let first = {
            let mut f = lock(&live.first_response_ms);
            if f.is_none() {
                *f = Some(now.duration_since(live.started).as_millis() as u64);
                *f
            } else {
                None
            }
        };
        if let Some(ms) = first {
            if let Some(call) = &live.call {
                let at = self.records.now();
                self.records
                    .update_call(call, |c| c.first_response_at = Some(at));
            }
            if let Some(i) = &live.who.incident {
                self.records.update_incident(i, |inc| {
                    inc.measure("voice_first_response", Duration::from_millis(ms))
                });
            }
        }
        if let Some(spoke) = lock(&live.last_speech).take() {
            let ms = now.duration_since(spoke).as_millis() as u64;
            *lock(&live.last_response_ms) = Some(ms);
            if let Some(i) = &live.who.incident {
                self.records.update_incident(i, |inc| {
                    inc.measure("voice_response_latency", Duration::from_millis(ms))
                });
            }
        }
    }

    fn run_tool(&self, live: &Arc<Live>, call: kai_domain::voiceops::ToolCall) {
        live.tool_calls.fetch_add(1, Ordering::Relaxed);
        let started = Instant::now();
        let result = self.toolbox.dispatch(&live.who, &call, live.as_ref());
        let ms = started.elapsed().as_millis() as u64;
        let status = result
            .get("status")
            .and_then(|s| s.as_str())
            .unwrap_or("ok")
            .to_owned();
        self.records.audit(
            AuditKind::ToolCall,
            Correlation {
                incident_id: live.who.incident.clone(),
                call_id: live.call.clone(),
                conversation_id: Some(live.who.conversation.clone()),
                approval_id: call.arg_str("approval_id").and_then(ApprovalId::new),
            },
            format!(
                "{}({}) → {status} in {ms} ms",
                call.name,
                call.arg_str("container").unwrap_or("")
            ),
        );
        if let Some(i) = &live.who.incident {
            self.records.update_incident(i, |inc| {
                inc.measure("last_tool_latency", Duration::from_millis(ms))
            });
        }
        if live.ended.load(Ordering::Acquire) {
            return;
        }
        let _ = live.model.send(ModelInput::ToolResult {
            call_id: call.id,
            name: call.name,
            result,
        });
    }

    /// Idempotent: the first caller ends it.
    fn end(&self, live: &Arc<Live>, error: Option<String>) {
        if live.ended.swap(true, Ordering::AcqRel) {
            return;
        }
        *lock(&live.error) = error.clone();
        *lock(&live.state) = VoiceState::Ended;
        let cancelled = self.guard.conversation_ended(&live.who.conversation);
        let usage = live.usage();
        if let Some(i) = &live.who.incident {
            self.records.update_incident(i, |inc| inc.usage.add(&usage));
        }
        let _ = live.model.try_send(ModelInput::Close);
        let _ = live
            .out
            .try_send(ConversationOutput::State(VoiceState::Ended));
        let _ = live.out.try_send(ConversationOutput::Closed(error.clone()));
        self.records.audit(
            AuditKind::ConversationEnded,
            Correlation {
                incident_id: live.who.incident.clone(),
                call_id: live.call.clone(),
                conversation_id: Some(live.who.conversation.clone()),
                approval_id: None,
            },
            format!(
                "after {} s (model audio {:.0} s in / {:.0} s out, {} tool calls){}{}",
                live.started.elapsed().as_secs(),
                usage.model_audio_in_ms as f64 / 1000.0,
                usage.model_audio_out_ms as f64 / 1000.0,
                usage.tool_calls,
                if cancelled.is_empty() {
                    String::new()
                } else {
                    format!("; {} pending approval(s) cancelled", cancelled.len())
                },
                error.map_or_else(String::new, |e| format!("; error: {e}"))
            ),
        );
        let view = live.view();
        lock(&self.live).remove(&live.who.conversation);
        let mut recent = lock(&self.recent);
        if recent.len() >= 20 {
            recent.pop_front();
        }
        recent.push_back(view);
    }
}
