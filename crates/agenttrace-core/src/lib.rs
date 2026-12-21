mod bundle;
use anyhow::{Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
pub use bundle::BundleV1;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum TraceError {
    #[error("idempotency conflict")]
    IdempotencyConflict,
    #[error("sealed chain")]
    SealedChainError,
    #[error("stale block")]
    StaleBlock,
    #[error("concurrent write conflict")]
    ConcurrencyRetryable,
    #[error("WORM conflict")]
    WormConflict,
    #[error("missing evidence")]
    Unverifiable,
    #[error("waiting for dependent archives")]
    WaitingDeps,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RawBytes {
    None,
    Empty,
    Bytes(Vec<u8>),
}
impl RawBytes {
    pub fn bytes(&self) -> Option<&[u8]> {
        match self {
            Self::None => None,
            Self::Empty => Some(&[]),
            Self::Bytes(v) => Some(v),
        }
    }
    pub fn encode(&self) -> Value {
        let b = self.bytes();
        json!({"raw_encoding":b.map(|_|"base64"),"raw_base64":b.map(|v|STANDARD.encode(v)),"raw_byte_len":b.map(|v|v.len())})
    }
    pub fn decode(v: &Value) -> Result<Self> {
        let raw = match v["raw_base64"].as_str() {
            Some(s) => Self::from(Some(STANDARD.decode(s)?)),
            None => Self::None,
        };
        for (k, val) in raw.encode().as_object().unwrap() {
            ensure!(v.get(k) == Some(val), "invalid raw encoding")
        }
        Ok(raw)
    }
}
impl From<Option<Vec<u8>>> for RawBytes {
    fn from(b: Option<Vec<u8>>) -> Self {
        match b {
            None => Self::None,
            Some(v) if v.is_empty() => Self::Empty,
            Some(v) => Self::Bytes(v),
        }
    }
}
#[derive(Debug, Clone)]
pub struct RawPayload {
    pub payload: Value,
    pub raw: RawBytes,
}
impl RawPayload {
    pub fn validate(&self) -> Result<()> {
        ensure!(self.payload.is_object(), "expected object");
        if let Some(parts) = self.payload.get("parts") {
            let size = self
                .raw
                .bytes()
                .ok_or_else(|| anyhow::anyhow!("parts without raw"))?
                .len() as u64;
            let mut end = 0;
            let mut directions = ["request", "response"].into_iter();
            for part in parts
                .as_array()
                .ok_or_else(|| anyhow::anyhow!("invalid parts"))?
            {
                let expected = directions.next();
                ensure!(
                    expected.is_some()
                        && part["direction"].as_str() == expected
                        && part["media_type"].as_str().is_some_and(|s| !s.is_empty()),
                    "invalid part"
                );
                ensure!(part["offset"].as_u64() == Some(end), "invalid offset");
                end = end
                    .checked_add(
                        part["length"]
                            .as_u64()
                            .ok_or_else(|| anyhow::anyhow!("invalid length"))?,
                    )
                    .ok_or_else(|| anyhow::anyhow!("overflow"))?;
                ensure!(end <= size, "part out of bounds");
            }
            ensure!(directions.len() < 2 && end == size, "incomplete parts");
        }
        Ok(())
    }
}
#[derive(Default)]
pub struct RawPartsBuilder {
    data: Vec<u8>,
    parts: Vec<Value>,
}
impl RawPartsBuilder {
    pub fn push(&mut self, direction: &str, media_type: &str, b: &[u8]) -> Result<()> {
        ensure!(
            matches!(
                (self.parts.len(), direction),
                (0, "request") | (1, "response")
            ),
            "invalid direction"
        );
        self.parts.push(json!({"direction":direction,"media_type":media_type,"offset":self.data.len(),"length":b.len()}));
        self.data.extend_from_slice(b);
        Ok(())
    }
    pub fn finish(self, mut payload: Value) -> Result<RawPayload> {
        ensure!(
            payload.is_object() && !self.parts.is_empty(),
            "missing parts"
        );
        payload["parts"] = Value::Array(self.parts);
        let p = RawPayload {
            payload,
            raw: RawBytes::from(Some(self.data)),
        };
        p.validate()?;
        Ok(p)
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentMeta {
    pub agent_name: String,
    pub agent_version: String,
    pub model_provider: String,
    pub model_name: String,
    pub model_params: Value,
    pub config_snapshot: Value,
}
#[derive(Clone, Copy, Debug)]
pub struct Actor {
    pub id: Uuid,
    pub kind: &'static str,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Event {
    LlmCall,
    ToolCall,
    ToolResult,
    Error,
    Retry,
    ModelSwitch,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Completed,
    Failed,
    Cancelled,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "UPPERCASE")]
pub enum Verdict {
    Verified,
    Unverifiable,
    Mismatch,
}
#[derive(Debug, Serialize, Deserialize)]
pub struct Finding {
    pub code: String,
    pub location: String,
}
#[derive(Debug, Serialize, Deserialize)]
pub struct Report {
    pub verdict: Verdict,
    pub findings: Vec<Finding>,
    pub checked: usize,
}
pub fn canonical(mut bundle: Value) -> Result<Vec<u8>> {
    bundle.sort_all_objects();
    Ok(serde_json::to_vec(&bundle)?)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn raw_roundtrip() {
        for raw in [
            RawBytes::None,
            RawBytes::Empty,
            RawBytes::Bytes((0..=255).collect()),
        ] {
            assert_eq!(RawBytes::decode(&raw.encode()).unwrap(), raw);
        }
        let mut b = RawPartsBuilder::default();
        b.push("request", "text/plain", b"x").unwrap();
        b.push("response", "binary", &[0, 255]).unwrap();
        let mut p = b.finish(json!({})).unwrap();
        p.validate().unwrap();
        assert_eq!(p.raw.bytes().unwrap(), [120, 0, 255]);
        p.payload["parts"][1]["length"] = json!(3);
        assert!(p.validate().is_err());
    }
    #[test]
    fn stable_keys() {
        for n in 0..100 {
            assert_eq!(
                canonical(json!({"b":[{"x":n,"a":1}],"a":0})).unwrap(),
                canonical(json!({"a":0,"b":[{"a":1,"x":n}]})).unwrap()
            )
        }
    }
}

/// Typed business inputs. Agent-specific metadata remains JSON so providers
/// can retain response fields without changing the database schema.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum EventData {
    Retry {
        previous_call_id: String,
        next_call_id: String,
        reason: String,
    },
    ModelSwitch {
        previous_model: String,
        next_model: String,
        reason: String,
    },
    ToolResult {
        tool_name: String,
        output: Value,
        exit_status: i32,
        elapsed_ms: u64,
    },
    ToolCall {
        tool_name: String,
        arguments: Value,
    },
    LlmCall {
        provider: String,
        model: String,
        parameters: Value,
        usage: Value,
        elapsed_ms: u64,
    },
    Error {
        code: String,
        reason: String,
    },
}
impl EventData {
    pub fn kind(&self) -> Event {
        match self {
            Self::Retry { .. } => Event::Retry,
            Self::ModelSwitch { .. } => Event::ModelSwitch,
            Self::ToolResult { .. } => Event::ToolResult,
            Self::ToolCall { .. } => Event::ToolCall,
            Self::LlmCall { .. } => Event::LlmCall,
            Self::Error { .. } => Event::Error,
        }
    }
}
