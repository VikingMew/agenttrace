# AgentTrace V1 Rust 工程架构与开发规划

设计稿，尚未实施。本文件定义 AgentTrace V1 的 Rust Workspace 模块划分、关键技术选型、采集边界与分阶段开发路线图。

## 1. Rust Workspace 模块划分

采用 Cargo Workspace 将核心领域模型、PostgreSQL 访问、WORM 存储抽象、归档 Worker、独立核对器与命令行工具解耦，便于不同角色独立部署与最小权限运行。

```text
agenttrace/
├── Cargo.toml                         # Workspace 清单
├── migrations/                        # PostgreSQL 迁移脚本（表、约束、触发器、角色、受控函数）
│   ├── 0001_schema_and_tables.sql
│   ├── 0002_triggers_and_views.sql
│   ├── 0003_controlled_functions.sql
│   └── 0004_roles_and_grants.sql
├── crates/
│   ├── agenttrace-core/               # 纯领域类型、事件枚举、Raw/Parts 编解码、确定性 Bundle 序列化、错误码
│   ├── agenttrace-pg/                 # PostgreSQL 适配层（受控函数调用、事务上下文注入、只读查询、幂等/重试封装）
│   ├── agenttrace-worm/               # WormStore Trait、S3 Object Lock 实现、本地内存/文件测试替身（仅测试用）
│   ├── agenttrace-archiver/           # Transactional Outbox Worker（LISTEN/NOTIFY + 轮询、依赖等待、冲突检测）
│   ├── agenttrace-verifier/           # 独立双向核对引擎、异常报告生成、人可读/机器可读副本导出
│   ├── agenttrace-sdk/                # 面向应用/Agent 的 Rust 写入与捕获封装（先抓原始字节、脱敏边界、会话/执行构建器）
│   └── agenttrace-cli/                # 运维与审计 CLI（migrate / archiver / verify / export）
└── docs/
```

### Crate 依赖方向（严格无环）

```text
agenttrace-core
   ▲        ▲
   │        └──────────────────────┐
agenttrace-pg               agenttrace-worm
   ▲        ▲                      ▲
   │        ├──────────────┬───────┤
agenttrace-sdk   agenttrace-archiver   agenttrace-verifier
                           ▲                   ▲
                           └─────────┬─────────┘
                              agenttrace-cli
```

权限与部署隔离收益：
- `agenttrace-sdk` 仅依赖 `agenttrace-core` 与 `agenttrace-pg`，**不接触 WORM 凭证**，运行期使用 `agenttrace_app` 角色。
- `agenttrace-archiver` 独立进程运行，使用 `agenttrace_archiver` 角色与 WORM 条件写入、列举版本、回读及保留策略查询权限，禁止删除。
- `agenttrace-verifier` 独立运行，仅使用 `agenttrace_verifier` 只读数据库账号与 WORM 只读凭证。

## 2. 关键技术选型与边界设计

| 维度 | 推荐选型 | 理由与约束 |
| --- | --- | --- |
| 异步运行时 | `tokio` | 生态标准，支撑 `LISTEN/NOTIFY`、并发归档与 S3 SDK |
| PostgreSQL 驱动 | `sqlx`（运行时查询 + `PgPool`）或 `tokio-postgres` + `deadpool-postgres` | 优先推荐 `sqlx`：自带 `sqlx::migrate!`、`PgListener`（`LISTEN/NOTIFY`）、原生 `BYTEA`/`JSONB`/`UUID`/`TIMESTAMPTZ` 映射；注意所有写入必须通过受控函数调用，不直接拼写核心表 `INSERT` |
| WORM 存储客户端 | `aws-sdk-s3` 封装在 `WormStore` Trait 后 | 原生支持 `If-None-Match: *`、`ObjectLockMode`、`ObjectLockRetainUntilDate`、`ListObjectVersions`、`GetObject(version_id)`；通过 Trait 解耦，方便对接任意兼容 S3 Object Lock 的 WORM 产品 |
| 确定性序列化 | `serde` + `serde_json`（自定义按 key 排序的 `BTreeMap` / Canonical Writer）+ `base64` | 保证同一封口实体多次打包字节完全一致，避免 `HashMap` 随机遍历导致误报 `CONFLICT` |
| 时间与标识 | `uuid`（v7/v4）+ `chrono`（仅用于 UTC 微秒格式化/解析） | 业务写入时间一律不传给数据库，始终由 PostgreSQL `clock_timestamp()` 产生 |
| 错误与可观测性 | `thiserror` + `tracing` | 显式区分 `IdempotencyConflict`、`SealedChainError`、`ConcurrencyRetryable`、`WormConflict`、`Unverifiable` |

