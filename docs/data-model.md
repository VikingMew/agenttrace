# AgentTrace V1 数据模型

设计稿，尚未实施。两层分别使用不可变头部和只追加的事件流。ConversationBlock 是同一对话中相邻两次分段边界之间的事件区间，不单独建表。计数器、视图指针、归档任务与凭据属于辅助数据。

## 字段约定

除标有 `NULL` 的字段外，字段均必填。各表的 `id` 为 UUID 主键。所有时间由 PostgreSQL 写入函数调用 `clock_timestamp()` 生成，统一按 UTC 展示。

两张事件表均包含以下字段。

| 字段 | PostgreSQL 类型 | 用途 |
|---|---|---|
| `id` | UUID | 事件标识 |
| `request_id` | UUID | 单条事件的幂等键，在所属链内唯一。重传复用，业务重试另取新值 |
| `event_type` | TEXT | 限定为对应层的事件类型 |
| `payload` | JSONB | 结构化事实与检索字段，包括计数、关联信息、模型用量等 |
| `raw` | BYTEA NULL | 采集边界收到或发出的原始字节，按原顺序保存 |
| `recorded_at` | TIMESTAMPTZ | 数据库记录时间 |

**原文以 `raw` 为准。** 外部输入、实际交付的回答、模型及工具交互保留原始正文，先捕获字节，再解析字段。不得从 JSONB 重新序列化来替代原件。纯内部事件没有外部原文时填 NULL，真实空正文保存为零长度字节串。不得把采集失败当成空正文。认证头、Cookie 和连接凭据排除在采集范围外。

同一事件包含请求和响应时，按请求、响应的顺序将原始字节拼接到 `raw`，在 `payload.parts` 中逐段记录方向、字节偏移、字节长度及媒体类型，确保可以无损分离。归档保留原字节及分段信息，核对时逐字节比较。

## Conversation 层

### 1. conversations

| 字段 | 类型 | 含义 |
|---|---|---|
| `id` | UUID | 当前对话链 ID |
| `root_conversation_id` | UUID | 引用根会话。根指向自身，子链继承父链的根 |
| `parent_conversation_id` | UUID NULL | 引用直接父会话，根为空 |
| `fork_after_event_id` | UUID NULL | 引用父会话的分段结束事件，根为空 |
| `created_by` | UUID | 发起主体 |
| `actor_type` | TEXT | 发起主体类型 |
| `created_at` | TIMESTAMPTZ | 创建时间 |

子链必须同时提供父会话与分叉事件。读取继承历史时，沿父链逐级回溯，每级只取到指定边界并包含该边界。子链从 1 开始编号，不复制父链事件。父链后续操作不会改变子链上下文。

### 2. conversation_events

除公共事件字段外，增加以下字段。

| 字段 | 类型 | 含义 |
|---|---|---|
| `conversation_id` | UUID | 引用 conversations.id |
| `seq_no` | BIGINT | 当前对话链内从 1 连续递增，跨 Block 不重置 |
| `agent_run_id` | UUID NULL | 仅 AGENT_RUN_LINKED 必填，其他类型为空 |
| `actor_id` | UUID | 本次操作的实际主体 |
| `actor_type` | TEXT | 用户、Agent 或系统 |

| 事件 | 记录与约束 |
|---|---|
| `USER_INPUT` | 开启一段，保存用户输入。前一段未结束时禁止再开一段 |
| `AGENT_RUN_LINKED` | 在当前段挂载一次执行，以 seq_no 确定挂载顺序 |
| `HUMAN_INTERVENTION` | 记录人工审批、确认或覆盖的对象、决定和理由 |
| `ASSISTANT_OUTPUT` | 保存实际交付给用户的内容，即使与模型输出不同 |
| `CONVERSATION_BLOCK_ENDED` | 关闭当前段，保存 first_seq_no、last_seq_no、agent_count 和 last_agent_run_id。末号包含本事件。最后一个 Agent 按挂载顺序确定，无挂载时为 NULL |
| `CONVERSATION_CLOSED` | 仅在没有开放段时追加，记录 total_events 和 last_seq_no，均含自身。此后原链拒绝追加，既有分段边界仍可分叉 |

例如父链 A 的第 5、11 条是分段结束事件。B 从 A 的第 5 条分叉时，只继承 A 的 1–5，随后接 B 自身的 1、2、3 等事件。重新生成第二段时沿用第一段的结束边界，在新链重放第二段输入。首段之前没有合法边界，V1 暂定首段重做时新建根会话。

