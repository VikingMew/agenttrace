SET LOCAL search_path=pg_catalog,agenttrace,pg_temp;
DO $$
DECLARE role_name text; obj record; target text;
BEGIN
 FOREACH role_name IN ARRAY ARRAY['agenttrace_owner','agenttrace_app','agenttrace_archiver','agenttrace_verifier'] LOOP
  IF NOT EXISTS(SELECT FROM pg_roles WHERE rolname=role_name) THEN
   EXECUTE format('CREATE ROLE %I NOLOGIN',role_name);
  END IF;
 END LOOP;
 ALTER SCHEMA agenttrace OWNER TO agenttrace_owner;
 REVOKE ALL ON SCHEMA agenttrace FROM PUBLIC;
 GRANT USAGE ON SCHEMA agenttrace TO agenttrace_app,agenttrace_archiver,agenttrace_verifier;
 FOR obj IN SELECT relname,relkind FROM pg_class WHERE relnamespace='agenttrace'::regnamespace AND relkind IN ('r','v') LOOP
  EXECUTE format('ALTER %s agenttrace.%I OWNER TO agenttrace_owner',CASE WHEN obj.relkind='v' THEN 'VIEW' ELSE 'TABLE' END,obj.relname);
 END LOOP;
 REVOKE ALL ON ALL TABLES IN SCHEMA agenttrace FROM PUBLIC,agenttrace_app,agenttrace_archiver,agenttrace_verifier;
 GRANT SELECT ON conversations,conversation_events,agent_runs,agent_events,v_agent_run_status,v_conversation_status,v_conversation_block_status
 TO agenttrace_app,agenttrace_archiver,agenttrace_verifier;
 GRANT SELECT ON seals,archive_receipts,archive_health TO agenttrace_archiver,agenttrace_verifier;
 REVOKE ALL ON ALL FUNCTIONS IN SCHEMA agenttrace FROM PUBLIC,agenttrace_app,agenttrace_archiver,agenttrace_verifier;
 FOR obj IN SELECT oid::regprocedure sig,proname FROM pg_proc WHERE pronamespace='agenttrace'::regnamespace LOOP
  EXECUTE format('ALTER FUNCTION %s OWNER TO agenttrace_owner',obj.sig);
  EXECUTE format('ALTER FUNCTION %s SET search_path=pg_catalog,agenttrace,pg_temp',obj.sig);
  target:=CASE
   WHEN obj.proname IN ('create_root_conversation','fork_conversation','append_conversation_event','start_agent_run',
    'append_agent_event','seal_agent_run','end_conversation_block','recover_conversation_block','close_conversation') THEN 'agenttrace_app'
   WHEN obj.proname IN ('rebuild_archive_tasks','claim_archive_tasks','record_archive_receipt','mark_archive_task_retry_or_conflict') THEN 'agenttrace_archiver'
   END;
  IF target IS NOT NULL THEN
   EXECUTE format('ALTER FUNCTION %s SECURITY DEFINER',obj.sig);
   EXECUTE format('GRANT EXECUTE ON FUNCTION %s TO %I',obj.sig,target);
  END IF;
 END LOOP;
END $$;
SET LOCAL search_path TO DEFAULT;
