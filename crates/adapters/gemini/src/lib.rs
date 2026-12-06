//! Kai's driven adapter for the Gemini Live API.
//!
//! Implements the domain's [`VoiceModel`] port with the `gemini-live` crate
//! (jacoblincool/gemini-live-rs): native audio in and out, input and output
//! transcription, typed function calls, server voice-activity detection with
//! barge-in (`interrupted`), and transparent reconnection with session
//! resumption on `goAway` or a dropped socket.
//!
//! Wire facts (Gemini Live API): input is raw 16-bit little-endian PCM with
//! its rate in the MIME type (`audio/pcm;rate=8000` is resampled by the
//! service), output is 16-bit PCM at 24 kHz.
//!
//! The adapter owns a small Tokio runtime; the port itself is synchronous,
//! bridged with the std channels the domain defines.

#![forbid(unsafe_code)]

use std::sync::Arc;
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::time::Duration;

use gemini_live::session::{ReconnectPolicy, Session, SessionConfig};
use gemini_live::transport::{Auth, TransportConfig};
use gemini_live::types::{
    ActivityHandling, AudioTranscriptionConfig, AutomaticActivityDetection, Content,
    ContextWindowCompressionConfig, EndSensitivity, FunctionDeclaration, FunctionResponse,
    GenerationConfig, Modality, Part, PrebuiltVoiceConfig, RealtimeInputConfig, ServerEvent,
    SessionResumptionConfig, SetupConfig, SlidingWindow, SpeechConfig, StartSensitivity, Tool,
    TurnCoverage, VoiceConfig,
};
use kai_domain::voiceops::{
    AudioChunk, ModelInput, ModelLink, ModelOutput, ParamKind, ToolCall, ToolSpec, ToolValue,
    VoiceModel, VoiceModelError, VoiceSetup,
};
use serde_json::{Map, Value, json};

/// Gemini Live's output sample rate.
pub const OUTPUT_SAMPLE_RATE: u32 = 24_000;
/// The default model, as in Google's own Live API examples.
pub const DEFAULT_MODEL: &str = "gemini-3.8-live";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

/// The Gemini Live API, with an API key.
pub struct GeminiLive {
    api_key: String,
    model: String,
    runtime: Arc<tokio::runtime::Runtime>,
}

/// Never prints the key.
impl std::fmt::Debug for GeminiLive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GeminiLive")
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

impl GeminiLive {
    pub fn new(api_key: String, model: Option<String>) -> Result<Self, String> {
        if api_key.trim().is_empty() {
            return Err("GEMINI_API_KEY is empty".into());
        }
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("kiri-gemini")
            .enable_all()
            .build()
            .map_err(|e| format!("cannot start the Gemini runtime: {e}"))?;
        Ok(Self {
            api_key: api_key.trim().to_owned(),
            model: model
                .map(|m| m.trim().trim_start_matches("models/").to_owned())
                .filter(|m| !m.is_empty())
                .unwrap_or_else(|| DEFAULT_MODEL.to_owned()),
            runtime: Arc::new(runtime),
        })
    }

