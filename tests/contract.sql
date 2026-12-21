\set ON_ERROR_STOP on
SET search_path=agenttrace,pg_catalog;
DO $$
BEGIN
 ASSERT (SELECT count(*) FROM pg_tables WHERE schemaname='agenttrace')=6;
 ASSERT (SELECT count(*) FROM pg_proc WHERE pronamespace='agenttrace'::regnamespace AND has_function_privilege('agenttrace_app',oid,'EXECUTE'))=9;
 ASSERT (SELECT count(*) FROM pg_proc WHERE pronamespace='agenttrace'::regnamespace AND has_function_privilege('agenttrace_archiver',oid,'EXECUTE'))=4;
END $$;
SET ROLE agenttrace_app;
DO $$
DECLARE
 c uuid:=gen_random_uuid(); a uuid:=gen_random_uuid(); i uuid; j uuid; r uuid; child uuid; e uuid;
 l uuid:=gen_random_uuid(); s uuid:=gen_random_uuid(); q uuid:=gen_random_uuid(); eq uuid:=gen_random_uuid();
 m jsonb:='{"agent_name":"a","agent_version":"1","model_name":"m","model_provider":"p","model_params":{},"config_snapshot":{}}';
 obj text; op text;
BEGIN
 FOREACH obj IN ARRAY ARRAY['agent_runs','agent_events','conversations','conversation_events','archive_receipts','archive_outbox'] LOOP
  FOREACH op IN ARRAY ARRAY['INSERT','UPDATE','DELETE','TRUNCATE'] LOOP
   ASSERT NOT has_table_privilege(current_user,obj,op);
   BEGIN
    EXECUTE CASE op WHEN 'INSERT' THEN format('INSERT INTO %I DEFAULT VALUES',obj)
      WHEN 'UPDATE' THEN format('UPDATE %I SET id=id',obj)
      WHEN 'DELETE' THEN format('DELETE FROM %I',obj)
      ELSE format('TRUNCATE %I CASCADE',obj) END;
    RAISE EXCEPTION 'unexpected table access';
   EXCEPTION WHEN insufficient_privilege THEN NULL; END;
  END LOOP;
 END LOOP;
 PERFORM create_root_conversation(c,a,'user');
 i:=append_conversation_event(c,gen_random_uuid(),'USER_INPUT',a,'user','{}','',NULL);
 r:=start_agent_run(c,l,s,m,NULL,NULL,'{}','{}',NULL,i,a,'user');
 ASSERT r=start_agent_run(c,l,s,m,NULL,NULL,'{}','{}',NULL,i,a,'user');
 BEGIN
  PERFORM start_agent_run(c,l,gen_random_uuid(),m,NULL,NULL,'{}','{}',NULL,i,a,'user');
  RAISE EXCEPTION 'wrong start key accepted';
 EXCEPTION WHEN SQLSTATE 'AT001' THEN NULL; END;
 e:=append_agent_event(r,gen_random_uuid(),'TOOL_CALL','x','{}','\x00ff',a,'agent');
 child:=start_agent_run(c,gen_random_uuid(),gen_random_uuid(),m,r,e,'{}','{}',NULL,i,a,'agent');
 BEGIN
  PERFORM seal_agent_run(r,gen_random_uuid(),'failed','{}',NULL,a,'system');
  RAISE EXCEPTION 'parent sealed early';
 EXCEPTION WHEN SQLSTATE 'AT004' THEN NULL; END;
 e:=recover_conversation_block(c,i,q,eq,a,'system','lost','failed');
 ASSERT (SELECT count(*) FROM agent_events WHERE agent_run_id IN (r,child) AND event_type='AGENT_SEALED')=2;
 PERFORM fork_conversation(gen_random_uuid(),c,e,a,'user');
 PERFORM create_root_conversation(gen_random_uuid(),a,'user',e);
 j:=append_conversation_event(c,gen_random_uuid(),'USER_INPUT',a,'user','{}','',NULL);
 ASSERT e=recover_conversation_block(c,i,q,eq,a,'system','lost','failed');
 BEGIN
  PERFORM recover_conversation_block(c,i,q,gen_random_uuid(),a,'system','lost','failed');
  RAISE EXCEPTION 'mixed request keys';
 EXCEPTION WHEN SQLSTATE 'AT001' THEN NULL; END;
 BEGIN
  PERFORM end_conversation_block(c,gen_random_uuid(),a,'user','{}',i);
  RAISE EXCEPTION 'stale end';
 EXCEPTION WHEN SQLSTATE 'AT003' THEN NULL; END;
 BEGIN
  PERFORM append_conversation_event(c,gen_random_uuid(),'ASSISTANT_OUTPUT',a,'user','{}','',i);
  RAISE EXCEPTION 'stale output';
 EXCEPTION WHEN SQLSTATE 'AT003' THEN NULL; END;
 BEGIN
  PERFORM recover_conversation_block(c,i,gen_random_uuid(),gen_random_uuid(),a,'system','lost','failed');
  RAISE EXCEPTION 'stale recovery';
 EXCEPTION WHEN SQLSTATE 'AT003' THEN NULL; END;
 PERFORM recover_conversation_block(c,j,gen_random_uuid(),gen_random_uuid(),a,'user','stop','cancelled');
 PERFORM close_conversation(c,gen_random_uuid(),a,'user','{}');
 ASSERT (SELECT max(seq_no)=count(*) FROM conversation_events WHERE conversation_id=c);
