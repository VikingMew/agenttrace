# AgentTrace

AgentTrace 面向 ALCOA++ 数据完整性要求，目标是用 PostgreSQL 存储 AI Agent 的执行轨迹，让验证者能够独立核对一次运行从开始到结束的完整记录。

**项目状态**　V1 已提供 PostgreSQL 迁移、Rust 写入 SDK、S3 归档进程、独立核对和 ZIP 导出。生产 WORM 策略和合规性仍需在目标环境验证。

## 开发与验证

```sh
cargo build --locked --workspace
cargo run --locked -p agenttrace-cli -- --help
tests/run.sh
```

测试需要 PostgreSQL 服务端工具和匹配的 pgAudit，使用私有套接字启动临时集群。完整 S3 模拟测试、运行参数与角色配置见[运行手册](docs/operations.md)。验收范围见[验证记录](docs/validation.md)。

## 两层模型

**Conversation 可以分叉，Agent 必须从头到尾完整。**

- 外层是 Conversation。对话按顺序推进，只能在一个 ConversationBlock 结束后分叉。各分支共享截至该点的历史，之后分别继续。
- 内层是 Agent。每个 ConversationBlock 中按执行顺序记录一次次 Agent 运行。每次运行都有自己的起点和终点，不能从运行中途分叉，也不能截取其中一段当作完整运行。

ConversationBlock 标记对话中的分段和分叉边界。下图每个方括号代表一次完整的 Agent 运行。

```text
Conversation 1  [Agent A] → [Agent B]
  │
  └─ ConversationBlock 结束
       ├─ Conversation 2  [Agent C] → [Agent D]
       └─ Conversation 3  [Agent E] → [Agent F]
```

两条路径分别是 A → B → C → D 和 A → B → E → F。它们共享完整的 A 和 B。即使 B 已经结束，也要等所在的 ConversationBlock 结束后才能分叉。

[V1 数据模型与字段](docs/data-model.md)共六张表。四张核心表和归档凭据表 `archive_receipts` 只追加，归档任务表 `archive_outbox` 是唯一可更新的表。对话层为 `conversations` 和 `conversation_events`，执行层为 `agent_runs` 和 `agent_events`。两张事件表都用 `raw BYTEA` 保存原始字节，用 `payload JSONB` 保存结构化事实。ConversationBlock 由事件边界划分。

## 操作对两条链的影响

Conversation Chain 记录对话节点之间的父子关系。每次 Agent 运行对应一条独立的 Agent Chain，按发生顺序记录事件，直到运行结束并封存。

| 用户操作 | Conversation Chain | Agent Chain |
| --- | --- | --- |
| 正常发送消息 | 在当前链追加 USER_INPUT | 新建执行链 |
| 重新生成回答 | 从原段之前的结束边界分叉，重放输入 | 新建执行链 |
| 编辑历史消息 | 从原段之前的结束边界分叉，写入新输入 | 新建执行链 |
| 从历史位置继续对话 | 从选定的分段结束事件创建新分支 | 新建执行链 |
| Agent 内部工具重试 | 不产生分支 | 在当前链追加 `RETRY` |
| Agent 切换模型 | 切换模型本身不要求分叉 | 在当前链追加 `MODEL_SWITCH` |
| Agent 执行失败 | 保留失败节点 | 以 `failed` 状态封存 |
| 用户中途取消 | 保留取消事实 | 以 `cancelled` 状态封存 |
| 完整重新执行任务 | 新建执行节点，保留上次执行记录 | 新建执行链 |
| 切换历史分支 | 只改变当前视图指针 | 原链不变 |
| 回滚到历史版本 | 更新视图指针，或从历史节点创建分支 | 原链不变 |

所有分叉都遵守 ConversationBlock 的结束边界。首段重做创建独立根会话，通过 `redo_of_event_id` 关联原首段结束事件，不继承原回答。回滚后若继续发送消息，再为这次执行新建 Agent Chain。

**失败和取消也是完整的执行结果。** 例如，工具重试后仍然失败，原链保留首次调用、重试事件和失败结果，并以 `failed` 封存。用户随后重新执行任务时，新链从头开始，原链保持封存。

## 一次 Agent 运行的完整性

以一次工具调用为例，Trace 按顺序记录运行开始、Agent 发出请求、工具返回结果，以及运行结束。每条事件都能追溯到执行主体、数据库记录时间和所属运行。

| 位置 | 验证目标 |
| --- | --- |
| 开头 | 能识别在起始事件之前插入记录，或删除开头后把后续事件冒充为起点 |
| 中间 | 能识别插入、删除、替换、重复或调换事件顺序 |
| 结尾 | 能识别截去末尾事件，或在运行封存后追加记录 |

## V1 如何保护和核对记录

第一版用 PostgreSQL 控制写入、pgAudit 记录数据库操作、WORM（一次写入，多次读取）保存归档。应用层不计算内容哈希，也不构建哈希链。

### 1. 审计事实只追加

