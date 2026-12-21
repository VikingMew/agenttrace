SET LOCAL search_path=pg_catalog,agenttrace,pg_temp;

-- Public routines get a fixed search path and SECURITY DEFINER in migration 4.
CREATE FUNCTION agenttrace.lock_chain(c uuid) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
 PERFORM require(current_setting('transaction_isolation')='read committed','AT008');
 PERFORM FROM conversations WHERE id=c FOR NO KEY UPDATE;
 PERFORM require(FOUND,'AT003');
END $$;

CREATE FUNCTION agenttrace.create_root_conversation(c uuid,a uuid,t text,redo uuid DEFAULT NULL) RETURNS uuid LANGUAGE plpgsql AS $$
BEGIN
 INSERT INTO conversations VALUES(c,c,NULL,NULL,redo,a,t,clock_timestamp()) ON CONFLICT DO NOTHING;
 PERFORM require(EXISTS(SELECT FROM conversations WHERE id=c AND parent_conversation_id IS NULL
  AND redo_of_event_id IS NOT DISTINCT FROM redo AND created_by=a AND actor_type=t),'AT001');
 RETURN c;
END $$;
CREATE FUNCTION agenttrace.fork_conversation(c uuid,parent uuid,boundary uuid,a uuid,t text) RETURNS uuid LANGUAGE plpgsql AS $$
BEGIN
 INSERT INTO conversations SELECT c,root_conversation_id,parent,boundary,NULL,a,t,clock_timestamp()
  FROM conversations WHERE id=parent ON CONFLICT DO NOTHING;
 PERFORM require(EXISTS(SELECT FROM conversations WHERE id=c AND parent_conversation_id=parent
 AND fork_after_event_id=boundary AND created_by=a AND actor_type=t),'AT005');
 RETURN c;
END $$;

CREATE FUNCTION agenttrace.write_conv(c uuid,q uuid,k text,a uuid,t text,p jsonb,b bytea,i uuid,r uuid DEFAULT NULL)
RETURNS uuid LANGUAGE plpgsql AS $$
DECLARE e conversation_events; n bigint; first_no bigint; eid uuid:=gen_random_uuid(); expected uuid;
BEGIN
 PERFORM lock_chain(c);
 PERFORM require(jsonb_typeof(p)='object','AT009');
 SELECT * INTO e FROM conversation_events WHERE conversation_id=c AND request_id=q;
 IF FOUND THEN
  IF k NOT IN ('USER_INPUT','CONVERSATION_CLOSED') THEN
   SELECT id INTO expected FROM conversation_events WHERE conversation_id=c AND event_type='USER_INPUT' AND seq_no<e.seq_no ORDER BY seq_no DESC LIMIT 1;
  END IF;
  PERFORM require((e.event_type,e.actor_id,e.actor_type,e.raw,e.agent_run_id,expected)
    IS NOT DISTINCT FROM (k,a,t,b,r,i),'AT001');
  IF k='CONVERSATION_BLOCK_ENDED' THEN
   e.payload:=e.payload-ARRAY['first_seq_no','last_seq_no','agent_count','last_agent_run_id'];
  ELSIF k='CONVERSATION_CLOSED' THEN e.payload:=e.payload-ARRAY['last_seq_no','total_events']; END IF;
  PERFORM require(e.payload=p,'AT001');
  RETURN e.id;
 END IF;
 SELECT input_event_id,first_seq_no INTO expected,first_no FROM v_conversation_block_status WHERE conversation_id=c AND status='OPEN';
 PERFORM require(expected IS NOT DISTINCT FROM i,'AT003');
 SELECT coalesce(max(seq_no),0)+1 INTO n FROM conversation_events WHERE conversation_id=c;
 IF k='CONVERSATION_BLOCK_ENDED' THEN
  PERFORM require(NOT p ?| ARRAY['first_seq_no','last_seq_no','agent_count','last_agent_run_id'],'AT009');
  p:=p||block_summary(c,first_no,n);
 ELSIF k='CONVERSATION_CLOSED' THEN
  PERFORM require(NOT p ?| ARRAY['last_seq_no','total_events'],'AT009');
  p:=p||jsonb_build_object('last_seq_no',n,'total_events',n);
 END IF;
 INSERT INTO conversation_events VALUES(eid,c,n,q,k,r,a,t,p,b,clock_timestamp());
 RETURN eid;