    fn session_config(&self, setup: &VoiceSetup) -> SessionConfig {
        SessionConfig {
            transport: TransportConfig {
                auth: Auth::ApiKey(self.api_key.clone()),
                connect_timeout: Duration::from_secs(15),
                ..TransportConfig::default()
            },
            setup: SetupConfig {
                model: format!("models/{}", self.model),
                generation_config: Some(GenerationConfig {
                    response_modalities: Some(vec![Modality::Audio]),
                    speech_config: setup.voice_name.as_ref().map(|v| SpeechConfig {
                        voice_config: VoiceConfig {
                            prebuilt_voice_config: PrebuiltVoiceConfig {
                                voice_name: v.clone(),
                            },
                        },
                    }),
                    ..GenerationConfig::default()
                }),
                system_instruction: Some(Content {
                    role: None,
                    parts: vec![Part {
                        text: Some(setup.system_instruction.clone()),
                        inline_data: None,
                    }],
                }),
                tools: Some(vec![Tool::FunctionDeclarations(
                    setup.tools.iter().map(declaration).collect(),
                )]),
                realtime_input_config: Some(RealtimeInputConfig {
                    automatic_activity_detection: Some(AutomaticActivityDetection {
                        disabled: Some(false),
                        start_of_speech_sensitivity: Some(StartSensitivity::StartSensitivityHigh),
                        end_of_speech_sensitivity: Some(EndSensitivity::EndSensitivityLow),
                        prefix_padding_ms: Some(40),
                        silence_duration_ms: Some(600),
                    }),
                    // Barge-in: the owner speaking interrupts Kiri.
                    activity_handling: Some(ActivityHandling::StartOfActivityInterrupts),
                    turn_coverage: Some(TurnCoverage::TurnIncludesOnlyActivity),
                }),
                session_resumption: Some(SessionResumptionConfig::default()),
                context_window_compression: Some(ContextWindowCompressionConfig {
                    sliding_window: Some(SlidingWindow::default()),
                    trigger_tokens: None,
                }),
                input_audio_transcription: Some(AudioTranscriptionConfig::default()),
                output_audio_transcription: Some(AudioTranscriptionConfig::default()),
                ..SetupConfig::default()
            },
            reconnect: ReconnectPolicy {
                enabled: true,
                max_attempts: Some(5),
                ..ReconnectPolicy::default()
            },
        }
    }
}

/// A tool spec as a Gemini function declaration (JSON Schema parameters).
pub fn declaration(spec: &ToolSpec) -> FunctionDeclaration {
    let mut properties = Map::new();
    let mut required = Vec::new();
    for p in &spec.params {
        let mut schema = Map::new();
        match &p.kind {
            ParamKind::String => {
                schema.insert("type".into(), json!("string"));
            }
            ParamKind::Integer => {
                schema.insert("type".into(), json!("integer"));
            }
            ParamKind::OneOf(values) => {
                schema.insert("type".into(), json!("string"));
                schema.insert("enum".into(), json!(values));
            }
        }
        schema.insert("description".into(), json!(p.description));
        properties.insert(p.name.into(), Value::Object(schema));
        if p.required {
            required.push(p.name);
        }
    }
    let mut parameters = json!({ "type": "object", "properties": properties });
    if !required.is_empty() {
        parameters["required"] = json!(required);
    }
    FunctionDeclaration {
        name: spec.name.into(),
        description: spec.description.into(),
        parameters,
        scheduling: None,
        behavior: None,
    }
}

/// JSON → the domain's tool value.
pub fn from_json(v: &Value) -> ToolValue {
    match v {
        Value::Null => ToolValue::Null,
        Value::Bool(b) => ToolValue::Bool(*b),
        Value::Number(n) => n
            .as_i64()
            .map(ToolValue::Int)
            .unwrap_or_else(|| ToolValue::Float(n.as_f64().unwrap_or(0.0))),
        Value::String(s) => ToolValue::Str(s.clone()),
        Value::Array(a) => ToolValue::List(a.iter().map(from_json).collect()),
        Value::Object(o) => {
            ToolValue::Map(o.iter().map(|(k, v)| (k.clone(), from_json(v))).collect())
        }
    }
}

/// The domain's tool value → JSON.
pub fn to_json(v: &ToolValue) -> Value {
    match v {
        ToolValue::Null => Value::Null,
        ToolValue::Bool(b) => json!(b),
        ToolValue::Int(n) => json!(n),
        ToolValue::Float(f) => json!(f),
        ToolValue::Str(s) => json!(s),
        ToolValue::List(l) => Value::Array(l.iter().map(to_json).collect()),
        ToolValue::Map(m) => {
            Value::Object(m.iter().map(|(k, v)| (k.clone(), to_json(v))).collect())
        }
    }
}

/// A function response must be a JSON object.
fn response_object(v: &ToolValue) -> Value {
    match to_json(v) {
        o @ Value::Object(_) => o,
        other => json!({ "result": other }),
    }
}

