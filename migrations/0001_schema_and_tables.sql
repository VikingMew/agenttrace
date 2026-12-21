CREATE SCHEMA agenttrace;

-- 1. 对话链头部
CREATE TABLE agenttrace.conversations (
    id                     UUID PRIMARY KEY,
    root_conversation_id   UUID NOT NULL REFERENCES agenttrace.conversations (id),
    parent_conversation_id UUID NULL REFERENCES agenttrace.conversations (id),
    fork_after_event_id    UUID NULL,
    redo_of_event_id       UUID NULL CHECK (redo_of_event_id IS NULL OR parent_conversation_id IS NULL),
    created_by             UUID NOT NULL,
    actor_type             TEXT NOT NULL CHECK (actor_type IN ('user', 'agent', 'system')),
    created_at             TIMESTAMPTZ NOT NULL,
    CONSTRAINT chk_conv_root_or_child CHECK (
        (parent_conversation_id IS NULL AND fork_after_event_id IS NULL AND root_conversation_id = id)
        OR
        (parent_conversation_id IS NOT NULL AND fork_after_event_id IS NOT NULL AND parent_conversation_id <> id)
    )
);

-- 2. 对话层事件
CREATE TABLE agenttrace.conversation_events (
    id              UUID PRIMARY KEY,
    conversation_id UUID NOT NULL REFERENCES agenttrace.conversations (id),
    seq_no          BIGINT NOT NULL CHECK (seq_no >= 1),
    request_id      UUID NOT NULL,
    event_type      TEXT NOT NULL CHECK (event_type IN (
        'USER_INPUT',
        'AGENT_RUN_LINKED',
        'HUMAN_INTERVENTION',
        'RECOVERY_STARTED',
        'ASSISTANT_OUTPUT',
        'CONVERSATION_BLOCK_ENDED',
        'CONVERSATION_CLOSED'
    )),
    agent_run_id    UUID NULL,
    actor_id        UUID NOT NULL,
    actor_type      TEXT NOT NULL CHECK (actor_type IN ('user', 'agent', 'system')),
    payload         JSONB NOT NULL,
    raw             BYTEA NULL,
    recorded_at     TIMESTAMPTZ NOT NULL,
    CONSTRAINT uq_conv_events_conv_id UNIQUE (conversation_id, id),
    CONSTRAINT uq_conv_events_seq UNIQUE (conversation_id, seq_no),
    CONSTRAINT uq_conv_events_req UNIQUE (conversation_id, request_id),
    CONSTRAINT chk_conv_events_agent_link CHECK (
        (event_type = 'AGENT_RUN_LINKED' AND agent_run_id IS NOT NULL)
        OR
        (event_type <> 'AGENT_RUN_LINKED' AND agent_run_id IS NULL)
    ),
    CONSTRAINT chk_conv_block_ended_payload CHECK (
        event_type <> 'CONVERSATION_BLOCK_ENDED'
        OR COALESCE(
            jsonb_typeof(payload->'first_seq_no') = 'number'
            AND jsonb_typeof(payload->'last_seq_no') = 'number'
            AND jsonb_typeof(payload->'agent_count') = 'number'
            AND (payload->>'first_seq_no')::BIGINT >= 1
            AND (payload->>'first_seq_no')::BIGINT < seq_no
            AND (payload->>'last_seq_no')::BIGINT = seq_no
            AND (payload->>'agent_count')::BIGINT >= 0
            AND (
                ((payload->>'agent_count')::BIGINT = 0 AND (jsonb_typeof(payload->'last_agent_run_id') = 'null'))
                OR
                ((payload->>'agent_count')::BIGINT > 0 AND jsonb_typeof(payload->'last_agent_run_id') = 'string' AND (payload->>'last_agent_run_id')::uuid IS NOT NULL)
            ),
            FALSE
        )
    ),
    CONSTRAINT chk_conv_closed_payload CHECK (
        event_type <> 'CONVERSATION_CLOSED'
        OR COALESCE(
            jsonb_typeof(payload->'total_events') = 'number'
            AND jsonb_typeof(payload->'last_seq_no') = 'number'
            AND (payload->>'total_events')::BIGINT = seq_no
            AND (payload->>'last_seq_no')::BIGINT = seq_no,
            FALSE
        )
    )
);