END $$;
CREATE FUNCTION agenttrace.append_conversation_event(c uuid,q uuid,k text,a uuid,t text,p jsonb,b bytea,i uuid)
RETURNS uuid LANGUAGE plpgsql AS $$
BEGIN
 PERFORM require(k NOT IN ('USER_INPUT','ASSISTANT_OUTPUT') OR b IS NOT NULL,'AT009');
 PERFORM require(k IN ('USER_INPUT','HUMAN_INTERVENTION','ASSISTANT_OUTPUT') AND (k='USER_INPUT')=(i IS NULL)
  AND NOT p ? 'recovery','AT009');
 RETURN write_conv(c,q,k,a,t,p,b,i);
END $$;

CREATE FUNCTION agenttrace.write_agent(r uuid,q uuid,k text,call_key text,p jsonb,b bytea,a uuid,t text)
RETURNS uuid LANGUAGE plpgsql AS $$
DECLARE e agent_events; n bigint; eid uuid:=gen_random_uuid();
BEGIN
 PERFORM require(current_setting('transaction_isolation')='read committed','AT008');
 PERFORM FROM agent_runs WHERE id=r FOR NO KEY UPDATE;
 PERFORM require(FOUND AND jsonb_typeof(p)='object','AT009');
 SELECT * INTO e FROM agent_events WHERE agent_run_id=r AND request_id=q;
 IF FOUND THEN
  IF k='AGENT_SEALED' THEN e.payload:=e.payload-ARRAY['first_step_no','last_step_no','total_steps']; END IF;
  PERFORM require((e.event_type,e.call_id,e.payload,e.raw,e.actor_id,e.actor_type)
    IS NOT DISTINCT FROM (k,call_key,p,b,a,t),'AT001');
  RETURN e.id;
 END IF;
 SELECT coalesce(max(step_no),0)+1 INTO n FROM agent_events WHERE agent_run_id=r;
 IF k='AGENT_SEALED' THEN
  PERFORM require(NOT p ?| ARRAY['first_step_no','last_step_no','total_steps'],'AT009');
  p:=p||jsonb_build_object('first_step_no',1,'last_step_no',n,'total_steps',n);
 END IF;
 INSERT INTO agent_events VALUES(eid,r,a,t,n,q,k,call_key,p,b,clock_timestamp());
 RETURN eid;
END $$;
CREATE FUNCTION agenttrace.append_agent_event(r uuid,q uuid,k text,call_key text,p jsonb,b bytea,a uuid,t text)
RETURNS uuid LANGUAGE plpgsql AS $$
BEGIN
 PERFORM require(k IN ('LLM_CALL','TOOL_CALL','TOOL_RESULT','ERROR','RETRY','MODEL_SWITCH'),'AT009');
 RETURN write_agent(r,q,k,call_key,p,b,a,t);
END $$;

CREATE FUNCTION agenttrace.start_agent_run(c uuid,lq uuid,sq uuid,meta jsonb,parent uuid,trigger_id uuid,
 lp jsonb,sp jsonb,b bytea,i uuid,a uuid,t text) RETURNS uuid LANGUAGE plpgsql AS $$
DECLARE r uuid; h agent_runs;
BEGIN
 PERFORM lock_chain(c);
 SELECT agent_run_id INTO r FROM conversation_events WHERE conversation_id=c AND request_id=lq;
 IF FOUND THEN
  SELECT * INTO h FROM agent_runs WHERE id=r;
  PERFORM require((h.parent_agent_run_id,h.trigger_event_id) IS NOT DISTINCT FROM (parent,trigger_id)
   AND meta=to_jsonb(h)-ARRAY['id','conversation_id','started_by','started_by_type','started_at','parent_agent_run_id','trigger_event_id']
   AND EXISTS(SELECT FROM agent_events WHERE agent_run_id=r AND step_no=1 AND request_id=sq),'AT001');
 ELSE
  IF parent IS NOT NULL THEN
   PERFORM FROM agent_runs WHERE id=parent AND conversation_id=c FOR NO KEY UPDATE;
   PERFORM require(FOUND AND EXISTS(SELECT FROM agent_events WHERE agent_run_id=parent AND id=trigger_id) AND EXISTS(SELECT FROM v_agent_run_status WHERE agent_run_id=parent AND status='OPEN'),'AT002');
  END IF;
  r:=gen_random_uuid();
  INSERT INTO agent_runs VALUES(r,c,meta->>'agent_name',meta->>'agent_version',meta->>'model_provider',meta->>'model_name',
   meta->'model_params',meta->'config_snapshot',a,t,clock_timestamp(),parent,trigger_id) RETURNING * INTO h;
  PERFORM require(meta=to_jsonb(h)-ARRAY['id','conversation_id','started_by','started_by_type','started_at','parent_agent_run_id','trigger_event_id'],'AT009');
 END IF;
 PERFORM write_conv(c,lq,'AGENT_RUN_LINKED',a,t,lp,NULL,i,r);
 PERFORM write_agent(r,sq,'AGENT_STARTED',NULL,sp,b,a,t);
 RETURN r;
