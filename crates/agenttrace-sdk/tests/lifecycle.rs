use agenttrace_sdk::*;
use anyhow::Result;
use serde_json::json;
use uuid::Uuid;
fn id() -> Uuid {
    Uuid::new_v4()
}
#[tokio::test]
#[ignore = "requires a migrated test database"]
async fn lifecycle() -> Result<()> {
    let pool = connect(&std::env::var("DATABASE_URL")?).await?;
    // A pooled connection must discard identity tags on both commit and rollback.
    let mut single = pool.acquire().await?;
    for action in ["COMMIT", "ROLLBACK"] {
        sqlx::query("BEGIN").execute(&mut *single).await?;
        let tag = format!("at:{}", id());
        sqlx::query("SELECT set_config('application_name',$1,true),set_config('agenttrace.actor_id',$2,true)").bind(&tag).bind(id().to_string()).execute(&mut *single).await?;
        sqlx::query(action).execute(&mut *single).await?;
        let (app, actor): (String, String) = sqlx::query_as(
            "SELECT current_setting('application_name'),current_setting('agenttrace.actor_id')",
        )
        .fetch_one(&mut *single)
        .await?;
        assert_ne!(app, tag);
        assert!(actor.is_empty());
    }
    drop(single);
    let db = Client {
        pool: pool.clone(),
        actor: Actor {
            id: id(),
            kind: "agent",
        },
    };
    let c = Conversation::create(db, id(), None).await?;
    let input = capture(b"raw-audit-canary", &[], 256)?;
    let first_request = id();
    let block = c.input(first_request, &input).await?;
    let wrong = capture(b"raw-audit-canary-conflict", &[], 128)?;
    assert!(matches!(
        c.input(first_request, &wrong)
            .await
            .err()
            .unwrap()
            .downcast_ref(),
        Some(TraceError::IdempotencyConflict)
    ));
    let mut body = Vec::with_capacity(256 * 1024);
    while body.len() < 256 * 1024 {
        body.extend_from_slice(id().as_bytes());
    }
    body[..16].copy_from_slice(b"raw-audit-canary");
    let large = capture(&body, &[], body.len())?;
    let large_request = id();
    let intervention = block.intervene(large_request, &large).await?;
    let stored: Vec<u8> =
        sqlx::query_scalar("SELECT raw FROM agenttrace.conversation_events WHERE id=$1")
            .bind(intervention)
            .fetch_one(&pool)
            .await?;
    assert_eq!(stored, body);
    body[300] = body[300].wrapping_add(1);
    assert!(matches!(
        block
            .intervene(large_request, &capture(&body, &[], body.len())?)
            .await
            .unwrap_err()
            .downcast_ref(),
        Some(TraceError::IdempotencyConflict)
    ));
    let start = Start {
        link: id(),
        start: id(),
        meta: AgentMeta {
            agent_name: "tool".into(),
            agent_version: "1".into(),
            model_provider: "local".into(),
            model_name: "m".into(),
            model_params: json!({}),
            config_snapshot: json!({}),
        },
        parent: None,
        link_payload: json!({}),
        first: input.clone(),
    };
    let r = block.start(&start).await?;
    assert_eq!(block.start(&start).await?.id, r.id);
    let attempts = [
        (
            "first",
            EventData::ToolCall {
                tool_name: "tool".into(),
                arguments: json!({}),
            },
        ),
        (
            "first",
            EventData::Error {
                code: "TIMEOUT".into(),
                reason: "timeout".into(),
            },
        ),
        (
            "second",
            EventData::Retry {
                previous_call_id: "first".into(),
                next_call_id: "second".into(),
                reason: "timeout".into(),
            },
        ),
        (
            "second",
            EventData::ToolCall {
                tool_name: "tool".into(),
                arguments: json!({}),
            },
        ),
        (
            "second",
            EventData::ToolResult {
                tool_name: "tool".into(),
                output: json!({}),
                exit_status: 0,
                elapsed_ms: 4,
            },
        ),
        (
            "second",
            EventData::ModelSwitch {
                previous_model: "m".into(),
                next_model: "other".into(),
                reason: "retry".into(),
            },
        ),
    ];
    for (call, event) in attempts {
        r.record(id(), Some(call), &event, &input).await?;
    }
    let mut jobs = tokio::task::JoinSet::new();
    for _ in 0..40 {
        let r = r.clone();
        let p = input.clone();
        jobs.spawn(async move { r.event(id(), Event::LlmCall, None, &p).await });
    }
    while let Some(job) = jobs.join_next().await {
        job??;
    }
    let (seal, late, early) = tokio::join!(
        r.seal(id(), Outcome::Failed, &input),
        r.event(id(), Event::Error, None, &input),
        block.end(id())
    );
    seal?;
    if let Err(e) = late {
        assert!(matches!(
            e.downcast_ref(),
            Some(TraceError::SealedChainError)
        ))
    }
    let boundary = match early {
        Ok(b) => b,
        Err(e) => {
            assert_eq!(
                e.downcast_ref::<sqlx::Error>()
                    .unwrap()
                    .as_database_error()
                    .unwrap()
                    .code()
                    .unwrap(),
                "AT004"
            );
            block.end(id()).await?
        }
    };
    let (max,count,tail):(i64,i64,i64)=sqlx::query_as("SELECT max(step_no),count(*),max(step_no) FILTER(WHERE event_type='AGENT_SEALED') FROM agenttrace.agent_events WHERE agent_run_id=$1").bind(r.id).fetch_one(&pool).await?;
    assert_eq!((max, count), (tail, tail));
    assert!(count >= 47);
    assert_eq!(r.id, block.start(&start).await?.id);
    let history = c.history().await?;
    // Holding the parent's writer lock must not block a new FK reference to that parent.
    let mut other = pool.begin().await?;
    sqlx::query(
        "SELECT agenttrace.append_conversation_event($1,$2,'USER_INPUT',$3,'user','{}','',NULL)",
    )
    .bind(c.id)
    .bind(id())
    .bind(id())
    .execute(&mut *other)
    .await?;
    let sibling =
        tokio::time::timeout(std::time::Duration::from_secs(3), c.fork(id(), boundary)).await??;
    other.rollback().await?;
    sibling.close(id()).await?;
    let next = c.input(id(), &input).await?;
    let retry = next
        .start(&Start {
            link: id(),
            start: id(),
            ..start.clone()
        })
        .await?;
    let trigger = retry
        .event(id(), Event::ToolCall, Some("delegate"), &input)
        .await?;
    let child = retry
        .child(
            trigger,
            Start {
                link: id(),
                start: id(),
                ..start.clone()
            },
        )
        .await?;
    child
        .event(id(), Event::Error, Some("delegate"), &input)
        .await?;
    next.intervene(id(), &input).await?;
    next.recover(id(), id(), "cancel", Outcome::Cancelled)
        .await?;
    // Switching the local selection or inspecting a prior boundary never appends.
    let original = c.history().await?;
    let mut view = HistoryView::open(&c).await?;
    view.rewind(boundary)?;
    assert_eq!(view.events(), history);
    assert!(view.rewind(block.input).is_err());
    assert_eq!(view.events(), history);
    view.restore();
    assert_eq!(view.events(), original);
    view.switch(&sibling).await?;
    assert_eq!(view.selected(), sibling.id);
    assert_eq!(view.events(), sibling.history().await?);
    view.switch(&c).await?;
    assert_eq!(view.events(), original);
    assert_eq!(original, c.history().await?);
    for bytes in [input.raw.bytes().unwrap(), b"edited", b"continued"] {
        let branch = c.fork(id(), boundary).await?;
        assert_eq!(branch.history().await?, history);
        let child = branch.input(id(), &capture(bytes, &[], 32)?).await?;
        let inherited = branch.history().await?;
        assert_eq!(&inherited[..history.len()], history);
        assert_eq!(inherited.last().unwrap()["id"], child.input.to_string());
        assert_eq!(inherited.last().unwrap()["seq_no"], 1);
        let run = child
            .start(&Start {
                link: id(),
                start: id(),
                ..start.clone()
            })
            .await?;
        run.seal(id(), Outcome::Completed, &input).await?;
        child.output(id(), &input).await?;
        child.end(id()).await?;
        branch.close(id()).await?;
    }
    let redo = Conversation::create(c.db.clone(), id(), Some(boundary)).await?;
    assert!(redo.history().await?.is_empty());
    redo.close(id()).await?;
    c.close(id()).await?;
    Ok(())
}