END $$;
SET ROLE agenttrace_archiver;
DO $$
DECLARE task archive_outbox; x uuid; deadline timestamptz:=now()+interval '7 years';
BEGIN
 ASSERT rebuild_archive_tasks(100)=0;
 SELECT * INTO STRICT task FROM claim_archive_tasks('worker',1,60);
 BEGIN
  PERFORM record_archive_receipt(task.id,'worker',task.attempt_count-1,'b','v',1,NULL,'COMPLIANCE',deadline);
  RAISE EXCEPTION 'stale lease';
 EXCEPTION WHEN SQLSTATE 'AT010' THEN NULL; END;
 x:=record_archive_receipt(task.id,'worker',task.attempt_count,'b','v',1,NULL,'COMPLIANCE',deadline);
 ASSERT x=record_archive_receipt(task.id,'worker',task.attempt_count,'b','v',1,NULL,'COMPLIANCE',deadline);
END $$;
SET ROLE agenttrace_verifier;
DO $$
BEGIN
 ASSERT EXISTS(SELECT FROM archive_receipts);
 ASSERT NOT has_function_privilege(current_user,'agenttrace.claim_archive_tasks(text,integer,integer)','EXECUTE');
END $$;
RESET ROLE;

-- A rolled-back seal must not leave a notification task or consume a number.
BEGIN;
SELECT gen_random_uuid() c,gen_random_uuid() a \gset
SELECT create_root_conversation(:'c',:'a','user') \gset
SAVEPOINT before_seal;
SELECT close_conversation(:'c',gen_random_uuid(),:'a','user','{}') \gset
ROLLBACK TO before_seal;
SELECT 1 / (count(*)=0)::integer AS rollback_ok FROM archive_outbox WHERE conversation_id=:'c';
SELECT 1 / (count(*)=0)::integer AS no_events FROM conversation_events WHERE conversation_id=:'c';
ROLLBACK;

-- Stale or expired leases cannot change the task even before another claim.
BEGIN;
SELECT id AS leased,attempt_count AS attempt FROM claim_archive_tasks('old',1,60) \gset
UPDATE archive_outbox SET lease_until=now()-interval '1 second' WHERE id=:'leased';
DO $$
DECLARE x archive_outbox;
BEGIN
 SELECT * INTO STRICT x FROM archive_outbox WHERE lease_owner='old';
 BEGIN
  PERFORM mark_archive_task_retry_or_conflict(x.id,'old',x.attempt_count,'CONFLICT',now(),'ERROR');
  RAISE EXCEPTION 'expired lease updated';
 EXCEPTION WHEN SQLSTATE 'AT010' THEN NULL; END;
END $$;
ROLLBACK;
