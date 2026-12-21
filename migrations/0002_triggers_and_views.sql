SET LOCAL search_path = pg_catalog, agenttrace, pg_temp;

CREATE FUNCTION agenttrace.require(ok boolean, code text) RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
 IF ok IS NOT TRUE THEN RAISE EXCEPTION USING ERRCODE=code, MESSAGE='AgentTrace invariant '||code; END IF;
END $$;

CREATE FUNCTION agenttrace.immutable_fact() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN RAISE EXCEPTION SQLSTATE 'AT006' USING MESSAGE='immutable audit record'; END $$;
DO $$
DECLARE t text;
BEGIN
 FOREACH t IN ARRAY ARRAY['conversations','conversation_events','agent_runs','agent_events','archive_receipts'] LOOP
  EXECUTE format('CREATE TRIGGER trg_forbid_mutation BEFORE UPDATE OR DELETE OR TRUNCATE ON agenttrace.%I FOR EACH STATEMENT EXECUTE FUNCTION agenttrace.immutable_fact()',t);
 END LOOP;
END $$;

CREATE VIEW agenttrace.seals AS
 SELECT 'agent_run'::text entity_type, e.id seal_event_id,r.conversation_id,r.id agent_run_id,
 'v1/conversations/'||r.conversation_id||'/agent_runs/'||r.id||'.json' object_key,e.recorded_at
 FROM agent_runs r JOIN agent_events e ON e.agent_run_id=r.id WHERE e.event_type='AGENT_SEALED'
 UNION ALL
 SELECT CASE WHEN event_type='CONVERSATION_CLOSED' THEN 'conversation' ELSE 'conversation_block' END,
 id,conversation_id,NULL::uuid,'v1/conversations/'||conversation_id||
 CASE WHEN event_type='CONVERSATION_CLOSED' THEN '/conversation_closed_'
 ELSE '/blocks/'||lpad(payload->>'first_seq_no',20,'0')||'-'||lpad(seq_no::text,20,'0')||'_' END||id||'.json',recorded_at
 FROM conversation_events WHERE event_type IN ('CONVERSATION_CLOSED','CONVERSATION_BLOCK_ENDED');

CREATE VIEW agenttrace.v_agent_run_status AS
 SELECT r.id agent_run_id,CASE WHEN e.id IS NULL THEN 'OPEN' WHEN a.id IS NULL THEN 'SEALED' ELSE 'ARCHIVED' END status
 FROM agent_runs r LEFT JOIN agent_events e ON e.agent_run_id=r.id AND e.event_type='AGENT_SEALED'
 LEFT JOIN archive_receipts a ON a.entity_type='agent_run' AND a.seal_event_id=e.id;
CREATE VIEW agenttrace.v_conversation_status AS
 SELECT c.id conversation_id,CASE WHEN e.id IS NULL THEN 'OPEN' WHEN a.id IS NULL THEN 'SEALED' ELSE 'ARCHIVED' END status
 FROM conversations c LEFT JOIN conversation_events e ON e.conversation_id=c.id AND e.event_type='CONVERSATION_CLOSED'
 LEFT JOIN archive_receipts a ON a.entity_type='conversation' AND a.seal_event_id=e.id;
CREATE VIEW agenttrace.v_conversation_block_status AS
 SELECT i.conversation_id,i.id input_event_id,i.seq_no first_seq_no,e.seq_no last_seq_no,e.id seal_event_id,
 CASE WHEN e.id IS NULL THEN 'OPEN' WHEN a.id IS NULL THEN 'SEALED' ELSE 'ARCHIVED' END status
 FROM conversation_events i LEFT JOIN conversation_events e ON e.conversation_id=i.conversation_id
 AND e.event_type='CONVERSATION_BLOCK_ENDED' AND e.payload->>'first_seq_no'=i.seq_no::text
 LEFT JOIN archive_receipts a ON a.entity_type='conversation_block' AND a.seal_event_id=e.id
 WHERE i.event_type='USER_INPUT';

