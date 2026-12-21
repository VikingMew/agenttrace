# AgentTrace V1 数据模型

两层分别使用不可变头部和只追加的事件流。ConversationBlock 是同一对话中相邻两次分段边界之间的事件区间，不单独建表。V1 共六张表。四张核心表和 `archive_receipts` 只追加，仅 `archive_outbox` 允许更新调度状态。当前视图由客户端维护。

## 字段约定

除标有 `NULL` 的字段外，字段均必填。四张核心表的 `id` 为 UUID 主键。创建、执行和事件的记录时间由 PostgreSQL 写入函数调用 `clock_timestamp()` 生成，统一按 UTC 展示。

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
| `redo_of_event_id` | UUID NULL | 仅首段重做的新根填写，外键指向原会话首个 CONVERSATION_BLOCK_ENDED |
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
| `RECOVERY_STARTED` | 系统确认执行中断后，记录接管主体、请求号、原因和时间 |
| `ASSISTANT_OUTPUT` | 保存实际交付给用户的内容，即使与模型输出不同 |
| `CONVERSATION_BLOCK_ENDED` | 关闭当前段，保存 first_seq_no、last_seq_no、agent_count 和 last_agent_run_id。末号包含本事件。最后一个 Agent 按挂载顺序确定，无挂载时为 NULL |
| `CONVERSATION_CLOSED` | 仅在没有开放段时追加，记录 total_events 和 last_seq_no，均含自身。此后原链拒绝追加，既有分段边界仍可分叉 |

例如父链 A 的第 5、11 条是分段结束事件。B 从 A 的第 5 条分叉时，只继承 A 的 1–5，随后接 B 自身的 1、2、3 等事件。重新生成第二段时沿用第一段的结束边界，在新链重放第二段输入。首段之前没有合法边界，首段重做时新建根会话，强制填写 `redo_of_event_id`。数据库校验目标是另一会话的首段结束事件。连续重做逐次指向直接来源。该引用只供追溯，不继承上下文。V1 不内置鉴权与访问控制，来源读取权限由外部接入方自行负责。原段未结束时先收尾。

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
| `actor_id`、`actor_type` | UUID、TEXT | 当前事件的操作者，由调用方核验并声明，独立于执行发起者 |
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

1. **分叉与分段。** 用复合外键校验分叉事件归属，触发器核查类型为 CONVERSATION_BLOCK_ENDED。分段结束时锁定对话头部行，检查本段每条挂载均已封口，按挂载记录生成计数和末次执行 ID。
2. **唯一封口。** 对 agent_events 建立条件为 `event_type = 'AGENT_SEALED'` 的 agent_run_id 部分唯一索引。对 CONVERSATION_CLOSED 按 conversation_id 同样限制。触发器拒绝封口后的新写入。
3. **连续编号与幂等。** 强制 `UNIQUE (conversation_id, seq_no)` 和 `UNIQUE (agent_run_id, step_no)`。在 READ COMMITTED 事务中，先单独执行 `SELECT ... FOR NO KEY UPDATE` 锁住对应的 conversations 或 agent_runs 行（同锁互斥且不阻塞外键引用的 `FOR KEY SHARE`）。取得锁后用后续语句先查重、再检查封口并按当前链计算 `COALESCE(MAX(seq_no), 0) + 1` 或 `COALESCE(MAX(step_no), 0) + 1`，持锁插入至提交。重复请求内容相同则返回原记录，内容冲突则拒绝。失败整体回滚，不使用 SEQUENCE 或 IDENTITY 分配业务序号。
4. **保护历史。** 应用角色只可调用受控函数。撤销核心表的直接 INSERT、UPDATE、DELETE、TRUNCATE 权限，使用保护触发器拒绝改删和清空。pgAudit 日志外发至独立 WORM。
5. **挂载一致。** 以复合外键匹配执行 ID 与 conversation_id，对非空 agent_run_id 建唯一索引。同一事务创建执行头、挂载事件与 AGENT_STARTED。提交前检查每次执行恰有一次挂载。复合外键引用端的目标列组合均建立对应唯一约束。
6. **并发互斥。** 同一条链的追加和封口先取得同一头部行锁，再检查最新封口记录。需要同时锁两层时先锁 Conversation，再锁 Agent。并发冲突导致事务中止时使用原请求键重试。

