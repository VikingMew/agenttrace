use super::*;
use agenttrace_archiver::Archiver;
use agenttrace_pg::{Queue, migrate};
use agenttrace_sdk::*;
use agenttrace_worm::{Retention, memory::Memory};
use uuid::Uuid as Id;
fn id() -> Id {
    Id::new_v4()
}

#[tokio::test]
#[ignore = "requires empty disposable PostgreSQL database with test superuser"]
async fn integrity() -> Result<()> {
    let pool = connect(&std::env::var("DATABASE_URL")?).await?;
    let name: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(&pool)
        .await?;
    assert!(name.starts_with("agenttrace_test_"));
    migrate(&pool).await?;
    let store = Memory::default();
    let worker = Archiver {
        queue: Queue {
            pool: pool.clone(),
            worker: "a".into(),
        },
        store: &store,
        mode: "COMPLIANCE".into(),
        retain_days: 1,
    };
    let c = Conversation::create(
        Client {
            pool: pool.clone(),
            actor: Actor {
                id: id(),
                kind: "user",
            },
        },
        id(),
        None,
    )
    .await?;
    let p = capture(b"raw <script>bad()</script>", &[], 100)?;
    let block = c.input(id(), &p).await?;
    let r = block
        .start(&Start {
            link: id(),
            start: id(),
            meta: AgentMeta {
                agent_name: "local".into(),
                agent_version: "1".into(),
                model_name: "mock".into(),
                model_provider: "p".into(),
                config_snapshot: json!({}),
                model_params: json!({}),
            },
            parent: None,
            link_payload: json!({}),
            first: p.clone(),
        })
        .await?;
    for event in [Event::ToolCall, Event::ToolResult, Event::ModelSwitch] {
        r.event(id(), event, Some("1"), &p).await?;
    }
    assert_eq!(
        verify(&pool, &store, Scope::Global).await?.report.verdict,
        Verdict::Unverifiable
    );
    r.seal(id(), Outcome::Completed, &p).await?;
    block.end(id()).await?;
    c.close(id()).await?;
    assert_eq!(
        verify(&pool, &store, Scope::Global).await?.report.verdict,
        Verdict::Unverifiable
    );
    // Rebuild after task loss, then simulate crash after successful PUT.
    sqlx::query("DELETE FROM agenttrace.archive_outbox")
        .execute(&pool)
        .await?;
    assert_eq!(worker.queue.rebuild(10).await?, 3);
    assert_eq!(worker.queue.rebuild(10).await?, 0);
    let mut db = pool.acquire().await?;
    let seal = bundle::seals(&mut db).await?.remove(0);
    let bytes = canonical(bundle::build(&mut db, &seal).await?)?;
    let policy = Retention {
        mode: "COMPLIANCE".into(),
        until: Utc::now() + chrono::Duration::days(2),
    };
    store
        .put_if_absent(&seal.object_key, bytes, policy.clone())
        .await?;
    while worker.once().await? {}
    assert_eq!(store.list_versions("").await?.len(), 3);
    for scope in [
        Scope::Run(r.id),
        Scope::Root(c.id),
        Scope::Conversation(c.id),
        Scope::Global,
    ] {
        let report = verify(&pool, &store, scope).await?.report;
        assert_eq!(report.verdict, Verdict::Verified, "{report:?}");
    }
    // Each privileged fault uses a rollback-only transaction in the isolated test DB.
    for (fault, code) in [
        (
            "UPDATE agent_runs SET trigger_event_id=gen_random_uuid(),parent_agent_run_id=gen_random_uuid()",
            "BROKEN_FORK_OR_PARENT_REF",
        ),
        (
            "ALTER TABLE agent_events DROP CONSTRAINT chk_agent_step1_started,DROP CONSTRAINT chk_agent_sealed_payload;DELETE FROM agent_events WHERE step_no=1;UPDATE agent_events SET step_no=step_no+10;UPDATE agent_events SET step_no=step_no-11",
            "UNEXPECTED_HEAD_OR_TAIL",
        ),
        (
            "ALTER TABLE agent_events DROP CONSTRAINT chk_agent_step1_started;UPDATE agent_events SET step_no=step_no+10 WHERE step_no<5;INSERT INTO agent_events SELECT gen_random_uuid(),agent_run_id,actor_id,actor_type,1,gen_random_uuid(),'AGENT_STARTED',NULL,'{}',NULL,now() FROM agent_events LIMIT 1",
            "CONTENT_MISMATCH",
        ),
        (
            "UPDATE agent_events SET step_no=9 WHERE step_no=3;INSERT INTO agent_events SELECT gen_random_uuid(),agent_run_id,actor_id,actor_type,3,gen_random_uuid(),'ERROR',NULL,'{}',NULL,now() FROM agent_events LIMIT 1",
            "CONTENT_MISMATCH",
        ),
        (
            "DELETE FROM agent_events WHERE step_no=1",
            "UNEXPECTED_HEAD_OR_TAIL",
        ),
        (
            "DELETE FROM agent_events WHERE step_no=3",
            "SEQUENCE_GAP_OR_DUPLICATE",
        ),
        (
            "UPDATE agent_events SET raw='x' WHERE step_no=2",
            "CONTENT_MISMATCH",
        ),
        (
            "UPDATE agent_events SET payload='{\"parts\":[{\"offset\":0,\"length\":999}]}' WHERE step_no=2",
            "RAW_PARTS_OUT_OF_BOUNDS",
        ),
        (
            "UPDATE agent_events SET recorded_at=now() WHERE step_no=2",
            "CONTENT_MISMATCH",
        ),
        (
            "UPDATE agent_events SET step_no=10 WHERE step_no=2;UPDATE agent_events SET step_no=2 WHERE step_no=3;UPDATE agent_events SET step_no=3 WHERE step_no=10",
            "CONTENT_MISMATCH",
        ),
        (
            "DELETE FROM agent_events WHERE step_no=5",
            "ORPHAN_WORM_OBJECT",
        ),
        (
            "INSERT INTO agent_events SELECT gen_random_uuid(),agent_run_id,actor_id,actor_type,6,gen_random_uuid(),'ERROR',NULL,'{}',NULL,now() FROM agent_events LIMIT 1",
            "UNEXPECTED_HEAD_OR_TAIL",
        ),
        ("DELETE FROM agent_runs", "ORPHAN_WORM_OBJECT"),
        (
            "DELETE FROM conversations;DELETE FROM conversation_events;DELETE FROM agent_runs;DELETE FROM agent_events;DELETE FROM archive_receipts",
            "ORPHAN_WORM_OBJECT",
        ),
        (
            "UPDATE archive_receipts SET worm_version_id='lost' WHERE entity_type='agent_run'",
            "LOWER_LAYER_VERSION_MISMATCH",
        ),
        (
            "UPDATE archive_receipts SET worm_version_id='lost' WHERE entity_type='agent_run'",
            "MISSING_WORM_VERSION",
        ),
    ] {
        let mut tx = pool.begin().await?;
        sqlx::raw_sql("SET LOCAL session_replication_role=replica; SET LOCAL search_path=agenttrace,pg_catalog").execute(&mut *tx).await?;
        sqlx::raw_sql(fault).execute(&mut *tx).await?;
        let a = inspect(&mut tx, &store, Scope::Global).await?;
        assert_eq!(a.report.verdict, Verdict::Mismatch, "{fault}");
        assert!(
            a.report.findings.iter().any(|v| v.code == code),
            "{fault}: {:?}",
            a.report
        );
        tx.rollback().await?;
    }
    let mut lease = pool.begin().await?;
    sqlx::raw_sql("SET LOCAL search_path=agenttrace,pg_catalog;UPDATE archive_outbox SET state='FAILED',lease_owner='old',lease_until=now()-interval '1 second'").execute(&mut *lease).await?;
    let reclaimed: i64 =
        sqlx::query_scalar("SELECT count(*) FROM claim_archive_tasks('new',10,30)")
            .fetch_one(&mut *lease)
            .await?;
    assert_eq!(reclaimed, 3);
    lease.rollback().await?;
    let mut other = store.0.lock().unwrap()[0].clone();
    other.0.id = "another".into();
    store.0.lock().unwrap().push(other);
    assert!(
        verify(&pool, &store, Scope::Global)
            .await?
            .report
            .findings
            .iter()
            .any(|v| v.code == "MULTIPLE_WORM_VERSIONS")
    );
    store.0.lock().unwrap().pop();
    store.0.lock().unwrap()[0].2.until = Utc::now();
    assert!(
        verify(&pool, &store, Scope::Global)
            .await?
            .report
            .findings
            .iter()
            .any(|v| v.code == "RETENTION_POLICY_VIOLATION")
    );
    let c2 = Conversation::create(c.db.clone(), id(), None).await?;
    c2.close(id()).await?;
    let key: String =
        sqlx::query_scalar("SELECT object_key FROM agenttrace.seals WHERE conversation_id=$1")
            .bind(c2.id)
            .fetch_one(&pool)
            .await?;
    store.put_if_absent(&key, vec![1], policy).await?;
    assert!(worker.once().await?);
    let state: String =
        sqlx::query_scalar("SELECT state FROM agenttrace.archive_outbox WHERE object_key=$1")
            .bind(key)
            .fetch_one(&pool)
            .await?;
    assert_eq!(state, "CONFLICT");
    assert_eq!(worker.queue.rebuild(10).await?, 0);
    assert!(!worker.once().await?);
    sqlx::query("DELETE FROM agenttrace.archive_outbox WHERE state='ARCHIVED'")
        .execute(&pool)
        .await?;
    assert_eq!(worker.queue.rebuild(10).await?, 0);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM agenttrace.archive_receipts")
            .fetch_one(&pool)
            .await?,
        3
    );
    Ok(())
}