CREATE FUNCTION agenttrace.guard_source() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 IF TG_OP='UPDATE' THEN
  PERFORM require((NEW.id,NEW.entity_type,NEW.seal_event_id,NEW.conversation_id,NEW.agent_run_id,NEW.object_key,NEW.created_at)
    IS NOT DISTINCT FROM (OLD.id,OLD.entity_type,OLD.seal_event_id,OLD.conversation_id,OLD.agent_run_id,OLD.object_key,OLD.created_at),'AT006');
 ELSE
  PERFORM require(EXISTS(SELECT FROM seals WHERE entity_type=NEW.entity_type AND seal_event_id=NEW.seal_event_id
    AND conversation_id=NEW.conversation_id AND agent_run_id IS NOT DISTINCT FROM NEW.agent_run_id AND object_key=NEW.object_key),'AT007');
 END IF;
 RETURN NEW;
END $$;
CREATE TRIGGER trg_outbox_guard BEFORE INSERT OR UPDATE ON archive_outbox FOR EACH ROW EXECUTE FUNCTION guard_source();
CREATE TRIGGER trg_validate_archive_source BEFORE INSERT ON archive_receipts FOR EACH ROW EXECUTE FUNCTION guard_source();

CREATE FUNCTION agenttrace.enqueue() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE task uuid;
BEGIN
 INSERT INTO archive_outbox(id,entity_type,conversation_id,agent_run_id,seal_event_id,object_key,next_retry_at,created_at,updated_at)
 SELECT gen_random_uuid(),entity_type,conversation_id,agent_run_id,seal_event_id,object_key,recorded_at,recorded_at,recorded_at
 FROM seals WHERE seal_event_id=NEW.id AND entity_type=CASE NEW.event_type WHEN 'AGENT_SEALED' THEN 'agent_run'
 WHEN 'CONVERSATION_CLOSED' THEN 'conversation' ELSE 'conversation_block' END RETURNING id INTO STRICT task;
 PERFORM pg_notify('agenttrace_archive_outbox',task::text);
 RETURN NEW;
END $$;
CREATE TRIGGER enqueue_run AFTER INSERT ON agent_events FOR EACH ROW WHEN (NEW.event_type='AGENT_SEALED') EXECUTE FUNCTION enqueue();
CREATE TRIGGER enqueue_conv AFTER INSERT ON conversation_events FOR EACH ROW WHEN (NEW.event_type IN ('CONVERSATION_BLOCK_ENDED','CONVERSATION_CLOSED')) EXECUTE FUNCTION enqueue();

CREATE FUNCTION agenttrace.check_head() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 IF NEW.parent_conversation_id IS NOT NULL THEN
  PERFORM require(EXISTS(SELECT FROM conversations c JOIN conversation_events e ON e.conversation_id=c.id
   WHERE c.id=NEW.parent_conversation_id AND c.root_conversation_id=NEW.root_conversation_id
   AND e.id=NEW.fork_after_event_id AND e.event_type='CONVERSATION_BLOCK_ENDED'),'AT005');
 ELSIF NEW.redo_of_event_id IS NOT NULL THEN
  PERFORM require(EXISTS(SELECT FROM conversation_events WHERE id=NEW.redo_of_event_id AND conversation_id<>NEW.id
   AND event_type='CONVERSATION_BLOCK_ENDED' AND payload->>'first_seq_no'='1'),'AT005');
 END IF;
 RETURN NEW;
END $$;
CREATE TRIGGER trg_conv_validate_fork BEFORE INSERT ON conversations FOR EACH ROW EXECUTE FUNCTION check_head();