fn pcm_le(samples: &[i16]) -> Vec<u8> {
    samples.iter().flat_map(|s| s.to_le_bytes()).collect()
}

fn pcm_from_le(bytes: &[u8]) -> Vec<i16> {
    bytes
        .chunks_exact(2)
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .collect()
}

/// One server event → what the conversation needs (none for bookkeeping).
pub fn map_event(event: ServerEvent) -> Option<ModelOutput> {
    Some(match event {
        ServerEvent::ModelAudio(bytes) => ModelOutput::Audio(AudioChunk {
            sample_rate: OUTPUT_SAMPLE_RATE,
            samples: pcm_from_le(&bytes),
        }),
        ServerEvent::Interrupted => ModelOutput::Interrupted,
        ServerEvent::TurnComplete => ModelOutput::TurnComplete,
        ServerEvent::InputTranscription(t) => ModelOutput::UserTranscript(t),
        ServerEvent::OutputTranscription(t) => ModelOutput::AgentTranscript(t),
        ServerEvent::ToolCall(calls) => {
            // Several calls in one message are delivered one by one.
            let c = calls.into_iter().next()?;
            ModelOutput::ToolCall(ToolCall {
                id: c.id,
                name: c.name,
                args: from_json(&c.args),
            })
        }
        ServerEvent::ToolCallCancellation(ids) => ModelOutput::ToolCallCancelled(ids),
        ServerEvent::GoAway { .. } => ModelOutput::Reconnecting,
        ServerEvent::Closed { reason } => ModelOutput::Closed(Some(reason)),
        ServerEvent::Error(e) => ModelOutput::Closed(Some(format!("Gemini error: {}", e.message))),
        _ => return None,
    })
}

impl VoiceModel for GeminiLive {
    fn connect(&self, setup: VoiceSetup) -> Result<ModelLink, VoiceModelError> {
        let config = self.session_config(&setup);
        let session = self
            .runtime
            .block_on(async {
                tokio::time::timeout(CONNECT_TIMEOUT, Session::connect(config)).await
            })
            .map_err(|_| VoiceModelError::Connect("timed out connecting to Gemini Live".into()))?
            .map_err(|e| VoiceModelError::Connect(e.to_string()))?;
        let (in_tx, in_rx) = sync_channel::<ModelInput>(256);
        let (out_tx, out_rx) = sync_channel::<ModelOutput>(4096);
        let _ = out_tx.try_send(ModelOutput::Ready);

        // Model → conversation.
        let mut events = session.clone();
        let out = out_tx.clone();
        self.runtime.spawn(async move {
            while let Some(event) = events.next_event().await {
                let is_close = matches!(event, ServerEvent::Closed { .. } | ServerEvent::Error(_));
                if let ServerEvent::ToolCall(calls) = &event {
                    if calls.len() > 1 {
                        for c in calls.iter().cloned() {
                            if send(
                                &out,
                                ModelOutput::ToolCall(ToolCall {
                                    id: c.id,
                                    name: c.name,
                                    args: from_json(&c.args),
                                }),
                            )
                            .is_err()
                            {
                                return;
                            }
                        }
                        continue;
                    }
                }
                if let Some(o) = map_event(event) {
                    if send(&out, o).is_err() {
                        return;
                    }
                }
                if is_close {
                    return;
                }
            }
            let _ = out.try_send(ModelOutput::Closed(None));
        });

        // Conversation → model, on a plain thread (the port is blocking).
        let handle = self.runtime.handle().clone();
        std::thread::Builder::new()
            .name("kiri-gemini-send".into())
            .spawn(move || forward(&handle, session, in_rx, out_tx))
            .map_err(|e| VoiceModelError::Connect(e.to_string()))?;
        Ok(ModelLink {
            input: in_tx,
            output: out_rx,
        })
    }

    fn describe(&self) -> String {
        format!("Gemini Live ({})", self.model)
    }
}

