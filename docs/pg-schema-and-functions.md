# AgentTrace V1 PostgreSQL 物理设计

本文件将 [V1 数据模型](data-model.md) 与 [完整性设计](../README.md#v1-如何保护和核对记录) 细化为可落地的 PostgreSQL 表结构、约束、触发器、角色权限、受控写入函数与 `pgAudit` 关联方案。

## 1. Schema 与表分类

所有对象统一放在 `agenttrace` Schema 下，共六张表，分为五张只追加的审计事实表和一张可更新的运行控制表：

| 分类 | 表名 | 写入模式 | 说明 |
| --- | --- | --- | --- |
| 审计事实表 | `conversations` | 只追加（INSERT） | 对话链不可变头部 |
| 审计事实表 | `conversation_events` | 只追加（INSERT） | 对话层事件流 |
| 审计事实表 | `agent_runs` | 只追加（INSERT） | Agent 执行不可变头部 |
| 审计事实表 | `agent_events` | 只追加（INSERT） | Agent 执行层事件流 |
| 审计事实表 | `archive_receipts` | 只追加（INSERT） | WORM 确认后的固定版本归档凭据 |
| 运行控制表 | `archive_outbox` | 状态流转 | 封口事务同事务写入的归档任务（Transactional Outbox） |

> 审计事实表均挂载 `BEFORE UPDATE OR DELETE OR TRUNCATE` 保护触发器；`archive_receipts` 同样属于不可变审计证据。

## 2. 物理表与约束

### 2.1 核心审计事实表

```sql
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
```

### 2.2 辅助控制表与归档表

```sql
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
```

### 2.3 状态推导视图

遵循 [README](../README.md#5-封口后立即归档到-worm)“根据记录推导状态”的要求，不在核心表保存可变状态列，而是提供只读视图：

- `v_agent_run_status`：无 `AGENT_SEALED` → `OPEN`；有 `AGENT_SEALED` 无 `archive_receipts` → `SEALED`；有对应 `archive_receipts` → `ARCHIVED`。
- `v_conversation_block_status`：针对已产生 `CONVERSATION_BLOCK_ENDED` 的分段，按是否存在对应 `archive_receipts` 推导 `SEALED` / `ARCHIVED`；按 `seq_no` 倒序查找最近的 `USER_INPUT` 或 `CONVERSATION_BLOCK_ENDED`，若为前者，则另有一个从该输入开始的 `OPEN` 段。
- `v_conversation_status`：按是否存在 `CONVERSATION_CLOSED` 与对应 `archive_receipts` 推导 `OPEN` / `SEALED` / `ARCHIVED`。

另有 `archive_health` 按封口类型聚合等待数量、最老等待秒数和历史最大归档延迟。

## 3. 保护触发器与数据库级不变量

即使未来有高权限维护误操作，触发器也应兜底阻止破坏完整性不变量：

| 触发器 | 挂接表与时机 | 校验内容 |
| --- | --- | --- |
| `trg_forbid_mutation` | 5 张审计事实表 `BEFORE UPDATE OR DELETE OR TRUNCATE` | 一律 `RAISE EXCEPTION` 拒绝改删与清空 |
| `trg_conv_validate_fork` | `conversations` `BEFORE INSERT` | 若为子链：校验 `fork_after_event_id` 的 `event_type = 'CONVERSATION_BLOCK_ENDED'`，且 `root_conversation_id` 等于父链的 `root_conversation_id` |
| `trg_conv_event_guard` | `conversation_events` `BEFORE INSERT` | 拒绝在已存在 `CONVERSATION_CLOSED` 的对话中写入；拒绝 `seq_no` 不连续 |
| `trg_agent_event_guard` | `agent_events` `BEFORE INSERT` | 拒绝在已存在 `AGENT_SEALED` 的执行中写入；拒绝 `step_no` 不连续 |
| `trg_agent_run_must_be_mounted` | `agent_runs` `AFTER INSERT`（`DEFERRABLE INITIALLY DEFERRED`） | 提交前检查每条 `agent_runs` 在 `conversation_events` 中恰有一条 `AGENT_RUN_LINKED`，且在 `agent_events` 中恰有一条 `step_no = 1` 的 `AGENT_STARTED` |
| `trg_validate_redo` | `conversations` 插入前 | 重做来源必须是另一会话的首段结束事件，只有根会话允许填写 |
| `trg_validate_archive_source` | 两张归档表插入前 | 按[归档协议](worm-archival-and-verification.md#11-固定对象键object-key)核对类型、封口事件、对话、执行和对象键。仅执行封口填写执行 ID |
| `trg_outbox_guard` | `archive_outbox` 更新前 | 禁止更改任务 ID、封口来源、对象键与创建时间 |

## 4. 角色与最小权限隔离

| 角色 | 职责 | 表权限 | 函数权限 |
| --- | --- | --- | --- |
| `agenttrace_owner` | Schema/表/函数所有者（仅迁移使用，禁止应用登录） | 全部 DDL/DML | 全部 |
| `agenttrace_app` | Agent 应用接入账号（连接池使用） | 核心表仅 `SELECT`（或仅通过只读函数/视图读）；撤销全部 `INSERT/UPDATE/DELETE/TRUNCATE` | 仅 `EXECUTE` 业务写入与查询函数 |
| `agenttrace_archiver` | WORM 归档 Worker | 五张审计事实表仅 `SELECT`；无直接写表权限 | 仅 `EXECUTE` Outbox 补建、领取、状态更新与 `record_archive_receipt` 函数 |
| `agenttrace_verifier` | 独立核对与导出账号 | 五张审计事实表与状态视图仅 `SELECT` | 仅 `EXECUTE` 只读查询函数（可选） |

所有受控写入函数均声明为 `SECURITY DEFINER SET search_path = pg_catalog, agenttrace, pg_temp`，由 `agenttrace_owner` 拥有，并显式 `REVOKE ALL ON FUNCTION ... FROM PUBLIC`。

## 5. 受控写入函数与并发协议

### 5.1 统一规则

1. **统一时间戳**：所有 `created_at` / `started_at` / `recorded_at` 在函数内部由 `clock_timestamp()` 生成，禁止调用方传入。
2. **锁与编号**：在 READ COMMITTED 下单独执行 `SELECT ... FOR NO KEY UPDATE` 锁定所属头部行。`FOR NO KEY UPDATE` 在并发追加/封口之间保持完全互斥，同时兼容外键插入隐式获取的 `FOR KEY SHARE`（避免阻塞 `fork_conversation`、`archive_outbox`、`archive_receipts` 写入或引发跨表死锁）。跨层先锁 `conversations`，再按祖先到后代、同级 UUID 升序锁 `agent_runs`。锁后用后续语句先检查幂等、再检查封口状态，按链取 `COALESCE(MAX(seq_no), 0) + 1` 或 `COALESCE(MAX(step_no), 0) + 1`。持锁插入至事务结束，回滚不占号。锁定头部不改写头部。
3. **无哈希链的幂等校验**：
   - 追加事件时，先按 `(conversation_id, request_id)` 或 `(agent_run_id, request_id)` 查询已存在记录（先查重、后判封口，已成功的请求在封口后重传仍返回原结果）。
   - 若已存在：逐字段比对业务输入（`event_type`、`payload`、`raw IS NOT DISTINCT FROM`、`actor_id`/`actor_type`/`call_id` 等，不含 `recorded_at` 与 `id`）。完全一致则返回原记录；任一字段不同则抛出固定 SQLSTATE（如 `AT001` / `idempotency_conflict`），拒绝写入。
4. **首段与状态机约束**：
   - 无开放段且未关闭时：只允许 `USER_INPUT`（开启新段）或 `CONVERSATION_CLOSED`（关闭对话）。
   - 存在开放段时：允许 `AGENT_RUN_LINKED`、`HUMAN_INTERVENTION`、`RECOVERY_STARTED`、`ASSISTANT_OUTPUT`、`CONVERSATION_BLOCK_ENDED`；禁止再次 `USER_INPUT` 或直接 `CONVERSATION_CLOSED`。
   - 对话已关闭时：拒绝所有事件追加；但仍允许其他请求从本对话已有的 `CONVERSATION_BLOCK_ENDED` 事件分叉。

### 5.2 函数清单

下列参数名描述业务含义，按位置调用，实际 SQL 定义见[迁移 0003](../migrations/0003_controlled_functions.sql)。`p_agent_meta` 为单个 JSONB 对象。对话事件中的 USER_INPUT 传空段标识，其余传目标输入事件 ID。所有 Agent 事件均保存当次主体。SQLSTATE 映射见[运行手册](operations.md)。


| 函数名 | 锁目标 | 核心事务步骤 |
| --- | --- | --- |
| `create_root_conversation(p_conversation_id, p_created_by, p_actor_type, p_redo_of_event_id)` | 新主键 | 创建根会话，首段重做时校验 `redo_of_event_id` 指向另一会话的首段结束事件，不继承历史（V1 不内置鉴权） |
| `fork_conversation(p_conversation_id, p_parent_conversation_id, p_fork_after_event_id, p_created_by, p_actor_type)` | 读取不可变父事件 | 核验分段结束边界，继承根 ID，创建子链。客户端自行选择当前分支 |
| `append_conversation_event(p_conversation_id, p_request_id, p_event_type, p_actor_id, p_actor_type, p_payload, p_raw, p_input_event_id)` | 对话头 | 按段状态追加 USER_INPUT、HUMAN_INTERVENTION 或 ASSISTANT_OUTPUT |
| `start_agent_run(p_conversation_id, p_link_request_id, p_start_request_id, p_agent_meta, p_parent_agent_run_id, p_trigger_event_id, p_link_payload, p_start_payload, p_start_raw, p_input_event_id, p_actor_id, p_actor_type)` | 对话头、可选父执行头 | 匹配当前段输入 ID，核对父执行同段且开放、触发事件归属正确；由服务端生成执行 ID，原子插入执行头、挂载与首事件（幂等重试复用已生成的执行 ID） |
| `append_agent_event(p_agent_run_id, p_request_id, p_event_type, p_call_id, p_payload, p_raw, p_actor_id, p_actor_type)` | 执行头 | 仅开放执行可追加模型、工具、错误、重试或模型切换事件 |
| `seal_agent_run(p_agent_run_id, p_request_id, p_outcome, p_extra_payload, p_raw, p_actor_id, p_actor_type)` | 对话头、本执行头及直接子执行头（按 UUID 升序） | 校验直接子执行全部封口后追加 AGENT_SEALED，填充终态和步数 |
| `end_conversation_block(p_conversation_id, p_request_id, p_actor_id, p_actor_type, p_extra_payload, p_input_event_id)` | 对话头、本段执行头（祖先到后代、同级 UUID 升序） | 核实全部挂载已封口，按挂载顺序统计数量与末次执行，写入含起止序号的 CONVERSATION_BLOCK_ENDED |
| `recover_conversation_block(p_conversation_id, p_input_event_id, p_recovery_request_id, p_block_end_request_id, p_actor_id, p_actor_type, p_reason, p_outcome)` | 对话头、本段执行头（祖先到后代、同级 UUID 升序） | 按[中断恢复](data-model.md#中断恢复)核对段起点，以 `p_recovery_request_id` 记录接管并从叶到根封口未结束执行，再以 `p_block_end_request_id` 结束本段（V1 不内置鉴权） |
| `close_conversation(p_conversation_id, p_request_id, p_actor_id, p_actor_type, p_extra_payload)` | 对话头 | 无开放段时追加 CONVERSATION_CLOSED，记录含自身的总数与末号 |
| `rebuild_archive_tasks(p_limit)` | 任务唯一键 | 从三类封口事件补建同时缺少凭据和任务的记录，唯一键冲突跳过，保留已有调度状态 |
| `claim_archive_tasks(p_worker_id, p_limit, p_lease_seconds)` | 到期任务行 | 用 FOR UPDATE SKIP LOCKED 领取未租用或租约已过期的 PENDING、WAITING_DEPS、FAILED 任务，设置租约并递增 attempt_count |
| `record_archive_receipt(p_outbox_id, p_worker_id, p_attempt_count, p_worm_bucket, p_worm_version_id, p_content_length, p_worm_etag, p_retention_mode, p_retain_until)` | 任务行 | 回读成功后按任务来源插入凭据并置 ARCHIVED。已有凭据一致则返回，冲突则拒绝 |
| `mark_archive_task_retry_or_conflict(p_outbox_id, p_worker_id, p_attempt_count, p_state, p_next_retry_at, p_error)` | 任务行 | 设置 WAITING_DEPS、FAILED 或 CONFLICT，记录错误码与退避时间。冲突须人工排查 |

前九个函数供应用调用（业务鉴权由外部接入方负责），后四个仅供归档进程调用。创建会话按目标 ID 幂等，其余业务事件遵守[幂等比对](data-model.md#幂等比对)。仅切换视图或回滚查看时无需调用写入函数。

每条 AGENT_SEALED、CONVERSATION_BLOCK_ENDED、CONVERSATION_CLOSED 都在同一事务中插入一条 PENDING 任务并调用 `pg_notify`，包括恢复时批量产生的封口。初次任务立即到期。领取事务先提交，再访问 WORM。回写前锁定任务并核验任务 ID、领取者、领取次数和未过期租约，防止旧 Worker 覆盖结果。完成或退出本次尝试时清空租约。凭据直接关联封口事件，实体状态不依赖任务行。

## 6. pgAudit 与连接池操作关联设计

为满足 [21 CFR Part 11 对照](postgresql-part11.md) 中“共用连接池账号时关联实际操作者、Agent、执行链和请求标识”的要求：

1. **事务内上下文注入**：Rust 数据访问层在开启每个数据库事务后、调用受控函数前，通过单条 SQL 执行事务级本地配置（单次网络往返，提交/回滚后自动失效，不泄漏给连接池下一次复用）：
   ```sql
   -- $1: request_id (UUID), $2: actor_id (UUID), $3: trace_entity_id (UUID)
   SELECT
       set_config('application_name', 'at:' || $1::text, true),
       set_config('agenttrace.actor_id', $2::text, true),
       set_config('agenttrace.request_id', $1::text, true),
       set_config('agenttrace.trace_entity_id', $3::text, true);
   ```
2. **pgAudit 策略**：
   - `pgaudit.log = 'ddl, role, write, function'`（核心表变更、权限/结构变更及受控函数调用均留痕）。
   - `pgaudit.log_parameter = off`（避免把可能包含业务敏感内容的 `raw` 字节直接打入数据库文本审计日志，与 [组件选型](postgresql-part11.md)“控制敏感参数的记录范围”一致）。
   - `log_line_prefix` 包含 `%m %c %p %x %u %d %a`，结合 `txid_current()` 与受控函数内可选记录的轻量审计日志，可实现数据库层操作日志与业务 `request_id`/`actor_id` 的精确交叉定位。
   - PostgreSQL / pgAudit 日志流独立外发至 WORM 存储，与 Trace 归档桶分离权限。