## Agent 层

### 3. agent_runs

| 字段 | 类型 | 含义 |
|---|---|---|
| `id` | UUID | 一次执行的唯一标识 |
| `conversation_id` | UUID | 引用直接挂载该执行的对话 |
| `agent_name`、`agent_version` | TEXT | 执行时的 Agent 名称和版本 |
| `model_provider`、`model_name` | TEXT | 初始模型供应商和模型名称 |
| `model_params` | JSONB | 初始模型参数 |
| `config_snapshot` | JSONB | 执行开始时的系统提示词、工具清单及版本 |
| `started_by`、`started_by_type` | UUID、TEXT | 发起主体及类型 |
| `started_at` | TIMESTAMPTZ | 执行开始的记录时间 |
| `parent_agent_run_id` | UUID NULL | 子 Agent 引用发起它的父执行 |
| `trigger_event_id` | UUID NULL | 子 Agent 引用父执行中触发本次运行的事件 |

子执行两个引用同时填写，触发事件必须属于同一对话中已挂载的父执行。子执行拥有独立的线性事件流。头部不存可变状态，模型切换也不改写初始配置。

### 4. agent_events

除公共事件字段外，增加以下字段。

| 字段 | 类型 | 含义 |
|---|---|---|
| `agent_run_id` | UUID | 引用 agent_runs.id |
| `step_no` | BIGINT | 当前执行内从 1 连续递增 |
| `call_id` | TEXT NULL | 调用关联键，配对并行调用及其结果。每次重试使用新调用 ID |

| 事件 | 记录与约束 |
|---|---|
| `AGENT_STARTED` | 仅允许出现在第 1 步，且第 1 步必须为该事件 |
| `LLM_CALL` | 实际供应商、模型、参数、用量、耗时和请求响应原文。只保存接口实际返回的内容 |
| `TOOL_CALL`、`TOOL_RESULT` | 同一执行内以 call_id 配对，记录工具名、入参、出参、耗时及退出状态 |
| `ERROR` | 记录错误及相关调用，允许后续重试 |
| `RETRY` | 记录前次调用 ID、重试原因及本次调用 ID |
| `MODEL_SWITCH` | 记录切换前后的模型及原因 |
| `AGENT_SEALED` | 唯一末条事件。payload.outcome 为 completed、failed 或 cancelled。first_step_no 为 1，last_step_no 和 total_steps 均等于本事件的 step_no |

## PostgreSQL 写入约束

1. **分叉与分段。** 用复合外键校验分叉事件归属，触发器核查类型为 CONVERSATION_BLOCK_ENDED。分段结束时锁定对话计数器，检查本段每条挂载均已封口，按挂载记录生成计数和末次执行 ID。
2. **唯一封口。** 对 agent_events 建立条件为 `event_type = 'AGENT_SEALED'` 的 agent_run_id 部分唯一索引。对 CONVERSATION_CLOSED 按 conversation_id 同样限制。触发器拒绝封口后的新写入。
3. **连续编号与幂等。** 强制 `UNIQUE (conversation_id, seq_no)` 和 `UNIQUE (agent_run_id, step_no)`。同一事务内锁定父级计数器、按链检查 request_id、分配上一号加一并插入。重复请求内容相同则返回原记录，内容冲突则拒绝。失败整体回滚，不使用 SEQUENCE 或 IDENTITY 分配业务序号。
4. **保护历史。** 应用角色只可调用受控函数。撤销核心表的直接 INSERT、UPDATE、DELETE、TRUNCATE 权限，使用保护触发器拒绝改删和清空。pgAudit 日志外发至独立 WORM。
5. **挂载一致。** 以复合外键匹配执行 ID 与 conversation_id，对非空 agent_run_id 建唯一索引。同一事务创建执行头、挂载事件与 AGENT_STARTED。提交前检查每次执行恰有一次挂载。复合外键引用端的目标列组合均建立对应唯一约束。
6. **并发互斥。** 同一条链的追加和封口先取得同一计数器行锁，再检查最新封口记录。需要同时锁两层时先锁 Conversation，再锁 Agent。并发冲突导致事务中止时使用原请求键重试。

Agent 封口、Block 分段结束和 Conversation 关闭各自与归档任务同事务写入。归档回执独立追加，不向已关闭的链补写事件。归档流程及验证边界见 [V1 完整性设计](../README.md#v1-如何保护和核对记录)。
