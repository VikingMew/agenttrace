use agenttrace_core::*;
use anyhow::Result;
use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{PgPool, postgres::PgPoolOptions};
use uuid::Uuid;

pub async fn connect(url: &str) -> Result<PgPool> {
    Ok(PgPoolOptions::new()
        .after_connect(|c, _| {
            Box::pin(async move {
                sqlx::query("SET TIME ZONE 'UTC'").execute(c).await?;
                Ok(())
            })
        })
        .connect(url)
        .await?)
}
pub async fn migrate(pool: &PgPool) -> Result<()> {
    sqlx::migrate!("../../migrations").run(pool).await?;
    Ok(())
}
#[derive(Clone)]
pub struct Client {
    pub pool: PgPool,
    pub actor: Actor,
}
macro_rules! write {
 ($self:ident,$req:expr,$entity:expr,$sql:literal,$($arg:expr),+) => {{
 let mut retries=0;
 loop{
 let result:sqlx::Result<Uuid>=async{
 let mut tx=$self.pool.begin().await?;
 sqlx::query("SELECT set_config('application_name','at:'||$1::uuid::text,true),
 set_config('agenttrace.actor_id',$2::uuid::text,true),set_config('agenttrace.request_id',$1::uuid::text,true),
 set_config('agenttrace.trace_entity_id',$3::uuid::text,true)")
 .bind($req).bind($self.actor.id).bind($entity).execute(&mut *tx).await?;
 let id=sqlx::query_scalar::<_,Uuid>($sql)$(.bind($arg))+.fetch_one(&mut *tx).await?;
 tx.commit().await?;
 Ok(id)
 }.await;
 match result{
 Ok(id)=>break Ok(id),
 Err(err)=>match err.as_database_error().and_then(|e|e.code()).as_deref(){
 Some("40001"|"40P01") if retries<3=>{retries+=1;tokio::time::sleep(std::time::Duration::from_millis(10<<retries)).await;},
 Some("40001"|"40P01")=>break Err(TraceError::ConcurrencyRetryable.into()),
 Some("AT001")=>break Err(TraceError::IdempotencyConflict.into()),
 Some("AT002")=>break Err(TraceError::SealedChainError.into()),
 Some("AT003")=>break Err(TraceError::StaleBlock.into()),
 _=>break Err(err.into())
 }
 }
 }
 }}
}
#[derive(Clone)]
pub struct Start {
    pub link: Uuid,
    pub start: Uuid,
    pub meta: AgentMeta,
    pub parent: Option<(Uuid, Uuid)>,
    pub link_payload: Value,
    pub first: RawPayload,
}
impl Client {
    pub async fn root(&self, c: Uuid, redo: Option<Uuid>) -> Result<Uuid> {
        write!(
            self,
            c,
            c,
            "SELECT agenttrace.create_root_conversation($1,$2,$3,$4)",
            c,
            self.actor.id,
            self.actor.kind,
            redo
        )
    }
    pub async fn fork(&self, c: Uuid, parent: Uuid, boundary: Uuid) -> Result<Uuid> {
        write!(
            self,
            c,
            c,
            "SELECT agenttrace.fork_conversation($1,$2,$3,$4,$5)",
            c,
            parent,
            boundary,
            self.actor.id,
            self.actor.kind
        )
    }
    pub async fn conversation_event(
        &self,
        c: Uuid,
        q: Uuid,
        k: &str,
        p: &RawPayload,
        i: Option<Uuid>,
    ) -> Result<Uuid> {
        p.validate()?;
        write!(
            self,
            q,
            c,
            "SELECT agenttrace.append_conversation_event($1,$2,$3,$4,$5,$6,$7,$8)",
            c,
            q,
            k,
            self.actor.id,
            self.actor.kind,
            &p.payload,
            p.raw.bytes(),
            i
        )
    }
    pub async fn start(&self, c: Uuid, i: Uuid, s: &Start) -> Result<Uuid> {
        s.first.validate()?;
        let meta = serde_json::to_value(&s.meta)?;
        write!(
            self,
            s.link,
            c,
            "SELECT agenttrace.start_agent_run($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12)",
            c,
            s.link,
            s.start,
            &meta,
            s.parent.map(|v| v.0),
            s.parent.map(|v| v.1),
            &s.link_payload,
            &s.first.payload,
            s.first.raw.bytes(),
            i,
            self.actor.id,
            self.actor.kind
        )
    }
    pub async fn event(
        &self,
        r: Uuid,
        q: Uuid,
        k: Event,
        call: Option<&str>,
        p: &RawPayload,
    ) -> Result<Uuid> {
        p.validate()?;
        let event = serde_json::to_value(k)?;
        write!(
            self,
            q,
            r,
            "SELECT agenttrace.append_agent_event($1,$2,$3,$4,$5,$6,$7,$8)",
            r,
            q,
            event.as_str(),
            call,
            &p.payload,
            p.raw.bytes(),
            self.actor.id,
            self.actor.kind
        )
    }
    pub async fn seal(&self, r: Uuid, q: Uuid, outcome: Outcome, p: &RawPayload) -> Result<Uuid> {
        p.validate()?;
        let outcome = serde_json::to_value(outcome)?;
        write!(
            self,
            q,
            r,
            "SELECT agenttrace.seal_agent_run($1,$2,$3,$4,$5,$6,$7)",
            r,
            q,
            outcome.as_str(),
            &p.payload,
            p.raw.bytes(),
            self.actor.id,
            self.actor.kind
        )
    }
    pub async fn end(&self, c: Uuid, i: Uuid, q: Uuid, p: &Value) -> Result<Uuid> {
        write!(
            self,
            q,
            c,
            "SELECT agenttrace.end_conversation_block($1,$2,$3,$4,$5,$6)",
            c,
            q,
            self.actor.id,
            self.actor.kind,
            p,
            i
        )
    }
    pub async fn recover(
        &self,
        c: Uuid,
        i: Uuid,
        q: Uuid,
        eq: Uuid,
        reason: &str,
        outcome: Outcome,
    ) -> Result<Uuid> {
        let outcome = serde_json::to_value(outcome)?;
        write!(
            self,
            q,
            c,
            "SELECT agenttrace.recover_conversation_block($1,$2,$3,$4,$5,$6,$7,$8)",
            c,
            i,
            q,
            eq,
            self.actor.id,
            self.actor.kind,
            reason,
            outcome.as_str()
        )
    }
    pub async fn close(&self, c: Uuid, q: Uuid, p: &Value) -> Result<Uuid> {
        write!(
            self,
            q,
            c,
            "SELECT agenttrace.close_conversation($1,$2,$3,$4,$5)",
            c,
            q,
            self.actor.id,
            self.actor.kind,
            p
        )
    }
    pub async fn history(&self, c: Uuid) -> Result<Vec<Value>> {
        Ok(sqlx::query_scalar("WITH RECURSIVE path(id,cut,depth) AS (
 SELECT $1::uuid,NULL::bigint,0 UNION ALL
 SELECT h.parent_conversation_id,e.seq_no,p.depth+1 FROM path p JOIN agenttrace.conversations h ON h.id=p.id
 JOIN agenttrace.conversation_events e ON e.id=h.fork_after_event_id)
 SELECT to_jsonb(e) FROM path p JOIN agenttrace.conversation_events e ON e.conversation_id=p.id
 WHERE p.cut IS NULL OR e.seq_no<=p.cut ORDER BY depth DESC,seq_no").bind(c).fetch_all(&self.pool).await?)
    }
}

#[derive(Debug, sqlx::FromRow)]
pub struct Task {
    pub id: Uuid,
    pub entity_type: String,
    pub conversation_id: Uuid,
    pub agent_run_id: Option<Uuid>,
    pub seal_event_id: Uuid,
    pub object_key: String,
    pub attempt_count: i32,
}
pub struct Queue {
    pub pool: PgPool,
    pub worker: String,
}
impl Queue {
    pub async fn rebuild(&self, n: i32) -> Result<i64> {
        Ok(
            sqlx::query_scalar("SELECT agenttrace.rebuild_archive_tasks($1)")
                .bind(n)
                .fetch_one(&self.pool)
                .await?,
        )
    }
    pub async fn claim(&self, n: i32, seconds: i32) -> Result<Vec<Task>> {
        Ok(
            sqlx::query_as("SELECT * FROM agenttrace.claim_archive_tasks($1,$2,$3)")
                .bind(&self.worker)
                .bind(n)
                .bind(seconds)
                .fetch_all(&self.pool)
                .await?,
        )
    }
    pub async fn fail(&self, t: &Task, state: &str, when: DateTime<Utc>, code: &str) -> Result<()> {
        sqlx::query("SELECT agenttrace.mark_archive_task_retry_or_conflict($1,$2,$3,$4,$5,$6)")
            .bind(t.id)
            .bind(&self.worker)
            .bind(t.attempt_count)
            .bind(state)
            .bind(when)
            .bind(code)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
    pub async fn receipt(
        &self,
        t: &Task,
        bucket: &str,
        v: &str,
        size: i64,
        mode: &str,
        until: DateTime<Utc>,
    ) -> Result<Uuid> {
        Ok(sqlx::query_scalar(
            "SELECT agenttrace.record_archive_receipt($1,$2,$3,$4,$5,$6,NULL,$7,$8)",
        )
        .bind(t.id)
        .bind(&self.worker)
        .bind(t.attempt_count)
        .bind(bucket)
        .bind(v)
        .bind(size)
        .bind(mode)
        .bind(until)
        .fetch_one(&self.pool)
        .await?)
    }
}
pub mod bundle;