-- 补齐 conversations -> conversation_events 复合外键（校验分叉事件归属父会话）
ALTER TABLE agenttrace.conversations
    ADD CONSTRAINT fk_conv_redo FOREIGN KEY (redo_of_event_id) REFERENCES agenttrace.conversation_events (id),
    ADD CONSTRAINT fk_conv_fork_event
    FOREIGN KEY (parent_conversation_id, fork_after_event_id)
    REFERENCES agenttrace.conversation_events (conversation_id, id);

-- 每次 Agent 运行全局只能挂载一次；每条对话最多关闭一次；分段结束部分索引加速任务重建与段边界查询
CREATE UNIQUE INDEX uq_conv_events_agent_run
    ON agenttrace.conversation_events (agent_run_id)
    WHERE agent_run_id IS NOT NULL;

CREATE UNIQUE INDEX uq_conv_events_closed
    ON agenttrace.conversation_events (conversation_id)
    WHERE event_type = 'CONVERSATION_CLOSED';

CREATE INDEX idx_conv_events_block_ended
    ON agenttrace.conversation_events (conversation_id, seq_no)
    WHERE event_type = 'CONVERSATION_BLOCK_ENDED';

-- 3. Agent 执行头部
CREATE TABLE agenttrace.agent_runs (
    id                  UUID PRIMARY KEY,
    conversation_id     UUID NOT NULL REFERENCES agenttrace.conversations (id),
    agent_name          TEXT NOT NULL,
    agent_version       TEXT NOT NULL,
    model_provider      TEXT NOT NULL,
    model_name          TEXT NOT NULL,
    model_params        JSONB NOT NULL,
    config_snapshot     JSONB NOT NULL,
    started_by          UUID NOT NULL,
    started_by_type     TEXT NOT NULL CHECK (started_by_type IN ('user', 'agent', 'system')),
    started_at          TIMESTAMPTZ NOT NULL,
    parent_agent_run_id UUID NULL,
    trigger_event_id    UUID NULL,
    CONSTRAINT uq_agent_runs_conv_id UNIQUE (conversation_id, id),
    CONSTRAINT chk_agent_run_child_pair CHECK (
        (parent_agent_run_id IS NULL AND trigger_event_id IS NULL)
        OR
        (parent_agent_run_id IS NOT NULL AND trigger_event_id IS NOT NULL AND parent_agent_run_id <> id)
    ),
    CONSTRAINT fk_agent_run_parent_same_conv
        FOREIGN KEY (conversation_id, parent_agent_run_id)
        REFERENCES agenttrace.agent_runs (conversation_id, id)
);

-- 补齐 conversation_events -> agent_runs 复合外键（校验挂载归属同一会话）
ALTER TABLE agenttrace.conversation_events
    ADD CONSTRAINT fk_conv_events_agent_run
    FOREIGN KEY (conversation_id, agent_run_id)
    REFERENCES agenttrace.agent_runs (conversation_id, id);

-- 4. Agent 执行事件
CREATE TABLE agenttrace.agent_events (
    id           UUID PRIMARY KEY,
    agent_run_id UUID NOT NULL REFERENCES agenttrace.agent_runs (id),
    actor_id UUID NOT NULL,
    actor_type TEXT NOT NULL CHECK (actor_type IN ('user','system','agent')),
    step_no      BIGINT NOT NULL CHECK (step_no >= 1),
    request_id   UUID NOT NULL,
    event_type   TEXT NOT NULL CHECK (event_type IN (
        'AGENT_STARTED',
        'LLM_CALL',
        'TOOL_CALL',
        'TOOL_RESULT',
        'ERROR',
        'RETRY',
        'MODEL_SWITCH',
        'AGENT_SEALED'
    )),
    call_id      TEXT NULL,
    payload      JSONB NOT NULL,
    raw          BYTEA NULL,
    recorded_at  TIMESTAMPTZ NOT NULL,
    CONSTRAINT uq_agent_events_run_id UNIQUE (agent_run_id, id),
    CONSTRAINT uq_agent_events_step UNIQUE (agent_run_id, step_no),
    CONSTRAINT uq_agent_events_req UNIQUE (agent_run_id, request_id),
    CONSTRAINT chk_agent_step1_started CHECK (
        (step_no = 1 AND event_type = 'AGENT_STARTED')
        OR
        (step_no > 1 AND event_type <> 'AGENT_STARTED')
    ),
    CONSTRAINT chk_agent_sealed_payload CHECK (
        event_type <> 'AGENT_SEALED'
        OR COALESCE(
            payload->>'outcome' IN ('completed', 'failed', 'cancelled')
            AND jsonb_typeof(payload->'first_step_no') = 'number'
            AND jsonb_typeof(payload->'last_step_no') = 'number'
            AND jsonb_typeof(payload->'total_steps') = 'number'
            AND (payload->>'first_step_no')::BIGINT = 1
            AND (payload->>'last_step_no')::BIGINT = step_no
            AND (payload->>'total_steps')::BIGINT = step_no,
            FALSE
        )
    )
);