### 2.1 `agenttrace-core` 核心不变量与 `raw` 采集规范

1. **先捕获字节，再解析结构**：`RawPayload` 显式区分 `RawBytes::None`（`NULL`）、`RawBytes::Empty`（真实空正文，零长度字节串）与 `RawBytes::Bytes(Vec<u8>)`。
2. **多段拼接辅助器（`RawPartsBuilder`）**：当 `LLM_CALL` 或工具交互同时包含请求与响应原始字节时，按请求 → 响应顺序拼接到 `raw`，自动计算 `offset` 与 `length` 并写入 `payload.parts`，防止人工计算偏移出错。
3. **敏感凭据排除边界**：在 `agenttrace-sdk` 的 HTTP/RPC 捕获拦截器入口剔除 `Authorization`、`Cookie`、`Set-Cookie`、API Key 等连接凭据，**不进入 `raw` 与 `payload`**，并记录被排除的头名称清单（不记录其值）。
4. **严格零哈希链**：`agenttrace-core` 不在事件或归档协议中引入应用层哈希字段。

### 2.2 `WormStore` Trait 核心接口

```rust
#[async_trait::async_trait]
pub trait WormStore: Send + Sync {
    async fn put_if_absent(
        &self,
        key: &str,
        body: Vec<u8>,
        retention: RetentionPolicy,
    ) -> Result<PutOutcome, WormError>;

    async fn list_versions(&self, prefix: &str) -> Result<Vec<ObjectVersionMeta>, WormError>;

    async fn get_version(
        &self,
        key: &str,
        version_id: &str,
    ) -> Result<VersionedObject, WormError>;

    async fn get_retention(
        &self,
        key: &str,
        version_id: &str,
    ) -> Result<Option<RetentionInfo>, WormError>;
}
```

其中 `PutOutcome` 显式返回 `Created { version_id, etag, content_length }` 或 `AlreadyExists`，强迫上层归档流程进入版本读取与逐字节冲突核对分支。

## 3. V1 分阶段开发规划

开发按“先数据库内核不变量 → 再 Rust 类型与受控写入 → 再 WORM 归档 → 再独立核对与导出 → 最后 Part 11 验证套件”的顺序推进，避免上层返工。

### 阶段总览

| 阶段 | 目标 | 核心产出 | 前置依赖 |
| --- | --- | --- | --- |
| **M1：数据库内核与权限模型** | 固化 PostgreSQL 物理 Schema、触发器、受控函数与角色隔离 | `migrations/0001..0004.sql`、SQL 级契约测试用例 | 无 |
| **M2：Rust 核心模型与受控写入 SDK** | 完成领域模型、确定性 Bundle 编解码、PG 客户端与 `raw` 采集构建器 | `agenttrace-core`、`agenttrace-pg`、`agenttrace-sdk` | M1 |
| **M3：WORM 归档引擎（Outbox Worker）** | 打通封口即归档、依赖等待、幂等冲突检测与凭据回写 | `agenttrace-worm`、`agenttrace-archiver` | M1、M2 |
| **M4：独立核对器与合规副本导出** | 实现 WORM↔PG 双向逐字节核对、异常分类报告与双格式导出 | `agenttrace-verifier`、`agenttrace-cli` | M2、M3 |
| **M5：完整性验证套件与文档收口** | 自动化复现全部篡改/权限/并发场景，输出验证证据与运维手册 | 端到端验证测试集、pgAudit 关联验证、发布基线文档 | M1–M4 |

---

### M1：数据库内核与权限模型

