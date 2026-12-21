use agenttrace_core::{BundleV1, TraceError};
use agenttrace_pg::{
    Queue, Task,
    bundle::{Seal, build},
};
use agenttrace_worm::{PutOutcome, Retention, WormStore};
use anyhow::{Result, ensure};
use chrono::{Duration, Utc};
use sqlx::postgres::PgListener;
use std::time::Duration as Wait;

pub struct Archiver<'a> {
    pub queue: Queue,
    pub store: &'a dyn WormStore,
    pub retain_days: i64,
    pub mode: String,
}
impl Archiver<'_> {
    async fn upload(&self, t: &Task) -> Result<()> {
        let seal: Seal = sqlx::query_as(
            "SELECT * FROM agenttrace.seals WHERE entity_type=$1 AND seal_event_id=$2",
        )
        .bind(&t.entity_type)
        .bind(t.seal_event_id)
        .fetch_one(&self.queue.pool)
        .await?;
        ensure!(seal.object_key == t.object_key, TraceError::WormConflict);
        let key = &seal.object_key;
        let bundle = {
            let mut db = self.queue.pool.acquire().await?;
            build(&mut db, &seal).await?
        };
        let bytes = BundleV1::new(bundle)?.encode()?;
        let minimum = seal.recorded_at + Duration::days(self.retain_days);
        let policy = Retention {
            mode: self.mode.clone(),
            until: Utc::now() + Duration::days(self.retain_days) + Duration::seconds(1),
        };
        let list = || async {
            Ok::<_, anyhow::Error>(
                self.store
                    .list_versions(key)
                    .await?
                    .into_iter()
                    .filter(|v| v.key == *key)
                    .collect::<Vec<_>>(),
            )
        };
        let mut versions = list().await?;
        let mut created = None;
        if versions.is_empty() {
            if let PutOutcome::Created {
                version_id: id,
                content_length,
                ..
            } = self.store.put_if_absent(key, bytes.clone(), policy).await?
            {
                ensure!(content_length == bytes.len(), TraceError::WormConflict);
                created = Some(id);
            }
            versions = list().await?;
        }
        ensure!(
            versions.len() == 1 && !versions[0].deleted,
            TraceError::WormConflict
        );
        let id = &versions[0].id;
        ensure!(
            id != "null" && !id.is_empty() && created.as_ref().is_none_or(|v| v == id),
            TraceError::WormConflict
        );
        let retention = self
            .store
            .get_retention(key, id)
            .await?
            .ok_or(TraceError::WormConflict)?;
        ensure!(
            retention.mode == self.mode
                && retention.until >= minimum
                && retention.until > Utc::now(),
            TraceError::WormConflict
        );
        ensure!(
            self.store.get_version(key, id).await? == bytes,
            TraceError::WormConflict
        );
        self.queue
            .receipt(
                t,
                self.store.bucket(),
                id,
                bytes.len() as i64,
                &retention.mode,
                retention.until,
            )
            .await?;
        Ok(())
    }
    pub async fn once(&self) -> Result<bool> {
        ensure!(
            (1..=36500).contains(&self.retain_days)
                && matches!(self.mode.as_str(), "COMPLIANCE" | "GOVERNANCE"),
            "invalid retention"
        );
        let Some(t) = self.queue.claim(1, 120).await?.pop() else {
            return Ok(false);
        };
        if let Err(e) = self.upload(&t).await {
            let (state, code) = match e.downcast_ref::<TraceError>() {
                Some(TraceError::WormConflict) => ("CONFLICT", "WORM_CONFLICT"),
                Some(TraceError::WaitingDeps) => ("WAITING_DEPS", "DEPENDENCY"),
                _ => ("FAILED", "ARCHIVE_ERROR"),
            };
            if state != "WAITING_DEPS" {
                tracing::error!(task=%t.id,code,"archive failed");
            }
            self.queue
                .fail(
                    &t,
                    state,
                    Utc::now() + Duration::seconds(1 << t.attempt_count.min(9)),
                    code,
                )
                .await?;
        }
        Ok(true)
    }
    pub async fn run(&self, alert_seconds: i64) -> Result<()> {
        ensure!(alert_seconds > 0, "invalid alert threshold");
        let mut listener = PgListener::connect_with(&self.queue.pool).await?;
        listener.listen("agenttrace_archive_outbox").await?;
        let mut sweep = tokio::time::interval(Wait::from_secs(60));
        loop {
            tokio::select! {
            _=sweep.tick()=>{
                self.queue.rebuild(1000).await?;
                for (kind,pending,age) in sqlx::query_as::<_,(String,i64,i64)>(
                    "SELECT entity_type,pending,oldest_seconds FROM agenttrace.archive_health WHERE oldest_seconds >= $1"
                ).bind(alert_seconds).fetch_all(&self.queue.pool).await?{
                    tracing::error!(kind,pending,age,"archive overdue");
                }
            },
            notification=listener.recv()=>{notification?;},
            _=tokio::time::sleep(Wait::from_secs(2))=>{}
            }
            for _ in 0..100 {
                if !self.once().await? {
                    break;
                }
            }
        }
    }
}