END $$;

CREATE FUNCTION agenttrace.seal_agent_run(r uuid,q uuid,outcome text,p jsonb,b bytea,a uuid,t text)
RETURNS uuid LANGUAGE plpgsql AS $$
BEGIN
 PERFORM lock_chain((SELECT conversation_id FROM agent_runs WHERE id=r));
 PERFORM FROM agent_runs WHERE id=r FOR NO KEY UPDATE;
 PERFORM FROM agent_runs WHERE parent_agent_run_id=r ORDER BY id FOR NO KEY UPDATE;
 PERFORM require(NOT p ?| ARRAY['outcome','recovery'] AND outcome IN ('completed','failed','cancelled'),'AT009');
 RETURN write_agent(r,q,'AGENT_SEALED',NULL,p||jsonb_build_object('outcome',outcome),b,a,t);
END $$;

CREATE FUNCTION agenttrace.lock_block(c uuid,i uuid) RETURNS uuid[] LANGUAGE plpgsql AS $$
DECLARE ids uuid[]:='{}'; r uuid;
BEGIN
 PERFORM lock_chain(c);
 FOR r IN WITH RECURSIVE tree AS (
  SELECT h.id,0 lvl FROM agent_runs h JOIN conversation_events e ON e.agent_run_id=h.id
   JOIN v_conversation_block_status s ON s.conversation_id=e.conversation_id AND s.input_event_id=i
   WHERE h.conversation_id=c AND h.parent_agent_run_id IS NULL AND e.seq_no>=s.first_seq_no AND s.status='OPEN'
  UNION ALL SELECT h.id,x.lvl+1 FROM tree x JOIN agent_runs h ON h.parent_agent_run_id=x.id
 ) SELECT h.id FROM agent_runs h JOIN tree x USING(id) ORDER BY x.lvl,h.id FOR NO KEY UPDATE OF h
 LOOP ids:=array_prepend(r,ids); END LOOP;
 RETURN ids;
END $$;
CREATE FUNCTION agenttrace.end_conversation_block(c uuid,q uuid,a uuid,t text,p jsonb,i uuid) RETURNS uuid LANGUAGE plpgsql AS $$
BEGIN
 PERFORM lock_block(c,i);
 PERFORM require(NOT p ? 'recovery','AT009');
 RETURN write_conv(c,q,'CONVERSATION_BLOCK_ENDED',a,t,p,NULL,i);
END $$;
CREATE FUNCTION agenttrace.close_conversation(c uuid,q uuid,a uuid,t text,p jsonb) RETURNS uuid LANGUAGE plpgsql AS $$
BEGIN RETURN write_conv(c,q,'CONVERSATION_CLOSED',a,t,p,NULL,NULL); END $$;

CREATE FUNCTION agenttrace.recover_conversation_block(c uuid,i uuid,q uuid,eq uuid,a uuid,t text,reason text,outcome text)
RETURNS uuid LANGUAGE plpgsql AS $$
DECLARE ids uuid[]; r uuid; p jsonb; replay boolean;
BEGIN
 PERFORM require(q<>eq AND outcome IN ('failed','cancelled') AND length(trim(reason))>0 AND i IS NOT NULL,'AT009');
 ids:=lock_block(c,i);
 SELECT EXISTS(SELECT FROM conversation_events WHERE conversation_id=c AND request_id=q) INTO replay;
 PERFORM require(replay=EXISTS(SELECT FROM conversation_events WHERE conversation_id=c AND request_id=eq),'AT001');
 p:=jsonb_build_object('recovery',jsonb_build_object('input_event_id',i,'recovery_request_id',q,
   'block_end_request_id',eq,'reason',reason,'outcome',outcome));
 PERFORM write_conv(c,q,CASE WHEN t='user' THEN 'HUMAN_INTERVENTION' ELSE 'RECOVERY_STARTED' END,a,t,p,NULL,i);
 IF NOT replay THEN
  FOREACH r IN ARRAY ids LOOP
   IF EXISTS(SELECT FROM v_agent_run_status WHERE agent_run_id=r AND status='OPEN') THEN
    PERFORM write_agent(r,q,'AGENT_SEALED',NULL,p||jsonb_build_object('outcome',outcome),NULL,a,t);
   END IF;
  END LOOP;
 END IF;
 RETURN write_conv(c,eq,'CONVERSATION_BLOCK_ENDED',a,t,p,NULL,i);