CREATE FUNCTION agenttrace.check_run() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER SET search_path=pg_catalog,agenttrace,pg_temp AS $$
BEGIN
 PERFORM require(EXISTS(SELECT FROM conversation_events WHERE agent_run_id=NEW.id AND conversation_id=NEW.conversation_id)
  AND EXISTS(SELECT FROM agent_events WHERE agent_run_id=NEW.id AND step_no=1),'AT004');
 RETURN NEW;
END $$;
CREATE CONSTRAINT TRIGGER trg_agent_run_must_be_mounted AFTER INSERT ON agent_runs DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION check_run();

CREATE FUNCTION agenttrace.check_agent_event() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 PERFORM require(NEW.step_no=(SELECT coalesce(max(step_no),0)+1 FROM agent_events WHERE agent_run_id=NEW.agent_run_id)
  AND EXISTS(SELECT FROM v_agent_run_status WHERE agent_run_id=NEW.agent_run_id AND status='OPEN'),'AT002');
 IF NEW.event_type='AGENT_SEALED' THEN
  PERFORM require(NOT EXISTS(SELECT FROM agent_runs r JOIN v_agent_run_status s ON r.id=s.agent_run_id
   WHERE r.parent_agent_run_id=NEW.agent_run_id AND s.status='OPEN'),'AT004');
 END IF;
 RETURN NEW;
END $$;
CREATE TRIGGER trg_agent_event_guard BEFORE INSERT ON agent_events FOR EACH ROW EXECUTE FUNCTION check_agent_event();

CREATE FUNCTION agenttrace.block_summary(c uuid, first_no bigint, last_no bigint) RETURNS jsonb LANGUAGE sql STABLE AS $$
 SELECT jsonb_build_object('first_seq_no',first_no,'last_seq_no',last_no,'agent_count',count(*),
  'last_agent_run_id',(array_agg(agent_run_id ORDER BY seq_no DESC))[1])
 FROM conversation_events WHERE conversation_id=c AND seq_no>=first_no AND agent_run_id IS NOT NULL
$$;

CREATE FUNCTION agenttrace.check_conv_event() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE first_no bigint;
BEGIN
 PERFORM require(NEW.seq_no=(SELECT coalesce(max(seq_no),0)+1 FROM conversation_events WHERE conversation_id=NEW.conversation_id)
  AND EXISTS(SELECT FROM v_conversation_status WHERE conversation_id=NEW.conversation_id AND status='OPEN'),'AT002');
 SELECT first_seq_no INTO first_no FROM v_conversation_block_status WHERE conversation_id=NEW.conversation_id AND status='OPEN';
 PERFORM require((first_no IS NULL)=(NEW.event_type IN ('USER_INPUT','CONVERSATION_CLOSED')),'AT003');
 IF NEW.event_type='CONVERSATION_BLOCK_ENDED' THEN
  PERFORM require(NEW.payload @> block_summary(NEW.conversation_id,first_no,NEW.seq_no),'AT003');
  PERFORM require(NOT EXISTS(SELECT FROM conversation_events e JOIN v_agent_run_status s USING(agent_run_id)
    WHERE e.conversation_id=NEW.conversation_id AND e.seq_no>=first_no AND s.status='OPEN'),'AT004');
 END IF;
 RETURN NEW;
END $$;
CREATE TRIGGER trg_conv_event_guard BEFORE INSERT ON conversation_events FOR EACH ROW EXECUTE FUNCTION check_conv_event();
CREATE VIEW agenttrace.archive_health AS
 SELECT s.entity_type,
 count(*) FILTER (WHERE a.id IS NULL) AS pending,
 coalesce(max(extract(epoch FROM now()-s.recorded_at)) FILTER (WHERE a.id IS NULL),0)::bigint AS oldest_seconds,
 max(extract(epoch FROM a.recorded_at-s.recorded_at))::bigint AS max_latency_seconds
 FROM seals s LEFT JOIN archive_receipts a USING(entity_type,seal_event_id) GROUP BY s.entity_type;
SET LOCAL search_path TO DEFAULT;