应用账号只能调用受控的数据库函数，不能直接写入或清空历史表。事件、封口记录和归档凭据只允许 INSERT。当前视图由客户端维护。分叉时检查父节点所在的 ConversationBlock 已封口，保留原有父子关系。

### 2. 事务内连续编号

| 业务序号 | 编号范围 | 唯一约束 |
| --- | --- | --- |
| `seq_no` | 每条 Conversation 内从 1 开始，跨段连续 | `UNIQUE (conversation_id, seq_no)` |
| `step_no` | 每个 Agent 内从 1 开始 | `UNIQUE (agent_run_id, step_no)` |

业务序号不用 PostgreSQL 的 [SEQUENCE 或基于序列的 IDENTITY](https://www.postgresql.org/docs/current/functions-sequence.html)。在 READ COMMITTED 事务中，先用 `SELECT ... FOR NO KEY UPDATE` 锁住所属对话或执行的头部行（同链互斥且不阻塞外键的 `FOR KEY SHARE`），再用后续语句核对幂等键和封口状态，读取本链最大序号加一，空链从 1 开始。锁定期间完成插入，回滚不占号。

### 3. 追加封口记录

封口与追加使用同一把父级行锁，封口结果只追加，不更新历史行。

- **Agent** 以 `AGENT_SEALED` 结束，`outcome` 为 `completed`、`failed` 或 `cancelled`。封口事件计入 `total_steps`。
- **ConversationBlock** 在段内所有执行封口后追加 `CONVERSATION_BLOCK_ENDED`，记录本段起止序号、`agent_count` 和 `last_agent_run_id`。此后可以在原链开启下一段，也可以从该边界分叉。
- **Conversation** 以 `CONVERSATION_CLOSED` 关闭，原链不再接受新事件。

### 4. 数据库统一记录时间

受控写入函数在写入时调用 PostgreSQL 的 [clock_timestamp()](https://www.postgresql.org/docs/current/functions-datetime.html) 生成 `recorded_at`，使用 `timestamptz` 存储并按 UTC 展示。禁止应用或 Agent 指定该值。服务器使用受控 NTP 并监测时钟偏移。链内顺序以业务序号为准。数据库记录时间不能证明客户端实际发生时间，补录也保留真实入库时间。

### 5. 封口后立即归档到 WORM

每次封口都在同一事务内写入封口事件和一条 `archive_outbox` 任务。提交后通知归档进程，进程也定期轮询到期任务。租约过期可重新领取。任务丢失时，用缺少凭据和任务的封口事件重建队列。归档凭据直接引用封口事件，核对时无需依赖任务状态。

| 触发点 | 归档内容 |
| --- | --- |
| Agent 封口 | 完整事件原文、起止序号、事件总数、终态 |
| ConversationBlock 封口 | 对话原文、节点及父节点 ID、Agent 有序清单、起止序号、总数及各 Agent 的固定归档版本引用 |
| Conversation 关闭 | 对话头部、关闭事件、事件总数和各段固定归档版本引用 |

归档进程按固定对象标识幂等重试。遇到已写入的对象，先核对原文和版本，内容冲突时报告异常。上层归档若缺少下层版本引用，等待缺失凭据并重试。WORM 确认且固定版本回读核对通过后，才追加含版本标识的归档凭据。

仅根据封口事件和归档凭据推导实体状态。无封口为 `OPEN`，已封口且尚无归档凭据为 `SEALED`，取得对应凭据后为 `ARCHIVED`。归档失败不会重新开放写入。

### 6. 独立核对完整性

从 WORM 侧独立取得归档清单，与数据库双向核对，发现整条链缺失或未归档的记录。沿分支检查父子关系，逐项比对数据库记录、封口计数与 WORM 固定版本原文。完整链的序号须从 1 连续到封口末号，单段则按其起止序号核对，实际条数须与封口总数一致，内容、顺序与终态也须相符。

已发现差异时报告具体不一致项。缺少封口或归档证据时，报告“无法确认完整性”。

**信任边界**　归档前依赖 PostgreSQL 的权限与事务控制，数据库超级用户仍有能力修改数据。归档后依赖 WORM 在保留期内保护原文。核对结果只能说明记录与归档是否一致，无法证明采集前没有遗漏，也无法排除归档前已经发生的特权修改。

参考 [PostgreSQL 权限](https://www.postgresql.org/docs/current/ddl-priv.html)和[行级锁](https://www.postgresql.org/docs/current/explicit-locking.html)。

ALCOA++ 是项目的设计依据。当前项目尚未完成合规验证。

详见 [PostgreSQL 组件选型与 21 CFR Part 11 控制项对照](docs/postgresql-part11.md)。

## 设计文档与开发规划

- [V1 数据模型与字段](docs/data-model.md)
- [PostgreSQL 组件选型与 21 CFR Part 11 控制项对照](docs/postgresql-part11.md)
- [PostgreSQL 物理表结构、权限与受控写入函数设计](docs/pg-schema-and-functions.md)
- [WORM 归档协议与独立核对设计](docs/worm-archival-and-verification.md)
- [Rust 工程架构与 V1 开发规划](docs/rust-architecture-and-roadmap.md)