-- 补齐子 Agent 触发事件外键（触发事件必须属于父执行）
ALTER TABLE agenttrace.agent_runs
    ADD CONSTRAINT fk_agent_run_trigger_event
    FOREIGN KEY (parent_agent_run_id, trigger_event_id)
    REFERENCES agenttrace.agent_events (agent_run_id, id);

-- 每次执行最多一条 AGENT_SEALED
CREATE UNIQUE INDEX uq_agent_events_sealed
    ON agenttrace.agent_events (agent_run_id)
    WHERE event_type = 'AGENT_SEALED';

-- 5. 归档调度任务
CREATE TABLE agenttrace.archive_outbox (
    id              UUID PRIMARY KEY,
    entity_type     TEXT NOT NULL CHECK (entity_type IN ('agent_run', 'conversation_block', 'conversation')),
    conversation_id UUID NOT NULL REFERENCES agenttrace.conversations (id),
    agent_run_id    UUID NULL,
    seal_event_id   UUID NOT NULL,
    object_key      TEXT NOT NULL UNIQUE,
    state           TEXT NOT NULL DEFAULT 'PENDING'
                    CHECK (state IN ('PENDING', 'WAITING_DEPS', 'ARCHIVED', 'CONFLICT', 'FAILED')),
    attempt_count   INT NOT NULL DEFAULT 0 CHECK (attempt_count >= 0),
    next_retry_at   TIMESTAMPTZ NOT NULL,
    lease_until     TIMESTAMPTZ NULL,
    lease_owner     TEXT NULL,
    last_error      TEXT NULL,
    created_at      TIMESTAMPTZ NOT NULL,
    updated_at      TIMESTAMPTZ NOT NULL,
    UNIQUE (entity_type, seal_event_id),
    CHECK ((lease_owner IS NULL) = (lease_until IS NULL)),
    CONSTRAINT fk_outbox_agent_run
        FOREIGN KEY (conversation_id, agent_run_id)
        REFERENCES agenttrace.agent_runs (conversation_id, id),
    CONSTRAINT chk_outbox_entity_ref CHECK (
        (entity_type = 'agent_run' AND agent_run_id IS NOT NULL)
        OR
        (entity_type IN ('conversation_block', 'conversation') AND agent_run_id IS NULL)
    )
);

CREATE INDEX idx_archive_outbox_poll
    ON agenttrace.archive_outbox (state, next_retry_at)
    WHERE state IN ('PENDING', 'WAITING_DEPS', 'FAILED');

-- 6. 归档凭据（WORM 确认后只追加）
CREATE TABLE agenttrace.archive_receipts (
    id              UUID PRIMARY KEY,
    entity_type     TEXT NOT NULL CHECK (entity_type IN ('agent_run', 'conversation_block', 'conversation')),
    conversation_id UUID NOT NULL REFERENCES agenttrace.conversations (id),
    agent_run_id    UUID NULL,
    seal_event_id   UUID NOT NULL,
    object_key      TEXT NOT NULL UNIQUE,
    worm_bucket     TEXT NOT NULL,
    worm_version_id TEXT NOT NULL,
    content_length  BIGINT NOT NULL CHECK (content_length > 0),
    worm_etag       TEXT NULL,
    retention_mode  TEXT NOT NULL CHECK (retention_mode IN ('COMPLIANCE', 'GOVERNANCE')),
    retain_until    TIMESTAMPTZ NOT NULL,
    recorded_at     TIMESTAMPTZ NOT NULL,
    CONSTRAINT uq_receipt_entity_seal UNIQUE (entity_type, seal_event_id),
    CONSTRAINT fk_receipt_agent_run
        FOREIGN KEY (conversation_id, agent_run_id)
        REFERENCES agenttrace.agent_runs (conversation_id, id),
    CONSTRAINT chk_receipt_entity_ref CHECK (
        (entity_type = 'agent_run' AND agent_run_id IS NOT NULL)
        OR
        (entity_type IN ('conversation_block', 'conversation') AND agent_run_id IS NULL)
    )
);