/// Audio may be dropped when the conversation is not keeping up; control
/// events must arrive, so they wait briefly.
fn send(out: &SyncSender<ModelOutput>, o: ModelOutput) -> Result<(), ()> {
    match out.try_send(o) {
        Ok(()) => Ok(()),
        Err(TrySendError::Full(ModelOutput::Audio(_))) => Ok(()),
        Err(TrySendError::Full(o)) => {
            let out = out.clone();
            // Rare: the queue holds thousands of events.
            std::thread::spawn(move || {
                let _ = out.send(o);
            });
            Ok(())
        }
        Err(TrySendError::Disconnected(_)) => Err(()),
    }
}

fn forward(
    handle: &tokio::runtime::Handle,
    session: Session,
    rx: Receiver<ModelInput>,
    out: SyncSender<ModelOutput>,
) {
    while let Ok(input) = rx.recv() {
        let sent = match input {
            ModelInput::Audio(chunk) => handle
                .block_on(session.send_audio_at_rate(&pcm_le(&chunk.samples), chunk.sample_rate)),
            ModelInput::Text(t) => handle.block_on(session.send_text(&t)),
            ModelInput::ToolResult {
                call_id,
                name,
                result,
            } => handle.block_on(session.send_tool_response(vec![FunctionResponse {
                id: call_id,
                name,
                response: response_object(&result),
            }])),
            ModelInput::Close => break,
        };
        if let Err(e) = sent {
            let _ = out.try_send(ModelOutput::Closed(Some(format!(
                "sending to Gemini failed: {e}"
            ))));
            break;
        }
    }
    let _ = handle
        .block_on(async { tokio::time::timeout(Duration::from_secs(3), session.close()).await });
}

#[cfg(test)]
mod tests {
    use super::*;
    use kai_domain::voiceops::ToolParam;

    #[test]
    fn tool_specs_become_json_schema_declarations() {
        let spec = ToolSpec {
            name: "add_restriction",
            description: "d",
            params: vec![
                ToolParam {
                    name: "kind",
                    kind: ParamKind::OneOf(vec!["protect_container", "read_only"]),
                    description: "k",
                    required: true,
                },
                ToolParam {
                    name: "lines",
                    kind: ParamKind::Integer,
                    description: "n",
                    required: false,
                },
            ],
        };
        let d = declaration(&spec);
        assert_eq!(d.parameters["type"], "object");
        assert_eq!(d.parameters["properties"]["kind"]["enum"][1], "read_only");
        assert_eq!(d.parameters["properties"]["lines"]["type"], "integer");
        assert_eq!(d.parameters["required"], json!(["kind"]));
        let empty = declaration(&ToolSpec {
            name: "list_containers",
            description: "d",
            params: vec![],
        });
        assert!(empty.parameters.get("required").is_none());
    }

    #[test]
    fn values_round_trip_and_responses_are_objects() {
        let v = json!({"container": "payment", "lines": 20, "ok": true, "xs": [1.5, null]});
        assert_eq!(to_json(&from_json(&v)), v);
        assert_eq!(
            response_object(&ToolValue::List(vec![])),
            json!({"result": []})
        );
    }

    #[test]
    fn audio_and_control_events_map() {
        let Some(ModelOutput::Audio(a)) =
            map_event(ServerEvent::ModelAudio(vec![1u8, 0, 255, 255].into()))
        else {
            panic!()
        };
        assert_eq!(a.samples, [1, -1]);
        assert_eq!(a.sample_rate, 24_000);
        assert_eq!(
            map_event(ServerEvent::Interrupted),
            Some(ModelOutput::Interrupted)
        );
        assert_eq!(map_event(ServerEvent::SetupComplete), None);
        assert_eq!(pcm_le(&[1, -1]), [1, 0, 255, 255]);
    }

    #[test]
    fn the_key_is_never_debug_printed() {
        let g = GeminiLive::new("secret-key-123".into(), None).unwrap();
        assert!(!format!("{g:?}").contains("secret"));
        assert_eq!(g.describe(), format!("Gemini Live ({DEFAULT_MODEL})"));
    }
}