- **核心任务**
  1. 编写 4 份增量迁移 SQL：六张表（四张核心表与 `archive_receipts` 只追加，仅 `archive_outbox` 可更新）、保护触发器与推导视图、[13 个受控函数](pg-schema-and-functions.md#52-函数清单)（9 个业务函数、4 个归档函数，均使用 `SECURITY DEFINER`）、4 个角色权限隔离脚本。
     - READ COMMITTED 下先用 `SELECT ... FOR NO KEY UPDATE` 锁对话或执行头部行（同链互斥且不阻塞外键 `FOR KEY SHARE`），再用后续语句先查重、再检查封口和按链取最大序号加一。段起点、封口与关闭状态从事件推导。
     - 同时锁两层时先对话后执行，执行按祖先到后代、同级 UUID 排序。恢复函数使用独立 `p_recovery_request_id` 与 `p_block_end_request_id`，从叶到根封口后结束当前段。`start_agent_run` 由服务端生成执行 ID，重试复用。每次封口同事务创建独立归档任务。
  2. 落实固定 SQLSTATE 错误码约定（如已封口拒写、段未结束拒开新段、存在未封口 Agent 拒结束段、幂等键内容冲突、非法分叉点），并为 `CONVERSATION_BLOCK_ENDED` / `CONVERSATION_CLOSED` 补齐 payload 校验约束与部分索引。
  3. 明确 `pgAudit` 推荐配置模板与单次往返的 `set_config(..., true)` 事务上下文规范（V1 不内置应用鉴权，暂不做回滚请求的独立外部审计存储）。
- **验收标准**
  - 应用账号 `agenttrace_app` 直接执行 `INSERT/UPDATE/DELETE/TRUNCATE` 全部六张表均被拒绝（§11.10(d)/(g)）。
  - 模拟完整场景：对话开启 → Agent 启动 → 工具调用失败 → `ERROR` → `RETRY` → 用户取消 → `AGENT_SEALED(cancelled)` → `CONVERSATION_BLOCK_ENDED` → 历史分叉 → 原链与子链均满足连续序号与不可变性（§11.10(f)）。
  - 并发测试：多线程并发追加事件、同时追加与封口、并发 `end_conversation_block` 与 `seal_agent_run` 均无跳号、无死锁、无封口后写入；验证对话追加期间 `FOR NO KEY UPDATE` 不阻塞外键引用的 `fork_conversation` 与 `record_archive_receipt`。
  - 恢复测试覆盖父子封口顺序、零执行段、过期恢复请求及双幂等键（`p_recovery_request_id` / `p_block_end_request_id`）重放。封口事务回滚时事件和任务同时消失。
  - 幂等测试：相同 `request_id` 同内容返回原记录；相同 `request_id` 不同内容报错且不消耗序号。

### M2：Rust 核心模型与受控写入 SDK

- **核心任务**
  1. 初始化 Cargo Workspace 与 `agenttrace-core`：强类型事件载荷结构、`RawBytes` / `RawPartsBuilder`、Bundle v1 确定性序列化与反序列化、三态核对报告数据结构。
  2. 实现 `agenttrace-pg`：封装全部受控函数调用、事务上下文注入（`actor_id` / `request_id` / `trace_entity_id`）、连接池管理、序列化冲突自动原键重试策略。
  3. 实现 `agenttrace-sdk`：提供会话生命周期、Agent 运行句柄、子 Agent 启动、中断恢复、首段重做来源关联、脱敏边界辅助器，以及沿父链回溯读取分支完整历史的查询接口。
- **验收标准**
  - 单元测试覆盖 `raw` 的 `NULL` vs 空字节 vs 二进制拼接分离往返无损。
  - 确定性序列化属性测试：相同逻辑输入无论 JSON 字段构造顺序如何，输出字节流 100% 一致。
  - 当前分支由客户端维护。仅切换分支或回滚查看时不写库。
  - SDK 集成测试覆盖 [README 操作矩阵](../README.md#操作对两条链的影响) 中全部 11 种用户操作（正常发送、重新生成、编辑历史、历史分叉、工具重试、模型切换、失败、取消、完整重做、切换分支视图、回滚）。

### M3：WORM 归档引擎（Outbox Worker）

- **核心任务**
  1. 实现 `agenttrace-worm`：`WormStore` Trait、基于 `aws-sdk-s3` 的 S3 Object Lock 实现（强制 `If-None-Match: *`、版本列表、按 `version_id` 读取、保留策略检查），以及用于单测的内存模拟实现。
  2. 实现 `agenttrace-archiver`：`LISTEN agenttrace_archive_outbox` + 兜底轮询、租约领取、跨层依赖检查（`WAITING_DEPS`）、幂等上传 + `AlreadyExists` 逐字节比对 + `CONFLICT` 告警、调用 `record_archive_receipt`。
- **验收标准**
  - 封口后毫秒/秒级自动触发归档，Agent → Block → Conversation 按依赖顺序全部转为 `ARCHIVED`。
  - 故障注入：上传成功但回写数据库前进程崩溃 → 重启后重试命中 `AlreadyExists` → 逐字节核对一致后补齐凭据，无重复版本。
  - 任务重建测试覆盖仅补缺失任务、保留既有冲突状态、凭据独立于任务、过期租约拒绝回写。首次上传及重试均须回读固定版本并校验保留策略。
  - 冲突注入：远端同 key 存在不同字节内容 → 标记 `CONFLICT` 而不覆写，且数据库仍保持 `SEALED` 不重新开放写入。

### M4：独立核对器与合规副本导出

- **核心任务**
  1. 实现 `agenttrace-verifier`：从 WORM `ListObjectVersions` 独立发起双向核对，完整实现 [核对协议](worm-archival-and-verification.md#4-独立完整性核对器verifier设计) 中 10 类异常码检测与三态结论输出。
  2. 实现副本导出：机器可读 ZIP（JSON Bundle Set、清单与核对报告） 与人可读 Markdown/HTML 审计报告（含继承路径拼接、UTC 时间、操作者、WORM 版本号与核对结论）。
  3. 实现 `agenttrace-cli`：提供 `agenttrace migrate`、`agenttrace archiver run`、`agenttrace verify`、`agenttrace export` 子命令。
- **验收标准**
  - 正常完整归档链核对输出 `VERIFIED`。
  - 未封口或缺少归档凭据的链输出 `UNVERIFIABLE`（明确标注“无法确认完整性”）。
  - 副本导出可脱离原业务系统独立阅读与复核（§11.10(b)）。

### M5：完整性验证套件与 Part 11 对照收口

- **核心任务**
  1. 编写自动化篡改验证套件（使用高权限测试账号在归档后直接篡改数据库或模拟 WORM 异常），逐项验证 Verifier 100% 检出：
     - 开头篡改：删除 `step_no = 1` 并改号冒充起点 / 在开头前插入记录
     - 中间篡改：删除中间步骤 / 插入伪造步骤 / 替换 `raw` 单字节 / 交换两条事件顺序 / 修改 `payload` 或 `recorded_at`
     - 结尾篡改：截断末尾事件 / 封口后强行追加事件
     - 整链篡改：从数据库删除整条 `agent_runs` 或 `conversations`（检验 WORM 侧 `ORPHAN_WORM_OBJECT`）
     - 归档篡改：WORM 出现多版本 / 保留期失效 / 下层 `version_id` 被替换
  2. 验证 `pgAudit` 日志能通过 `txid` / 事务上下文关联到业务操作者与 `request_id`（§11.10(e)）。
  3. 固化版本基线、迁移变更记录与验证报告模板（§11.10(k)）。

## 4. 明确边界与进入编码前待拍板的细节

**V1 明确不做**：
- 不内置应用层身份认证与访问控制（ACL/鉴权由外部接入方负责，AgentTrace 只记录传入的 `actor_id`/`actor_type` 并校验数据完整性）。
- 暂不构建针对回滚事务的独立外部请求审计存储（数据库侧仍由 PostgreSQL / `pgAudit` 记录事务与 `at:<request_id>` 标签，后续按需扩展）。

以下技术细节不影响当前总体架构，在进入 M1/M2 编码前建议确认：

1. **数据库驱动选择**：优先 `sqlx`（支持内嵌迁移和 `PgListener`，开发效率高）还是 `tokio-postgres`（更贴近底层协议）？
2. **`HUMAN_INTERVENTION` 边界**：V1 暂定仅允许在开放的 ConversationBlock 内记录。是否存在需要在 Block 之外（段间）记录人工干预的业务场景？
3. **单条 `raw` 体积上限**：Bundle v1 采用确定性 JSON + Base64 编码，对中小文本/工具载荷最简洁；如果单次 Agent 运行预期包含几十 MB 以上的二进制媒体（如截图/音视频/大文件），是否需要在 M2 前就预留大对象分片或 tar 流式归档方案（Bundle v2）？
4. **WORM 保留期配置粒度**：全库统一默认保留期（如 7 年），还是需要按租户/对话/合规策略在封口或归档配置中区分保留期？
