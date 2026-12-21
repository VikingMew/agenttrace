//! Bundle v1 wire format. Integrity and topology checks belong to the verifier.
use crate::{RawBytes, RawPayload, canonical};
use anyhow::{Context, Result, ensure};
use serde_json::Value;

#[derive(Debug, Clone)]
pub struct BundleV1(Value);

impl BundleV1 {
    pub fn new(value: Value) -> Result<Self> {
        ensure!(value["bundle_version"] == 1, "unsupported bundle version");
        let events = match value["entity_type"].as_str() {
            Some("agent_run" | "conversation_block") => {
                ensure!(value["seal_summary"].is_object(), "missing seal summary");
                if value["entity_type"] == "agent_run" {
                    ensure!(value["agent_run"].is_object(), "missing execution");
                } else {
                    ensure!(
                        value["conversation_ref"].is_object() && value["agent_run_refs"].is_array(),
                        "missing block references"
                    );
                }
                value["events"]
                    .as_array()
                    .context("missing events")?
                    .as_slice()
            }
            Some("conversation") => {
                ensure!(
                    value["conversation"].is_object() && value["block_refs"].is_array(),
                    "missing conversation references"
                );
                std::slice::from_ref(&value["close_event"])
            }
            _ => anyhow::bail!("unknown bundle entity"),
        };
        ensure!(!events.is_empty(), "empty bundle");
        for event in events {
            RawPayload::from_event(event)?;
        }
        Ok(Self(value))
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        Self::new(serde_json::from_slice(bytes)?)
    }

    pub fn value(&self) -> &Value {
        &self.0
    }
    pub fn encode(self) -> Result<Vec<u8>> {
        canonical(self.0)
    }
}

impl RawPayload {
    pub fn from_event(event: &Value) -> Result<Self> {
        let body = Self {
            payload: event["payload"].clone(),
            raw: RawBytes::decode(event)?,
        };
        body.validate()?;
        Ok(body)
    }

    /// Returns borrowed slices in request/response order. An empty slice
    /// represents a real zero-byte part, not an absent part.
    pub fn split_parts(&self) -> Result<Vec<&[u8]>> {
        self.validate()?;
        let bytes = self.raw.bytes().context("missing raw")?;
        self.payload["parts"]
            .as_array()
            .context("missing parts")?
            .iter()
            .map(|part| {
                let start = usize::try_from(part["offset"].as_u64().context("offset")?)?;
                let len = usize::try_from(part["length"].as_u64().context("length")?)?;
                bytes.get(start..start + len).context("invalid range")
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RawPartsBuilder;
    use serde_json::json;

    #[test]
    fn multipart_wire_roundtrip() -> Result<()> {
        let binary: Vec<u8> = (0..=255).collect();
        for index in 0..=binary.len() {
            let (req, res) = binary.split_at(index);
            let mut parts = RawPartsBuilder::default();
            parts.push("request", "application/octet-stream", req)?;
            parts.push("response", "application/octet-stream", res)?;
            let data = parts.finish(json!({}))?;
            let mut event = data.raw.encode();
            event["payload"] = data.payload;
            let encoded = canonical(event)?;
            let restored = RawPayload::from_event(&serde_json::from_slice(&encoded)?)?;
            assert_eq!(restored.split_parts()?, [req, res]);
        }
        Ok(())
    }

    #[test]
    fn canonical_wire_permutations() -> Result<()> {
        let mut event = RawBytes::Empty.encode();
        event["payload"] = json!({"β":2,"a":1});
        let fields = [
            "\"bundle_version\":1".into(),
            "\"entity_type\":\"agent_run\"".into(),
            "\"agent_run\":{}".into(),
            "\"seal_summary\":{}".into(),
            format!("\"events\":[{event}]"),
        ];
        let expected =
            BundleV1::decode(format!("{{{}}}", fields.join(",")).as_bytes())?.encode()?;
        for mut rank in 0..120 {
            let mut remaining = fields.to_vec();
            let mut ordered = vec![];
            while !remaining.is_empty() {
                let n = remaining.len();
                ordered.push(remaining.remove(rank % n));
                rank /= n;
            }
            let wire = format!("{{{}}}", ordered.join(","));
            assert_eq!(BundleV1::decode(wire.as_bytes())?.encode()?, expected);
        }
        let mut invalid: Value = serde_json::from_slice(&expected)?;
        invalid["events"][0]["raw_byte_len"] = json!(1);
        assert!(BundleV1::new(invalid).is_err());
        assert!(BundleV1::decode(br#"{"bundle_version":2}"#).is_err());
        Ok(())
    }
}
