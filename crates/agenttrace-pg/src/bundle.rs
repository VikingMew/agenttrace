// Only sealed facts and fixed child references belong in a Bundle.
use agenttrace_core::{RawBytes, TraceError};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};
use sqlx::{FromRow, PgConnection};
use uuid::Uuid;

#[derive(FromRow, Debug)]
pub struct Seal {
    pub entity_type: String,
    pub conversation_id: Uuid,
    pub agent_run_id: Option<Uuid>,
    pub seal_event_id: Uuid,
    pub object_key: String,
    pub recorded_at: DateTime<Utc>,
}
pub async fn seals(db: &mut PgConnection) -> Result<Vec<Seal>> {
    Ok(
        sqlx::query_as("SELECT * FROM agenttrace.seals ORDER BY recorded_at,seal_event_id")
            .fetch_all(db)
            .await?,
    )
}
fn timestamp(v: &mut Value, k: &str) -> Result<()> {
    let dt = DateTime::parse_from_rfc3339(v[k].as_str().context("missing timestamp")?)?;
    v[k] = json!(
        dt.with_timezone(&Utc)
            .to_rfc3339_opts(SecondsFormat::Micros, true)
    );
    Ok(())
}
fn event((mut v, raw): (Value, Option<Vec<u8>>)) -> Result<Value> {
    timestamp(&mut v, "recorded_at")?;
    v.as_object_mut()
        .context("event")?
        .extend(RawBytes::from(raw).encode().as_object().unwrap().clone());
    Ok(v)
}
async fn refs(db: &mut PgConnection, id: Uuid, sql: &str) -> Result<Vec<Value>> {
    let rows: Vec<Value> = sqlx::query_scalar(sql).bind(id).fetch_all(db).await?;
    if rows.iter().any(|r| r["worm_version_id"].is_null()) {
        return Err(TraceError::WaitingDeps.into());
    }
    Ok(rows)
}
pub async fn build(db: &mut PgConnection, s: &Seal) -> Result<Value> {
    let mut bundle = json!({"bundle_version":1,"entity_type":s.entity_type});
    if let Some(run) = s.agent_run_id {
        let mut head: Value =
            sqlx::query_scalar("SELECT to_jsonb(h) FROM agenttrace.agent_runs h WHERE id=$1")
                .bind(run)
                .fetch_one(&mut *db)
                .await?;
        timestamp(&mut head, "started_at")?;
        bundle["agent_run"] = head;
        let events=sqlx::query_as("SELECT to_jsonb(e)-'raw'-'agent_run_id',raw FROM agenttrace.agent_events e WHERE agent_run_id=$1 ORDER BY step_no")
 .bind(run).fetch_all(&mut *db).await?.into_iter().map(event).collect::<Result<Vec<_>>>()?;
        let seal = events
            .iter()
            .find(|v| v["id"] == s.seal_event_id.to_string())
            .context("missing seal")?;
        bundle["seal_summary"] = json!({"seal_event_id":s.seal_event_id,"first_step_no":seal["payload"]["first_step_no"],"last_step_no":seal["payload"]["last_step_no"],"total_steps":seal["payload"]["total_steps"],"outcome":seal["payload"]["outcome"]});
        bundle["events"] = Value::Array(events);
    } else {
        let mut head: Value =
            sqlx::query_scalar("SELECT to_jsonb(h) FROM agenttrace.conversations h WHERE id=$1")
                .bind(s.conversation_id)
                .fetch_one(&mut *db)
                .await?;
        timestamp(&mut head, "created_at")?;
        if s.entity_type == "conversation" {
            bundle["conversation"] = head;
            bundle["close_event"]=event(sqlx::query_as("SELECT to_jsonb(e)-'raw'-'conversation_id',raw FROM agenttrace.conversation_events e WHERE id=$1").bind(s.seal_event_id).fetch_one(&mut *db).await?)?;
            bundle["block_refs"]=Value::Array(refs(db,s.conversation_id,"SELECT jsonb_build_object('first_seq_no',e.payload->'first_seq_no','last_seq_no',e.seq_no,'seal_event_id',e.id,
 'worm_bucket',a.worm_bucket,'object_key',a.object_key,'worm_version_id',a.worm_version_id)
 FROM agenttrace.conversation_events e LEFT JOIN agenttrace.archive_receipts a ON a.entity_type='conversation_block' AND a.seal_event_id=e.id
 WHERE e.conversation_id=$1 AND e.event_type='CONVERSATION_BLOCK_ENDED' ORDER BY e.seq_no").await?);
        } else {
            for k in ["created_by", "actor_type", "created_at"] {
                head.as_object_mut().unwrap().remove(k);
            }
            bundle["conversation_ref"] = head;
            let events=sqlx::query_as("SELECT to_jsonb(e)-'raw'-'conversation_id',e.raw FROM agenttrace.conversation_events e JOIN agenttrace.conversation_events s ON e.conversation_id=s.conversation_id
 WHERE s.id=$1 AND e.seq_no BETWEEN (s.payload->>'first_seq_no')::bigint AND s.seq_no ORDER BY e.seq_no")
 .bind(s.seal_event_id).fetch_all(&mut *db).await?.into_iter().map(event).collect::<Result<Vec<_>>>()?;
            let end = events.last().context("missing block")?;
            let p = &end["payload"];
            bundle["seal_summary"] = json!({"seal_event_id":s.seal_event_id,"first_seq_no":p["first_seq_no"],"last_seq_no":p["last_seq_no"],"event_count":events.len(),"agent_count":p["agent_count"],"last_agent_run_id":p["last_agent_run_id"]});
            let runs=refs(db,s.seal_event_id,"SELECT jsonb_build_object('mount_seq_no',e.seq_no,'agent_run_id',e.agent_run_id,'worm_bucket',a.worm_bucket,'object_key',a.object_key,'worm_version_id',a.worm_version_id)
 FROM agenttrace.conversation_events e JOIN agenttrace.conversation_events s ON s.conversation_id=e.conversation_id
 LEFT JOIN agenttrace.archive_receipts a ON a.entity_type='agent_run' AND a.agent_run_id=e.agent_run_id
 WHERE s.id=$1 AND e.seq_no BETWEEN (s.payload->>'first_seq_no')::bigint AND s.seq_no AND e.event_type='AGENT_RUN_LINKED' ORDER BY e.seq_no").await?;
            ensure!(
                runs.len()
                    == events
                        .iter()
                        .filter(|v| v["event_type"] == "AGENT_RUN_LINKED")
                        .count(),
                "duplicate references"
            );
            bundle["agent_run_refs"] = Value::Array(runs);
            bundle["events"] = Value::Array(events);
        }
    }
    Ok(bundle)
}
