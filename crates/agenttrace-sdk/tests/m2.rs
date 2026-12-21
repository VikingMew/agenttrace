use agenttrace_pg::{Queue, bundle, migrate};
use agenttrace_sdk::*;
use anyhow::Result;
use serde_json::json;
use uuid::Uuid;

#[tokio::test]
#[ignore = "requires the private M2 test database"]
async fn retry_context_and_bundle_roundtrip() -> Result<()> {
    let pool = connect(&std::env::var("DATABASE_URL")?).await?;
    let name: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(&pool)
        .await?;
    assert_eq!(name, "agenttrace_test_m2");
    migrate(&pool).await?;
    // A sequence survives transaction rollback, so failures cannot be
    // accidentally hidden by a successful first attempt.
    sqlx::raw_sql(r#"
        CREATE SEQUENCE public.at_attempt;
        GRANT USAGE ON public.at_attempt TO agenttrace_owner;
        CREATE FUNCTION public.inject_retry() RETURNS trigger LANGUAGE plpgsql AS $$
        DECLARE attempt bigint;
        BEGIN
          IF NEW.event_type='USER_INPUT' THEN
            IF current_setting('agenttrace.request_id')::uuid IS DISTINCT FROM NEW.request_id
              OR current_setting('agenttrace.actor_id')::uuid IS DISTINCT FROM NEW.actor_id
              OR current_setting('agenttrace.trace_entity_id')::uuid IS DISTINCT FROM NEW.conversation_id
              OR current_setting('application_name') IS DISTINCT FROM 'at:'||NEW.request_id::text
            THEN RAISE EXCEPTION 'transaction context mismatch'; END IF;
            attempt:=nextval('public.at_attempt');
            IF attempt=1 THEN RAISE SQLSTATE '40001'; END IF;
            IF attempt=2 THEN RAISE SQLSTATE '40P01'; END IF;
          END IF;
          RETURN NEW;
        END $$;
        CREATE TRIGGER inject BEFORE INSERT ON agenttrace.conversation_events
          FOR EACH ROW EXECUTE FUNCTION public.inject_retry();
    "#).execute(&pool).await?;
    let id = Uuid::new_v4;
    let client = Client {
        pool: pool.clone(),
        actor: Actor {
            id: id(),
            kind: "user",
        },
    };
    let c = Conversation::create(client, id(), None).await?;
    let request = id();
    let p = capture(b"", &[("Authorization", "excluded")], 32)?;
    let block = c.input(request, &p).await?;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT last_value FROM public.at_attempt")
            .fetch_one(&pool)
            .await?,
        3
    );
    assert_eq!(block.input, c.input(request, &p).await?.input);
    let history = c.history().await?;
    assert_eq!(history.len(), 1);
    assert_eq!(history[0]["request_id"], request.to_string());
    let run = block
        .start(&Start {
            link: id(),
            start: id(),
            meta: AgentMeta {
                agent_name: "unit".into(),
                agent_version: "1".into(),
                model_provider: "local".into(),
                model_name: "m".into(),
                model_params: json!({}),
                config_snapshot: json!({}),
            },
            parent: None,
            link_payload: json!({}),
            first: RawPayload {
                payload: json!({}),
                raw: RawBytes::None,
            },
        })
        .await?;
    let mut parts = RawPartsBuilder::default();
    parts.push("request", "application/octet-stream", &[0, 255])?;
    parts.push("response", "application/octet-stream", &[])?;
    run.event(id(), Event::LlmCall, None, &parts.finish(json!({}))?)
        .await?;
    run.seal(id(), Outcome::Completed, &p).await?;
    let boundary = block.end(id()).await?;
    c.close(id()).await?;

    // Supply synthetic fixed-version receipts only in this isolated database.
    let queue = Queue {
        pool: pool.clone(),
        worker: "m2".into(),
    };
    let mut conn = pool.acquire().await?;
    let tasks = queue.claim(3, 60).await?;
    let seals = bundle::seals(&mut conn).await?;
    assert_eq!(seals.len(), 3);
    let until = sqlx::query_scalar("SELECT now()+interval '1 year'")
        .fetch_one(&pool)
        .await?;
    for kind in ["agent_run", "conversation_block", "conversation"] {
        let seal = seals.iter().find(|s| s.entity_type == kind).unwrap();
        let task = tasks
            .iter()
            .find(|t| t.seal_event_id == seal.seal_event_id)
            .unwrap();
        let data = bundle::build(&mut conn, seal).await?;
        let bytes = BundleV1::new(data.clone())?.encode()?;
        let decoded = BundleV1::decode(&bytes)?;
        assert_eq!(decoded.value(), &data);
        assert_eq!(decoded.encode()?, bytes);
        if kind == "agent_run" {
            let events = &data["events"];
            assert_eq!(RawBytes::decode(&events[0])?, RawBytes::None);
            assert_eq!(
                RawPayload::from_event(&events[1])?.split_parts()?,
                [&[0, 255][..], &[][..]]
            );
            assert_eq!(RawBytes::decode(&events[2])?, RawBytes::Empty);
        }
        queue
            .receipt(task, "test", "v1", bytes.len() as i64, "COMPLIANCE", until)
            .await?;
    }
    // A grandchild sees only the chosen segment of its parent.
    let branch = c.fork(id(), boundary).await?;
    let first = branch.input(id(), &capture(b"branch", &[], 32)?).await?;
    let fork_point = first.end(id()).await?;
    let inherited = branch.history().await?;
    let later = branch.input(id(), &capture(b"later", &[], 32)?).await?;
    later.end(id()).await?;
    let grandchild = branch.fork(id(), fork_point).await?;
    assert_eq!(grandchild.history().await?, inherited);
    assert_eq!(inherited[0]["id"], block.input.to_string());
    assert_eq!(inherited.last().unwrap()["id"], fork_point.to_string());
    let mut view = HistoryView::open(&grandchild).await?;
    view.rewind(boundary)?;
    assert_eq!(view.events().last().unwrap()["id"], boundary.to_string());
    assert!(
        view.events()
            .iter()
            .all(|v| v["conversation_id"] == c.id.to_string())
    );
    // Compare actual table counts before and after local navigation.
    let counts = "SELECT (SELECT count(*) FROM agenttrace.conversation_events), (SELECT count(*) FROM agenttrace.agent_events)";
    let before: (i64, i64) = sqlx::query_as(counts).fetch_one(&pool).await?;
    view.switch(&branch).await?;
    view.rewind(fork_point)?;
    assert_eq!(view.events(), inherited);
    view.restore();
    assert_eq!(view.events(), branch.history().await?);
    assert_eq!(before, sqlx::query_as(counts).fetch_one(&pool).await?);
    Ok(())
}
