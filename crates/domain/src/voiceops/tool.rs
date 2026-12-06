//! Typed tools the voice model may request, and the values they exchange.
//! The model never executes anything: it asks, and the application decides.

/// A structured value: tool arguments and tool results.
#[derive(Clone, Debug, PartialEq)]
pub enum ToolValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    List(Vec<ToolValue>),
    Map(Vec<(String, ToolValue)>),
}

impl ToolValue {
    pub fn str(s: impl Into<String>) -> Self {
        Self::Str(s.into())
    }

    pub fn map<K: Into<String>>(entries: impl IntoIterator<Item = (K, ToolValue)>) -> Self {
        Self::Map(entries.into_iter().map(|(k, v)| (k.into(), v)).collect())
    }

    pub fn strings(items: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self::List(items.into_iter().map(|s| Self::Str(s.into())).collect())
    }

    pub fn get(&self, key: &str) -> Option<&ToolValue> {
        match self {
            Self::Map(m) => m.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int(n) => Some(*n),
            Self::Float(f) if f.fract() == 0.0 => Some(*f as i64),
            Self::Str(s) => s.trim().parse().ok(),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ToolCall {
    /// The model's ID for this call, echoed in the result.
    pub id: String,
    pub name: String,
    pub args: ToolValue,
}

impl ToolCall {
    pub fn arg_str(&self, key: &str) -> Option<&str> {
        self.args
            .get(key)?
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    pub fn arg_i64(&self, key: &str) -> Option<i64> {
        self.args.get(key)?.as_i64()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParamKind {
    String,
    Integer,
    OneOf(Vec<&'static str>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolParam {
    pub name: &'static str,
    pub kind: ParamKind,
    pub description: &'static str,
    pub required: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub params: Vec<ToolParam>,
}