END $$;

CREATE FUNCTION agenttrace.rebuild_archive_tasks(batch integer) RETURNS bigint LANGUAGE plpgsql AS $$
DECLARE n bigint;
BEGIN
 PERFORM require(batch>0,'AT009');
 INSERT INTO archive_outbox(id,entity_type,conversation_id,agent_run_id,seal_event_id,object_key,next_retry_at,created_at,updated_at)
 SELECT gen_random_uuid(),entity_type,conversation_id,agent_run_id,seal_event_id,object_key,clock_timestamp(),clock_timestamp(),clock_timestamp()
 FROM seals s WHERE NOT EXISTS(SELECT FROM archive_receipts x WHERE (x.entity_type,x.seal_event_id)=(s.entity_type,s.seal_event_id))
 AND NOT EXISTS(SELECT FROM archive_outbox x WHERE (x.entity_type,x.seal_event_id)=(s.entity_type,s.seal_event_id))
 ORDER BY recorded_at LIMIT batch ON CONFLICT(entity_type,seal_event_id) DO NOTHING;
 GET DIAGNOSTICS n=ROW_COUNT;
 RETURN n;
END $$;

CREATE FUNCTION agenttrace.claim_archive_tasks(worker text,batch integer,seconds integer)
RETURNS SETOF agenttrace.archive_outbox LANGUAGE plpgsql AS $$
BEGIN
 PERFORM require(length(worker)>0 AND batch>0 AND seconds>0,'AT009');
 RETURN QUERY WITH ready AS (
 SELECT id FROM archive_outbox WHERE state IN ('PENDING','WAITING_DEPS','FAILED')
 AND next_retry_at<=clock_timestamp() AND (lease_until IS NULL OR lease_until<=clock_timestamp())
 ORDER BY next_retry_at,id LIMIT batch FOR UPDATE SKIP LOCKED)
 UPDATE archive_outbox o SET attempt_count=o.attempt_count+1,lease_owner=worker,
 lease_until=clock_timestamp()+make_interval(secs=>seconds),updated_at=clock_timestamp()
 FROM ready WHERE o.id=ready.id RETURNING o.*;
END $$;

CREATE FUNCTION agenttrace.record_archive_receipt(task uuid,worker text,attempt integer,bucket text,version text,
 bytes bigint,etag text,mode text,until_at timestamptz) RETURNS uuid LANGUAGE plpgsql AS $$
DECLARE o archive_outbox; x archive_receipts;
BEGIN
 SELECT * INTO o FROM archive_outbox WHERE id=task FOR UPDATE;
 PERFORM require(FOUND,'AT010');
 SELECT * INTO x FROM archive_receipts WHERE entity_type=o.entity_type AND seal_event_id=o.seal_event_id;
 IF FOUND THEN
  PERFORM require((x.worm_bucket,x.worm_version_id,x.content_length,x.worm_etag,x.retention_mode,x.retain_until)
   IS NOT DISTINCT FROM (bucket,version,bytes,etag,mode,until_at),'AT001');
  RETURN x.id;
 END IF;
 PERFORM require(o.lease_owner=worker AND o.attempt_count=attempt AND o.lease_until>clock_timestamp(),'AT010');
 PERFORM require(until_at>clock_timestamp() AND length(version)>0 AND length(bucket)>0,'AT007');
 INSERT INTO archive_receipts VALUES(gen_random_uuid(),o.entity_type,o.conversation_id,o.agent_run_id,o.seal_event_id,
 o.object_key,bucket,version,bytes,etag,mode,until_at,clock_timestamp()) RETURNING * INTO x;
 UPDATE archive_outbox SET state='ARCHIVED',lease_owner=NULL,lease_until=NULL,last_error=NULL,updated_at=clock_timestamp() WHERE id=task;
 RETURN x.id;
END $$;

CREATE FUNCTION agenttrace.mark_archive_task_retry_or_conflict(task uuid,worker text,attempt integer,result text,
 retry_at timestamptz,err text) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
 PERFORM require(result IN ('WAITING_DEPS','FAILED','CONFLICT') AND err ~ '^[A-Z_0-9]{1,64}$','AT009');
 PERFORM FROM archive_outbox WHERE id=task FOR UPDATE;
 UPDATE archive_outbox SET state=result,lease_owner=NULL,lease_until=NULL,next_retry_at=retry_at,
 last_error=err,updated_at=clock_timestamp() WHERE id=task AND lease_owner=worker AND attempt_count=attempt AND lease_until>clock_timestamp();
 PERFORM require(FOUND,'AT010');
END $$;
SET LOCAL search_path TO DEFAULT;
