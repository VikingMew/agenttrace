pub use agenttrace_core::*;
pub use agenttrace_pg::{Client, Start, connect};
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use uuid::Uuid;

/// Capture the body before parsing; retain only explicitly allowed metadata.
pub fn capture(body: &[u8], headers: &[(&str, &str)], limit: usize) -> Result<RawPayload> {
    if body.len() > limit {
        tracing::error!(
            size = body.len(),
            limit,
            "raw body exceeds configured maximum"
        );
        anyhow::bail!("raw body exceeds configured maximum");
    }
    let raw = RawBytes::from(Some(body.to_vec()));
    let mut excluded = Vec::new();
    let mut kept = Vec::new();
    for &(name, value) in headers {
        let key = name.to_ascii_lowercase();
        if matches!(
            key.as_str(),
            "content-type" | "content-length" | "content-encoding"
        ) {
            kept.push((key, value))
        } else {
            excluded.push(key)
        }
    }
    Ok(RawPayload {
        raw,
        payload: json!({"headers":kept,"excluded_headers":excluded}),
    })
}
#[derive(Clone)]
pub struct Conversation {
    pub db: Client,
    pub id: Uuid,
}
impl Conversation {
    pub async fn create(db: Client, id: Uuid, redo: Option<Uuid>) -> Result<Self> {
        db.root(id, redo).await?;
        Ok(Self { db, id })
    }
    pub async fn fork(&self, id: Uuid, after: Uuid) -> Result<Self> {
        self.db.fork(id, self.id, after).await?;
        Ok(Self {
            db: self.db.clone(),
            id,
        })
    }
    pub async fn input(&self, q: Uuid, p: &RawPayload) -> Result<Block> {
        ensure!(p.raw.bytes().is_some(), "missing input");
        let input = self
            .db
            .conversation_event(self.id, q, "USER_INPUT", p, None)
            .await?;
        Ok(Block {
            conversation: self.clone(),
            input,
        })
    }
    pub async fn close(&self, q: Uuid) -> Result<Uuid> {
        self.db.close(self.id, q, &json!({})).await
    }
    pub async fn history(&self) -> Result<Vec<Value>> {
        self.db.history(self.id).await
    }
}
#[derive(Clone)]
pub struct Block {
    pub conversation: Conversation,
    pub input: Uuid,
}
impl Block {
    pub async fn start(&self, s: &Start) -> Result<Run> {
        let c = &self.conversation;
        let id = c.db.start(c.id, self.input, s).await?;
        Ok(Run {
            block: self.clone(),
            id,
        })
    }
    pub async fn output(&self, q: Uuid, p: &RawPayload) -> Result<Uuid> {
        ensure!(p.raw.bytes().is_some(), "missing output");
        let c = &self.conversation;
        c.db.conversation_event(c.id, q, "ASSISTANT_OUTPUT", p, Some(self.input))
            .await
    }
    pub async fn intervene(&self, q: Uuid, p: &RawPayload) -> Result<Uuid> {
        let c = &self.conversation;
        c.db.conversation_event(c.id, q, "HUMAN_INTERVENTION", p, Some(self.input))
            .await
    }
    pub async fn end(&self, q: Uuid) -> Result<Uuid> {
        let c = &self.conversation;
        c.db.end(c.id, self.input, q, &json!({})).await
    }
    pub async fn recover(
        &self,
        q: Uuid,
        end: Uuid,
        reason: &str,
        outcome: Outcome,
    ) -> Result<Uuid> {
        let c = &self.conversation;
        c.db.recover(c.id, self.input, q, end, reason, outcome)
            .await
    }
}
#[derive(Clone)]
pub struct Run {
    pub block: Block,
    pub id: Uuid,
}
impl Run {
    pub async fn record(
        &self,
        q: Uuid,
        call: Option<&str>,
        data: &EventData,
        captured: &RawPayload,
    ) -> Result<Uuid> {
        let mut p = captured.clone();
        ensure!(p.payload.is_object(), "expected metadata object");
        if matches!(
            data,
            EventData::ToolCall { .. } | EventData::ToolResult { .. } | EventData::LlmCall { .. }
        ) {
            ensure!(p.raw.bytes().is_some(), "missing interaction body");
        }
        if matches!(
            data,
            EventData::ToolCall { .. } | EventData::ToolResult { .. }
        ) {
            ensure!(call.is_some_and(|s| !s.is_empty()), "missing call ID");
        }
        if let EventData::Retry {
            previous_call_id,
            next_call_id,
            ..
        } = data
        {
            ensure!(
                previous_call_id != next_call_id && call == Some(next_call_id.as_str()),
                "invalid retry ID"
            );
        }
        for (key, value) in serde_json::to_value(data)?.as_object().unwrap() {
            ensure!(p.payload.get(key).is_none(), "metadata collision");
            p.payload[key] = value.clone();
        }
        self.event(q, data.kind(), call, &p).await
    }

    pub async fn child(&self, trigger: Uuid, mut s: Start) -> Result<Self> {
        s.parent = Some((self.id, trigger));
        self.block.start(&s).await
    }
    pub async fn event(
        &self,
        q: Uuid,
        k: Event,
        call: Option<&str>,
        p: &RawPayload,
    ) -> Result<Uuid> {
        self.block
            .conversation
            .db
            .event(self.id, q, k, call, p)
            .await
    }
    pub async fn seal(&self, q: Uuid, outcome: Outcome, p: &RawPayload) -> Result<Uuid> {
        self.block
            .conversation
            .db
            .seal(self.id, q, outcome, p)
            .await
    }
}
#[test]
fn credentials_excluded() {
    let p = capture(
        b"",
        &[
            ("Authorization", "secret"),
            ("Set-Cookie", "secret"),
            ("X-Api-Key", "secret"),
        ],
        1,
    )
    .unwrap();
    assert!(!p.payload.to_string().contains("secret"));
    assert_eq!(p.raw, RawBytes::Empty);
    assert!(capture(b"abc", &[], 2).is_err());
}

/// A local selection over the inherited history. Rewinding this view never
/// changes the destination of a write; continuing from a boundary needs a fork.
pub struct HistoryView {
    selected: Uuid,
    history: Vec<Value>,
    visible: usize,
}
impl HistoryView {
    pub async fn open(conversation: &Conversation) -> Result<Self> {
        let history = conversation.history().await?;
        Ok(Self {
            selected: conversation.id,
            visible: history.len(),
            history,
        })
    }
    pub async fn switch(&mut self, conversation: &Conversation) -> Result<()> {
        *self = Self::open(conversation).await?;
        Ok(())
    }
    pub fn selected(&self) -> Uuid {
        self.selected
    }
    pub fn events(&self) -> &[Value] {
        &self.history[..self.visible]
    }
    pub fn rewind(&mut self, boundary: Uuid) -> Result<()> {
        let key = boundary.to_string();
        self.visible = self
            .history
            .iter()
            .position(|e| e["id"] == key && e["event_type"] == "CONVERSATION_BLOCK_ENDED")
            .ok_or(TraceError::StaleBlock)?
            + 1;
        Ok(())
    }
    pub fn restore(&mut self) {
        self.visible = self.history.len();
    }
}