Agent 封口、Block 分段结束和 Conversation 关闭各自产生可独立归档的封口事件。归档回执独立追加，不向已关闭的链补写事件。归档流程及验证边界见 [V1 完整性设计](../README.md#v1-如何保护和核对记录)。

## 执行生命周期

### 挂载和封口

所有执行（含嵌套子执行）统一通过 `start_agent_run(...)` 创建。函数在一个事务中写入执行头、当前开放段的 `AGENT_RUN_LINKED` 和本次执行的 `AGENT_STARTED`。子执行必须与父执行同段，触发事件必须属于仍开放的父执行。每个子执行单独计入 `agent_count`。

非空挂载 ID 的部分唯一索引保证最多一次。在执行头上增加 [AFTER INSERT 约束触发器](https://www.postgresql.org/docs/current/sql-createtrigger.html)，设为 `DEFERRABLE INITIALLY DEFERRED`，提交时检查恰有一条同链挂载和一条首事件。任一缺失则事务失败。

父执行必须等直接子执行全部封口后才能封口，逐层保证所有后代都已结束。启动子执行、封口和恢复统一先锁对话头部行，再按祖先到后代顺序锁执行头部行，同级按 UUID 排序。取锁后重查开放状态。若启动先完成，父封口被未结束的子执行阻止。若父封口先完成，子执行启动被拒绝。段结束时仍逐条检查全部挂载。

### 中断恢复

1. 由外部执行服务判断超时与失联，外部服务也可发起显式取消（V1 不内置鉴权，操作授权由外部接入方保证）。恢复请求须指定本段 USER_INPUT 事件 ID、理由以及两个独立的幂等键（恢复/封口请求号 `recovery_request_id` 与段结束请求号 `block_end_request_id`）。等待人工审批或长时间无事件不能单独作为失败依据。
2. 外部执行服务先停止旧执行者的写入。恢复函数按上述顺序取锁，再核对请求幂等键、当前开放段起点和执行状态。拒绝针对过期段的新请求。新挂载也必须匹配当前段起点。
3. 在同一事务内记录恢复主体、原因、请求号和实际恢复时间。自动恢复以 `recovery_request_id` 追加 `RECOVERY_STARTED` 对话事件，人工接管使用 `HUMAN_INTERVENTION`。从叶到根只为未封口执行追加 AGENT_SEALED（各执行分属不同 `agent_run_id` 链，可共用 `recovery_request_id`），失联标为 failed，显式取消标为 cancelled。保留原终态，不补造模型或工具结果。
4. 最后以 `block_end_request_id` 追加 CONVERSATION_BLOCK_ENDED（与前述恢复事件在 `conversation_events` 中满足 `UNIQUE (conversation_id, request_id)`）。若仅有 USER_INPUT，允许零执行结束，agent_count 为 0、last_agent_run_id 为 NULL。恢复后可接受下一段或关闭会话。重试按原请求返回既有结果，不能作用于下一段。封口只记录本系统的终止决定，外部工具是否仍在运行须另行核实。

恢复两个请求号必须不同。两条记录同时存在且与本次输入一致才允许重放。单键命中或任意字段冲突返回 AT001。即使没有挂载，恢复与结束事件也会在 `payload.recovery` 中保存段输入 ID、两个请求号、理由和终态。

### 幂等比对

启动执行先以 `(conversation_id, link_request_id)` 查找挂载，由挂载取得既有执行 ID，再核对首事件请求号、段输入、执行配置、触发来源及原文。所有针对开放段的写入均需携带目标 USER_INPUT 的 ID，追加到执行链的事件由执行 ID 绑定所属段。过期请求拒绝写入。


每张事件表以所属链 ID 和 request_id 为唯一键。V1 不内置应用鉴权，受控函数内先查重，再判断能否追加；已成功的请求在封口后重传仍可返回原结果。比对 event_type、传入的主体及类型、挂载或调用关联字段、调用方提交的 payload 和 raw。创建执行时由受控函数生成执行 ID，幂等校验同时比对执行头的业务字段、父执行和触发事件，重试复用已生成的执行 ID。

payload 按 JSONB 语义比较，排除受控函数生成的计数、时间、序号和标识。raw 仅在键命中时用 BYTEA 逐字节比较，采用 `IS NOT DISTINCT FROM` 区分 NULL 与空串。字段冲突拒绝并记录请求号，不输出正文。V1 不存幂等摘要。

## 归档层

### 5. archive_outbox

每次执行封口、分段结束或对话关闭都在原事务内插入一条任务。写入失败则整个事务回滚。提交后才向 Worker 传递通知。

| 字段 | 含义 |
|---|---|
| `id` | 任务 UUID 主键 |
| `entity_type`、`seal_event_id` | 唯一定位封口事件 |
| `conversation_id`、`agent_run_id`、`object_key` | 从封口事件确定的归属和固定对象键，仅执行任务填写执行 ID |
| `state`、`attempt_count`、`next_retry_at` | 调度状态、领取次数与下次可领取时间 |
| `lease_owner`、`lease_until` | 当前领取者和租约截止时间 |
| `last_error`、`created_at`、`updated_at` | 错误码与任务时间，禁止记录正文或凭据 |

Worker 通过受控函数领取到期任务、更新租约和处理结果。仅调度字段允许变更。启动和定期巡检时扫描封口事件，只补建同时缺少凭据与任务的记录，不重置冲突或退避状态。

### 6. archive_receipts

每次固定版本回读验证通过后追加一条凭据。凭据使用 UUID 主键 `id`，与任务分别对 `(entity_type, seal_event_id)` 和 `object_key` 施加唯一约束。二者直接关联封口事实，凭据不依赖任务行存续。

| 字段 | 含义 |
|---|---|
| `entity_type`、`seal_event_id` | `agent_run` 对应 AGENT_SEALED，`conversation_block` 对应 CONVERSATION_BLOCK_ENDED，`conversation` 对应 CONVERSATION_CLOSED |
| `conversation_id`、`agent_run_id`、`object_key` | 与任务采用相同推导规则 |
| `worm_bucket`、`worm_version_id` | 存储桶与固定版本 |
| `content_length`、`worm_etag` | 归档字节数和可选存储元数据 |
| `retention_mode`、`retain_until`、`recorded_at` | 回读确认的保留模式、保留期限和数据库记录时间 |

完整类型、约束及函数见[物理设计](pg-schema-and-functions.md)。凭据插入与任务完成同事务提交。相同凭据幂等返回，版本或内容冲突则告警。

## WORM 归档与核对

- **存储格式**　按[归档协议](worm-archival-and-verification.md)生成固定路径的确定性 JSON Bundle v1，原文采用 Base64。重试使用同一对象键，超时先查版本，多个版本停止自动确认。
- **离线导出**　以 ZIP 打包固定版本 JSON 原件、核对报告与 `manifest.json`。清单记录来源、分叉与重做引用、范围、计数、恢复依据及下层版本。可另附按对象分目录的 `events.ndjson` 与 `raw/{event_id}.bin`，空正文建零字节文件，NULL 不建文件。
- **人可读副本**　`report.html` 按顺序展示主体、UTC 时间、输入输出、干预、工具结果及终态。转义外部文本，不执行归档脚本。二进制附件标明类型、大小和路径。整链导出按固定版本递归收齐依赖，提供离线可查的完整副本。
- **确认**　回读指定 WORM 版本，检查保留期限、清单、事件范围、终态、子版本引用与原文逐字节一致后再插入凭据。缺失依赖或内容冲突不得转为 ARCHIVED。独立核对时从存储侧枚举版本，反查数据库并报告缺项。
- **监控**　按类型统计无凭据封口事件数、最老等待时长和封口至验证完成的延迟。等待时长从封口事件的 recorded_at 起算，重试和等待子对象均不重置。超过归档时限告警，版本冲突、保留期不足或校验失败立即告警。归档时限和保留期由部署策略明确，当前未指定数值。
