# AgentTrace V1 PostgreSQL 物理设计

设计稿，尚未实施。本文件将 [V1 数据模型](data-model.md) 与 [完整性设计](../README.md#v1-如何保护和核对记录) 细化为可落地的 PostgreSQL 表结构、约束、触发器、角色权限、受控写入函数与 `pgAudit` 关联方案。

## 1. Schema 与表分类

所有对象统一放在 `agenttrace` Schema 下，按不可变性分为两类：

| 分类 | 表名 | 写入模式 | 说明 |
| --- | --- | --- | --- |
| 审计事实表 | `conversations` | 只追加（INSERT） | 对话链不可变头部 |
| 审计事实表 | `conversation_events` | 只追加（INSERT） | 对话层事件流 |
| 审计事实表 | `agent_runs` | 只追加（INSERT） | Agent 执行不可变头部 |
| 审计事实表 | `agent_events` | 只追加（INSERT） | Agent 执行层事件流 |
| 审计事实表 | `archive_receipts` | 只追加（INSERT） | WORM 确认后的固定版本归档凭据 |
| 运行控制表 | `conversation_counters` | 行锁更新 | 维护对话链 `last_seq_no`、当前开放段状态与关闭标记 |
| 运行控制表 | `agent_run_counters` | 行锁更新 | 维护单次执行 `last_step_no` 与封口标记 |
| 运行控制表 | `conversation_views` | 可变更新 | 记录每个根会话当前的视图指针，不影响历史链 |
| 运行控制表 | `archive_outbox` | 状态流转 | 封口事务同事务写入的归档任务（Transactional Outbox） |

> 审计事实表均挂载 `BEFORE UPDATE OR DELETE OR TRUNCATE` 保护触发器；`archive_receipts` 同样属于不可变审计证据。

## 2. 物理表与约束草案

### 2.1 核心审计事实表

```sql
CREATE SCHEMA IF NOT EXISTS agenttrace;

-- 1. 对话链头部
CREATE TABLE agenttrace.conversations (
    id                     UUID PRIMARY KEY,
    root_conversation_id   UUID NOT NULL REFERENCES agenttrace.conversations (id),
    parent_conversation_id UUID NULL REFERENCES agenttrace.conversations (id),
    fork_after_event_id    UUID NULL,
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
    )
);

-- 补齐 conversations -> conversation_events 复合外键（校验分叉事件归属父会话）
ALTER TABLE agenttrace.conversations
    ADD CONSTRAINT fk_conv_fork_event
    FOREIGN KEY (parent_conversation_id, fork_after_event_id)
    REFERENCES agenttrace.conversation_events (conversation_id, id);

-- 每次 Agent 运行全局只能挂载一次；每条对话最多关闭一次
CREATE UNIQUE INDEX uq_conv_events_agent_run
    ON agenttrace.conversation_events (agent_run_id)
    WHERE agent_run_id IS NOT NULL;

CREATE UNIQUE INDEX uq_conv_events_closed
    ON agenttrace.conversation_events (conversation_id)
    WHERE event_type = 'CONVERSATION_CLOSED';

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
-- 5. 对话计数器（并发互斥锁靶点）
CREATE TABLE agenttrace.conversation_counters (
    conversation_id         UUID PRIMARY KEY REFERENCES agenttrace.conversations (id),
    last_seq_no             BIGINT NOT NULL DEFAULT 0 CHECK (last_seq_no >= 0),
    open_block_first_seq_no BIGINT NULL CHECK (open_block_first_seq_no IS NULL OR open_block_first_seq_no >= 1),
    is_closed               BOOLEAN NOT NULL DEFAULT FALSE,
    CONSTRAINT chk_conv_counter_closed_no_open_block CHECK (
        NOT is_closed OR open_block_first_seq_no IS NULL
    )
);

-- 6. Agent 计数器（并发互斥锁靶点）
CREATE TABLE agenttrace.agent_run_counters (
    agent_run_id UUID PRIMARY KEY REFERENCES agenttrace.agent_runs (id),
    last_step_no BIGINT NOT NULL DEFAULT 0 CHECK (last_step_no >= 0),
    is_sealed    BOOLEAN NOT NULL DEFAULT FALSE
);

-- 7. 当前视图指针（纯运行控制数据，切换分支/回滚视图时更新）
CREATE TABLE agenttrace.conversation_views (
    root_conversation_id   UUID PRIMARY KEY REFERENCES agenttrace.conversations (id),
    active_conversation_id UUID NOT NULL REFERENCES agenttrace.conversations (id),
    updated_by             UUID NOT NULL,
    updated_by_type        TEXT NOT NULL CHECK (updated_by_type IN ('user', 'agent', 'system')),
    updated_at             TIMESTAMPTZ NOT NULL
);

-- 8. 归档任务 Outbox（封口同事务写入）
CREATE TABLE agenttrace.archive_outbox (
    id              UUID PRIMARY KEY,
    entity_type     TEXT NOT NULL CHECK (entity_type IN ('agent_run', 'conversation_block', 'conversation')),
    conversation_id UUID NOT NULL REFERENCES agenttrace.conversations (id),
    agent_run_id    UUID NULL REFERENCES agenttrace.agent_runs (id),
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
    CONSTRAINT chk_outbox_entity_ref CHECK (
        (entity_type = 'agent_run' AND agent_run_id IS NOT NULL)
        OR
        (entity_type IN ('conversation_block', 'conversation') AND agent_run_id IS NULL)
    )
);

CREATE INDEX idx_archive_outbox_poll
    ON agenttrace.archive_outbox (state, next_retry_at)
    WHERE state IN ('PENDING', 'WAITING_DEPS', 'FAILED');

-- 9. 归档凭据（WORM 确认后只追加）
CREATE TABLE agenttrace.archive_receipts (
    id              UUID PRIMARY KEY,
    outbox_id       UUID NOT NULL UNIQUE REFERENCES agenttrace.archive_outbox (id),
    entity_type     TEXT NOT NULL CHECK (entity_type IN ('agent_run', 'conversation_block', 'conversation')),
    conversation_id UUID NOT NULL REFERENCES agenttrace.conversations (id),
    agent_run_id    UUID NULL REFERENCES agenttrace.agent_runs (id),
    seal_event_id   UUID NOT NULL,
    object_key      TEXT NOT NULL UNIQUE,
    worm_bucket     TEXT NOT NULL,
    worm_version_id TEXT NOT NULL,
    content_length  BIGINT NOT NULL CHECK (content_length > 0),
    worm_etag       TEXT NULL,
    retention_mode  TEXT NOT NULL CHECK (retention_mode IN ('COMPLIANCE', 'GOVERNANCE')),
    retain_until    TIMESTAMPTZ NOT NULL,
    recorded_at     TIMESTAMPTZ NOT NULL,
    CONSTRAINT uq_receipt_entity_seal UNIQUE (entity_type, seal_event_id)
);
```

### 2.3 状态推导视图

遵循 [README](../README.md#5-封口后立即归档到-worm)“根据记录推导状态”的要求，不在核心表保存可变状态列，而是提供只读视图：

- `v_agent_run_status`：无 `AGENT_SEALED` → `OPEN`；有 `AGENT_SEALED` 无 `archive_receipts` → `SEALED`；有对应 `archive_receipts` → `ARCHIVED`。
- `v_conversation_block_status`：针对已产生 `CONVERSATION_BLOCK_ENDED` 的分段，按是否存在对应 `archive_receipts` 推导 `SEALED` / `ARCHIVED`；若 `conversation_counters.open_block_first_seq_no IS NOT NULL`，表示存在 `OPEN` 段。
- `v_conversation_status`：按是否存在 `CONVERSATION_CLOSED` 与对应 `archive_receipts` 推导 `OPEN` / `SEALED` / `ARCHIVED`。

## 3. 保护触发器与数据库级不变量

即使未来有高权限维护误操作，触发器也应兜底阻止破坏完整性不变量：

| 触发器 | 挂接表与时机 | 校验内容 |
| --- | --- | --- |
| `trg_forbid_mutation` | 5 张审计事实表 `BEFORE UPDATE OR DELETE OR TRUNCATE` | 一律 `RAISE EXCEPTION` 拒绝改删与清空 |
| `trg_conv_validate_fork` | `conversations` `BEFORE INSERT` | 若为子链：校验 `fork_after_event_id` 的 `event_type = 'CONVERSATION_BLOCK_ENDED'`，且 `root_conversation_id` 等于父链的 `root_conversation_id` |
| `trg_conv_event_guard` | `conversation_events` `BEFORE INSERT` | 拒绝在已存在 `CONVERSATION_CLOSED` 的对话中写入；拒绝 `seq_no` 不连续 |
| `trg_agent_event_guard` | `agent_events` `BEFORE INSERT` | 拒绝在已存在 `AGENT_SEALED` 的执行中写入；拒绝 `step_no` 不连续 |
| `trg_agent_run_must_be_mounted` | `agent_runs` `AFTER INSERT`（`DEFERRABLE INITIALLY DEFERRED`） | 提交前检查每条 `agent_runs` 在 `conversation_events` 中恰有一条 `AGENT_RUN_LINKED`，且在 `agent_events` 中恰有一条 `step_no = 1` 的 `AGENT_STARTED` |
| `trg_conv_view_same_root` | `conversation_views` `BEFORE INSERT OR UPDATE` | 校验 `active_conversation_id` 对应的 `root_conversation_id` 等于主键 `root_conversation_id` |

## 4. 角色与最小权限隔离

| 角色 | 职责 | 表权限 | 函数权限 |
| --- | --- | --- | --- |
| `agenttrace_owner` | Schema/表/函数所有者（仅迁移使用，禁止应用登录） | 全部 DDL/DML | 全部 |
| `agenttrace_app` | Agent 应用接入账号（连接池使用） | 核心表仅 `SELECT`（或仅通过只读函数/视图读）；撤销全部 `INSERT/UPDATE/DELETE/TRUNCATE` | 仅 `EXECUTE` 业务写入与查询函数 |
| `agenttrace_archiver` | WORM 归档 Worker | 审计表与 `archive_receipts` 仅 `SELECT`；无核心表写权限 | 仅 `EXECUTE` Outbox 领取、状态更新与 `record_archive_receipt` 函数 |
| `agenttrace_verifier` | 独立核对与导出账号 | 审计表、`archive_receipts`、状态视图仅 `SELECT` | 仅 `EXECUTE` 只读查询函数（可选） |

所有受控写入函数均声明为 `SECURITY DEFINER SET search_path = agenttrace, pg_catalog`，由 `agenttrace_owner` 拥有，并显式 `REVOKE ALL ON FUNCTION ... FROM PUBLIC`。

## 5. 受控写入函数与并发协议

### 5.1 统一规则

1. **统一时间戳**：所有 `created_at` / `started_at` / `recorded_at` 在函数内部由 `clock_timestamp()` 生成，禁止调用方传入。
2. **固定加锁顺序**：需要同时锁两层时，**必须先 `SELECT ... FOR UPDATE` 锁定 `conversation_counters`，再锁定 `agent_run_counters`**，杜绝跨层死锁。
3. **无哈希链的幂等校验**：
   - 追加事件时，先按 `(conversation_id, request_id)` 或 `(agent_run_id, request_id)` 查询已存在记录。
   - 若已存在：逐字段比对业务输入（`event_type`、`payload`、`raw IS NOT DISTINCT FROM`、`actor_id`/`actor_type`/`call_id` 等，不含 `recorded_at` 与 `id`）。完全一致则返回原记录；任一字段不同则抛出固定 SQLSTATE（如 `P0002` / `idempotency_conflict`），拒绝写入。
4. **首段与状态机约束**：
   - 无开放段（`open_block_first_seq_no IS NULL`）且未关闭时：只允许 `USER_INPUT`（开启新段）或 `CONVERSATION_CLOSED`（关闭对话）。
   - 存在开放段（`open_block_first_seq_no IS NOT NULL`）时：允许 `AGENT_RUN_LINKED`、`HUMAN_INTERVENTION`、`ASSISTANT_OUTPUT`、`CONVERSATION_BLOCK_ENDED`；禁止再次 `USER_INPUT` 或直接 `CONVERSATION_CLOSED`。
   - 对话已关闭（`is_closed = TRUE`）时：拒绝所有事件追加；但仍允许其他请求从本对话已有的 `CONVERSATION_BLOCK_ENDED` 事件分叉。

### 5.2 函数清单

| 函数名 | 锁目标 | 核心事务步骤 |
| --- | --- | --- |
| `create_root_conversation(p_conversation_id, p_created_by, p_actor_type)` | 无（新主键） | 插入 `conversations`（`root = id`）、初始化 `conversation_counters`、初始化 `conversation_views`；若 `p_conversation_id` 已存在且字段一致则幂等返回，冲突报错 |
| `fork_conversation(p_conversation_id, p_parent_conversation_id, p_fork_after_event_id, p_created_by, p_actor_type, p_switch_view)` | 读父分叉事件 | 校验父事件为 `CONVERSATION_BLOCK_ENDED`，继承 `root_conversation_id`，插入 `conversations` 与 `conversation_counters`；按需更新 `conversation_views` |
| `append_conversation_event(p_conversation_id, p_request_id, p_event_type, p_actor_id, p_actor_type, p_payload, p_raw)` | `conversation_counters` | 适用于 `USER_INPUT` / `HUMAN_INTERVENTION` / `ASSISTANT_OUTPUT`；查幂等 → 校验未关闭及段状态机 → 递增 `last_seq_no`（若 `USER_INPUT` 则置 `open_block_first_seq_no = new_seq`）→ 插入事件 |
| `start_agent_run(p_conversation_id, p_agent_run_id, p_link_request_id, p_start_request_id, p_agent_meta..., p_parent_agent_run_id, p_trigger_event_id, p_link_payload, p_start_payload, p_start_raw)` | 先锁 `conversation_counters`（若有父 Agent 再锁父 `agent_run_counters`） | 单事务内：查 `p_link_request_id` 幂等 → 校验存在开放段 → 若为子 Agent 校验父执行同属本对话且触发事件有效 → 插入 `agent_runs`、`agent_run_counters(last_step_no=1)` → 插入 `AGENT_RUN_LINKED` → 插入 `step_no=1` 的 `AGENT_STARTED` |
| `append_agent_event(p_agent_run_id, p_request_id, p_event_type, p_call_id, p_payload, p_raw)` | `agent_run_counters` | 适用于 `LLM_CALL` / `TOOL_CALL` / `TOOL_RESULT` / `ERROR` / `RETRY` / `MODEL_SWITCH`；查幂等 → 校验未封口 → 递增 `last_step_no` → 插入事件 |
| `seal_agent_run(p_agent_run_id, p_request_id, p_outcome, p_extra_payload, p_raw)` | `agent_run_counters` | 查幂等 → 校验未封口 → 递增 `last_step_no` 并置 `is_sealed = TRUE` → 写入 `AGENT_SEALED`（服务端填充 `first_step_no=1`, `last_step_no`, `total_steps`, `outcome`）→ 同事务写入 `archive_outbox(entity_type='agent_run')` |
| `end_conversation_block(p_conversation_id, p_request_id, p_actor_id, p_actor_type, p_extra_payload)` | 先锁 `conversation_counters`，再按 `agent_run_id` 升序锁定本段所有 `agent_run_counters` | 查幂等 → 校验存在开放段 → 校验本段内所有挂载的 Agent 均 `is_sealed = TRUE` → 统计 `agent_count` 与按 `seq_no` 最大的 `last_agent_run_id` → 递增 `last_seq_no` 并清空 `open_block_first_seq_no` → 写入 `CONVERSATION_BLOCK_ENDED` → 同事务写入 `archive_outbox(entity_type='conversation_block')` |
| `close_conversation(p_conversation_id, p_request_id, p_actor_id, p_actor_type, p_extra_payload)` | `conversation_counters` | 查幂等 → 校验未关闭且无开放段 → 递增 `last_seq_no` 并置 `is_closed = TRUE` → 写入 `CONVERSATION_CLOSED`（填充 `total_events`, `last_seq_no`）→ 同事务写入 `archive_outbox(entity_type='conversation')` |
| `switch_conversation_view(p_root_conversation_id, p_target_conversation_id, p_actor_id, p_actor_type)` | `conversation_views` | 校验目标对话属于该根会话，更新当前视图指针与 `clock_timestamp()` |
| `claim_archive_tasks(p_worker_id, p_limit, p_lease_seconds)` | `archive_outbox` (`SKIP LOCKED`) | 领取到期任务并写入 `lease_until`、`lease_owner` |
| `record_archive_receipt(p_outbox_id, p_worm_bucket, p_worm_version_id, p_content_length, p_worm_etag, p_retention_mode, p_retain_until)` | `archive_outbox` | 校验任务存在且未归档（已归档且凭据一致则幂等返回，不一致报错）→ 插入 `archive_receipts` → 更新 `archive_outbox.state = 'ARCHIVED'` |
| `mark_archive_task_retry_or_conflict(p_outbox_id, p_state, p_next_retry_at, p_error)` | `archive_outbox` | 记录 `WAITING_DEPS` / `FAILED` / `CONFLICT` 及退避时间，不修改任何审计表 |

> **子 Agent 封口顺序说明**：`end_conversation_block` 按 `agent_run_id` 升序锁本段全部 `agent_run_counters`（包括子 Agent，因其在同一对话中被挂载），避免与并发 `seal_agent_run` 死锁，同时保证所有子 Agent 均已封口后才允许结束当前段。父 Agent 发生 `failed` 或 `cancelled` 时允许先独立封口，但所在 ConversationBlock 必须等其已启动的子 Agent 全部封口后才能结束。

## 6. pgAudit 与连接池操作关联设计

为满足 [21 CFR Part 11 对照](postgresql-part11.md) 中“共用连接池账号时关联实际操作者、Agent、执行链和请求标识”的要求：

1. **事务内上下文注入**：Rust 数据访问层在开启每个数据库事务后、调用受控函数前，执行事务级本地配置（不泄漏给连接池下一次复用）：
   ```sql
   SELECT set_config('application_name', 'agenttrace-app/v1', true);
   SELECT set_config('agenttrace.actor_id', $1, true);
   SELECT set_config('agenttrace.request_id', $2, true);
   SELECT set_config('agenttrace.trace_entity_id', $3, true);
   ```
2. **pgAudit 策略**：
   - `pgaudit.log = 'ddl, role, write, function'`（核心表变更、权限/结构变更及受控函数调用均留痕）。
   - `pgaudit.log_parameter = off`（避免把可能包含业务敏感内容的 `raw` 字节直接打入数据库文本审计日志，与 [组件选型](postgresql-part11.md)“控制敏感参数的记录范围”一致）。
   - `log_line_prefix` 包含 `%m [%p] %u@%d tx=%x app=%a`，结合 `txid_current()` 与受控函数内可选记录的轻量审计日志，可实现数据库层操作日志与业务 `request_id`/`actor_id` 的精确交叉定位。
   - PostgreSQL / pgAudit 日志流独立外发至 WORM 存储，与 Trace 归档桶分离权限。
