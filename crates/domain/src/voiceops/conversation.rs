//! Real-time voice conversations, independent of the model and the channel.
//!
//! Audio is PCM16 mono with its sample rate attached; each adapter converts
//! to what its side needs (μ-law 8 kHz for the phone, the device rate for
//! the desktop, the model's own rates). Streams are std channels: bounded
//! where the producer is real-time, so a slow consumer drops audio instead
//! of growing memory.

use std::sync::mpsc::{Receiver, SyncSender};

use super::ids::ConversationId;
use super::tool::{ToolCall, ToolSpec, ToolValue};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Channel {
    Desktop,
    Phone,
}

impl Channel {
    pub fn label(self) -> &'static str {
        match self {
            Self::Desktop => "desktop",
            Self::Phone => "phone",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        match word {
            "desktop" => Some(Self::Desktop),
            "phone" => Some(Self::Phone),
            _ => None,
        }
    }
}

/// PCM16 mono audio.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioChunk {
    pub sample_rate: u32,
    pub samples: Vec<i16>,
}

impl AudioChunk {
    pub fn duration_ms(&self) -> u64 {
        if self.sample_rate == 0 {
            return 0;
        }
        self.samples.len() as u64 * 1000 / u64::from(self.sample_rate)
    }

    /// Root-mean-square level, 0.0–1.0.
    pub fn level(&self) -> f32 {
        if self.samples.is_empty() {
            return 0.0;
        }
        let sum: f64 = self
            .samples
            .iter()
            .map(|&s| {
                let v = f64::from(s) / 32768.0;
                v * v
            })
            .sum();
        (sum / self.samples.len() as f64).sqrt() as f32
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Speaker {
    User,
    Agent,
    System,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VoiceState {
    Connecting,
    Listening,
    Thinking,
    Speaking,
    Ended,
}

impl VoiceState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Connecting => "Connecting",
            Self::Listening => "Listening",
            Self::Thinking => "Thinking",
            Self::Speaking => "Speaking",
            Self::Ended => "Ended",
        }
    }
}

/// From a channel (microphone, phone line) into the conversation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConversationInput {
    Audio(AudioChunk),
    /// A phone keypad press (`1` approve, `2` deny a pending approval).
    Dtmf(char),
    /// The channel ended: the call hung up, the person pressed stop.
    Hangup,
}

/// From the conversation out to the channel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConversationOutput {
    Audio(AudioChunk),
    /// The person spoke over the agent: drop buffered playback now.
    ClearPlayback,
    Transcript {
        speaker: Speaker,
        text: String,
    },
    State(VoiceState),
    /// The agent finished the conversation; hang up after playback drains.
    EndCall,
    /// The conversation is over (with an error, if it failed).
    Closed(Option<String>),
}

/// A live conversation, as a channel adapter holds it.
#[derive(Debug)]
pub struct ConversationLink {
    pub id: ConversationId,
    pub input: SyncSender<ConversationInput>,
    pub output: Receiver<ConversationOutput>,
}

/// What a voice model session is set up with.
#[derive(Clone, Debug, PartialEq)]
pub struct VoiceSetup {
    pub system_instruction: String,
    pub tools: Vec<ToolSpec>,
    /// Sample rate of the audio this session will send.
    pub input_sample_rate: u32,
    pub voice_name: Option<String>,
    /// BCP-47 hints for transcription, e.g. `kn-IN`, `en-IN`.
    pub language_codes: Vec<String>,
}

/// Into a voice model session.
#[derive(Clone, Debug, PartialEq)]
pub enum ModelInput {
    Audio(AudioChunk),
    /// Text as user input (a kickoff instruction such as "greet the owner").
    Text(String),
    ToolResult {
        call_id: String,
        name: String,
        result: ToolValue,
    },
    Close,
}

/// Out of a voice model session.
#[derive(Clone, Debug, PartialEq)]
pub enum ModelOutput {
    Ready,
    Audio(AudioChunk),
    /// The model stopped speaking because the person spoke.
    Interrupted,
    TurnComplete,
    UserTranscript(String),
    AgentTranscript(String),
    ToolCall(ToolCall),
    ToolCallCancelled(Vec<String>),
    /// Connection lost; the adapter is resuming the session.
    Reconnecting,
    Closed(Option<String>),
}

#[derive(Debug)]
pub struct ModelLink {
    pub input: SyncSender<ModelInput>,
    pub output: Receiver<ModelOutput>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_duration_and_level() {
        let c = AudioChunk {
            sample_rate: 8000,
            samples: vec![i16::MAX; 160],
        };
        assert_eq!(c.duration_ms(), 20);
        assert!(c.level() > 0.99);
        let silent = AudioChunk {
            sample_rate: 8000,
            samples: vec![0; 160],
        };
        assert_eq!(silent.level(), 0.0);
    }
}
