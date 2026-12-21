# AgentTrace V1 WORM 归档协议与独立核对设计

本文件细化 [V1 完整性设计](../README.md#5-封口后立即归档到-worm) 中封口即归档的对象格式、幂等与依赖协议，以及独立核对器（Verifier）的双向核对算法与副本导出规范。

> **V1 原则重申**：归档与核对不依赖应用层哈希链。完整性通过“确定性原文打包 + WORM 对象版本锁定 + 双向逐字节比对”保证。

## 1. WORM 对象命名与保留策略

### 1.1 固定对象键（Object Key）

每类封口实体对应唯一且固定的 `object_key`，在封口事务写入 `archive_outbox` 时确定，确保重试始终指向同一目标对象：

| 实体类型 | 触发事件 | 固定 `object_key` 模板 |
| --- | --- | --- |
| `agent_run` | `AGENT_SEALED` | `v1/conversations/{conversation_id}/agent_runs/{agent_run_id}.json` |
| `conversation_block` | `CONVERSATION_BLOCK_ENDED` | `v1/conversations/{conversation_id}/blocks/{first_seq_no:020}-{last_seq_no:020}_{seal_event_id}.json` |
| `conversation` | `CONVERSATION_CLOSED` | `v1/conversations/{conversation_id}/conversation_closed_{seal_event_id}.json` |

六表模型中的四张核心表提供归档原文，`archive_receipts` 保存核验凭据。唯一可更新的 `archive_outbox` 仅负责调度。两张归档表分别用 `(entity_type, seal_event_id)` 唯一定位同一封口。任务 ID、租约、重试次数及客户端视图均不进入归档包。

设计要点：
- `conversation_block` 键包含 20 位零填充的起止序号与封口事件 ID，便于按字典序直接独立列出并排序。
- 禁止使用时间戳或随机后缀生成 `object_key`，保证同一实体的重试天然幂等。

### 1.2 S3 Object Lock 要求（WORM 参考实现）

1. 目标存储桶必须开启 **Bucket Versioning** 与 **Object Lock**。
2. 写入归档对象时显式附带 `ObjectLockMode`（生产环境推荐 `COMPLIANCE`，测试/预演环境可用 `GOVERNANCE`）与 `ObjectLockRetainUntilDate`（按保留策略配置，如 7 年 / 10 年，UTC 时间）。
3. 归档 Worker 账号仅授予目标前缀的 `s3:PutObject`、`s3:PutObjectRetention`、`s3:GetObject`、`s3:GetObjectVersion`、`s3:GetObjectRetention`、`s3:ListBucketVersions` 权限，**严禁**授予 `s3:DeleteObject`、`s3:DeleteObjectVersion` 与 `s3:BypassGovernanceRetention`。
4. 核对器账号仅授予只读权限（`s3:ListBucketVersions`、`s3:GetObjectVersion`、`s3:GetObjectRetention`）。

## 2. 归档包确定性格式（Bundle v1）

归档对象采用**确定性规范 JSON（UTF-8，所有对象键按 Unicode 码点升序排序，无多余空白）**，确保同一封口实体在任意机器、任意重试次数下生成的字节流完全一致，便于逐字节冲突检测。

### 2.1 `raw BYTEA` 无损编码约定

为满足 [数据模型](data-model.md#字段约定) 对原文的要求（区分 `NULL` 与零长度字节串，保留 `payload.parts` 无损分离能力），每条事件按如下结构序列化 `raw`：

```json
{
  "raw_encoding": "base64",
  "raw_base64": "eyJtb2RlbCI6ImdwdC01In0=",
  "raw_byte_len": 17
}
```

- 数据库 `raw IS NULL` → `raw_encoding: null`, `raw_base64: null`, `raw_byte_len: null`
- 数据库 `raw = ''::bytea`（真实空正文）→ `raw_encoding: "base64"`, `raw_base64: ""`, `raw_byte_len: 0`
- 数据库 `raw` 非空 → 标准 RFC 4648 Base64（带填充）与精确字节长度 `raw_byte_len`

时间字段一律以 UTC RFC 3339 微秒精度格式输出（如 `2026-12-19T03:22:53.123456Z`，PostgreSQL `TIMESTAMPTZ` 精度为微秒，可做到无损往返）。

### 2.2 三类归档包载荷结构

以下示例省略部分事件并用占位符表示字段值。实际打包须按序包含范围内全部事件，包括恢复记录与封口事件。

#### (1) `agent_run` 归档包

```json
{
  "bundle_version": 1,
  "entity_type": "agent_run",
  "agent_run": {
    "id": "...",
    "conversation_id": "...",
    "agent_name": "...",
    "agent_version": "...",
    "model_provider": "...",
    "model_name": "...",
    "model_params": {},
    "config_snapshot": {},
    "started_by": "...",
    "started_by_type": "user",
    "started_at": "2026-12-19T03:22:53.123456Z",
    "parent_agent_run_id": null,
    "trigger_event_id": null
  },
  "seal_summary": {
    "seal_event_id": "...",
    "first_step_no": 1,
    "last_step_no": 6,
    "total_steps": 6,
    "outcome": "cancelled"
  },
  "events": [
    {
      "id": "...",
      "actor_id": "...",
      "actor_type": "agent",
      "step_no": 1,
      "request_id": "...",
      "event_type": "AGENT_STARTED",
      "call_id": null,
      "payload": {},
      "raw_encoding": null,
      "raw_base64": null,
      "raw_byte_len": null,
      "recorded_at": "2026-12-19T03:22:53.123456Z"
    }
  ]
}
```

#### (2) `conversation_block` 归档包

```json
{
  "bundle_version": 1,
  "entity_type": "conversation_block",
  "conversation_ref": {
    "id": "...",
    "root_conversation_id": "...",
    "parent_conversation_id": null,
    "redo_of_event_id": null,
    "fork_after_event_id": null
  },
  "seal_summary": {
    "seal_event_id": "...",
    "first_seq_no": 1,
    "last_seq_no": 5,
    "event_count": 5,
    "agent_count": 2,
    "last_agent_run_id": "..."
  },
  "agent_run_refs": [
    {
      "mount_seq_no": 2,
      "agent_run_id": "...",
      "worm_bucket": "...",
      "object_key": "...",
      "worm_version_id": "..."
    }
  ],
  "events": [
    {
      "id": "...",
      "seq_no": 1,
      "request_id": "...",
      "event_type": "USER_INPUT",
      "agent_run_id": null,
      "actor_id": "...",
      "actor_type": "user",
      "payload": {},
      "raw_encoding": "base64",
      "raw_base64": "...",
      "raw_byte_len": 42,
      "recorded_at": "..."
    }
  ]
}
```

#### (3) `conversation` 归档包（关闭归档）

```json
{
  "bundle_version": 1,
  "entity_type": "conversation",
  "conversation": {
    "id": "...",
    "root_conversation_id": "...",
    "parent_conversation_id": null,
    "redo_of_event_id": null,
    "fork_after_event_id": null,
    "created_by": "...",
    "actor_type": "user",
    "created_at": "..."
  },
  "close_event": {
    "id": "...",
    "seq_no": 12,
    "request_id": "...",
    "event_type": "CONVERSATION_CLOSED",
    "actor_id": "...",
    "actor_type": "user",
    "payload": {
      "total_events": 12,
      "last_seq_no": 12
    },
    "raw_encoding": null,
    "raw_base64": null,
    "raw_byte_len": null,
    "recorded_at": "..."
  },
  "block_refs": [
    {
      "first_seq_no": 1,
      "last_seq_no": 5,
      "seal_event_id": "...",
      "worm_bucket": "...",
      "object_key": "...",
      "worm_version_id": "..."
    }
  ]
}
```

## 3. 归档 Worker 执行协议与状态机

### 3.1 即时触发与兜底轮询

- 封口受控函数在写入 `archive_outbox` 后调用 `pg_notify('agenttrace_archive_outbox', outbox_id::text)`。
- Worker 常驻监听 `LISTEN agenttrace_archive_outbox`，收到通知后立即调用 `claim_archive_tasks`；同时配置短周期兜底轮询（如每 2 秒）处理重试任务与断线期间堆积的任务。

- 启动及定期巡检时调用 `rebuild_archive_tasks`，仅补建同时缺少任务和凭据的封口。按封口记录时间监控积压，重建和退避均不重置等待时长。
- 领取时跳过有效租约，提交后再访问 WORM。回写沿用[受控函数](pg-schema-and-functions.md#52-函数清单)的租约校验。网络失败标记 FAILED 并退避，写入结果不明时先查版本。CONFLICT 停止自动重试并告警。

### 3.2 跨层依赖解析

- `agent_run`：无下层依赖，可直接打包并上传。
- `conversation_block`：读取本段内全部 `AGENT_RUN_LINKED` 的 `agent_run_id`，查询 `archive_receipts`。若任一 Agent 尚无凭据，调用 `mark_archive_task_retry_or_conflict(..., 'WAITING_DEPS', ...)` 延迟重试，不上传不完整引用。
- `conversation`：读取本会话全部 `CONVERSATION_BLOCK_ENDED` 事件，查询 `archive_receipts`。若任一段尚无凭据，进入 `WAITING_DEPS` 等待并重试。

### 3.3 幂等写入与冲突检测流程

Worker 每次先枚举精确键的版本。已有对象直接走下图的版本检查路径。S3 适配器对指定版本调用 HeadObject 获取锁模式和期限，再用 GetObject 回读。保留期至少覆盖自封口起配置的天数。每次领取一条任务，租约为 120 秒。重试间隔为 2 的领取次数次方秒，上限 512 秒。

```text
[领取 Outbox 任务]
       │
       ▼
[校验下层凭据是否齐备] ──否──▶ 标记 WAITING_DEPS，指数退避重试
       │ 是
       ▼
[从 PG 读取不可变事实，生成确定性字节流 B]
       │
       ▼
[向 WORM 执行条件写入 PutObject(key, B, If-None-Match: *, ObjectLock)]
       │
       ├─ 成功 ──▶ 按返回的 version_id 回读，执行与已有版本相同的唯一性、字节和保留策略检查
       │
       └─ 412 Precondition Failed（对象已存在）
               │
               ▼
         [ListObjectVersions(key) 读取已有版本列表]
               │
               ├─ 存在多个版本 ──▶ 标记 CONFLICT + 告警（异常覆盖/多版本）
               │
               └─ 仅 1 个版本 V ──▶ GetObjectVersion(key, V) 取得远端字节流 R
                                         │
                                         ├─ B == R（逐字节完全一致）且锁配置达标
                                         │        ──▶ 调用 record_archive_receipt(V) ──▶ ARCHIVED
                                         │
                                         └─ B != R 或保留期不符
                                                  ──▶ 标记 CONFLICT + 严重告警（禁止覆写）
```

校验通过后，`record_archive_receipt` 在同一事务中追加固定版本凭据并将任务置为 ARCHIVED。核对器只从封口与凭据推导实体状态。

> **关键不变量**：归档失败、网络异常或 `CONFLICT` **绝不**回滚或解除数据库封口，只保留 `SEALED` 状态等待人工排查或自动重试。

## 4. 独立完整性核对器（Verifier）设计

核对器是只读独立程序（使用 `agenttrace_verifier` 数据库账号与 WORM 只读账号），支持按**全局巡检**、**单根会话树核对**、**单条对话核对**和**单次 Agent 运行核对**四种范围运行。

### 4.1 双向核对步骤

1. **独立清单比对（Discovery & Reconciliation）**
   - 从 WORM 侧直接调用 `ListObjectVersions` 拉取指定前缀下全部对象版本清单，**不以数据库 `archive_receipts` 作为唯一入口**。
   - 检查是否存在“WORM 有对象但数据库缺失对应实体/凭据”的孤立归档（发现整条链被超级用户删库）。
   - 检查是否存在“数据库已封口但无凭据或 WORM 缺失对应 `version_id`”的未归档/失联记录。
   - 检查同一 `object_key` 在 WORM 中是否出现多于 1 个版本（告警潜在覆盖行为），以及 `ObjectLock` 保留模式与保留期是否仍有效。

2. **Agent 链逐项核对（对应开头/中间/结尾验证目标）**
   - 按 `archive_receipts.worm_version_id` 读取 WORM 固定版本原文（绝不读取未指定版本的“最新对象”）。
   - 核对头部字段（`agent_runs` 全部字段完全一致）。
   - 核对事件序列：
     - 首条 `step_no == 1` 且 `event_type == 'AGENT_STARTED'`（防开头篡改）。
     - `step_no` 严格从 `1` 连续递增至 `seal_summary.last_step_no`，无跳号、无重复、无乱序（防中间插入/删除/重排）。
     - 末条为 `AGENT_SEALED`，实际条数 == `total_steps`，且数据库中不存在 `step_no > last_step_no` 的尾随事件（防截断与封口后追加）。
     - 逐条比对 `id`、`request_id`、`event_type`、`call_id`、`actor_id`、`actor_type`、`payload`、`recorded_at`，并对 `raw` 执行**逐字节相等比对**（包括 `NULL` vs 零长度区分及 `payload.parts` 偏移/长度边界自检）。

3. **ConversationBlock 与 Conversation 核对**
   - 核对本段内事件 `seq_no` 从 `first_seq_no` 连续递增至 `last_seq_no`，条数一致，逐字节比对 `raw` 与全部字段。
   - 核对段内 `AGENT_RUN_LINKED` 顺序、`agent_count`、`last_agent_run_id`，并核对 `agent_run_refs` 中每个 `worm_version_id` 与对应 Agent 的归档版本一致且已通过核对。
   - 若对话已关闭，核对所有段区间无缝衔接（第一段从 1 开始，相邻段 `prev.last_seq_no + 1 == next.first_seq_no`，最后一段末号 `+ 1 == close_event.seq_no`），总条数与 `CONVERSATION_CLOSED.total_events` 一致。

4. **分支与子 Agent 拓扑核对**
   - 沿 `parent_conversation_id` 与 `fork_after_event_id` 逐级回溯至根会话，验证无环、`root_conversation_id` 一致、每个分叉点均为父链已确认存在的 `CONVERSATION_BLOCK_ENDED` 事件。
   - 对首段重做核验 `redo_of_event_id` 指向另一会话的首段结束事件，不将其作为继承路径。
   - 对子 Agent 验证 `parent_agent_run_id` 与 `trigger_event_id` 归属同一对话，检查触发事件存在、父子同段、父先挂载。核对恢复时保留的主体、原因与各执行终态。

### 4.2 核对结论分级与异常码

每次核对输出结构化报告，总结论严格分为三态：

| 结论 | 语义 | 触发条件 |
| --- | --- | --- |
| `VERIFIED` | 完整性已核对通过 | 范围内所有链已封口、已归档，且数据库、封口统计与 WORM 固定版本完全一致 |
| `UNVERIFIABLE` | **无法确认完整性** | 存在未封口（`OPEN`）、已封口未归档（`SEALED` 缺凭据）或 WORM 凭证不可达导致缺少独立证据 |
| `MISMATCH` | **发现完整性差异** | 检测到任何具体不一致项，报告中列出全部异常条目与定位键 |

核心异常码（对应 21 CFR Part 11 §11.10(a) 验证用例）：

| 异常码 | 检测到的异常场景 |
| --- | --- |
| `ORPHAN_WORM_OBJECT` | WORM 存在归档，但数据库缺失对应实体或整条链被删除 |
| `MISSING_WORM_VERSION` | 数据库有归档凭据，但 WORM 中找不到该 `object_key + version_id` |
| `MULTIPLE_WORM_VERSIONS` | 同一 `object_key` 在 WORM 中存在多个对象版本 |
| `RETENTION_POLICY_VIOLATION` | WORM 对象缺少预期 Object Lock 或保留期被缩短 |
| `SEQUENCE_GAP_OR_DUPLICATE` | `seq_no` / `step_no` 不连续、起点错误或与封口总数不符 |
| `UNEXPECTED_HEAD_OR_TAIL` | 开头非 `AGENT_STARTED`、结尾非封口事件，或封口后存在多余记录 |
| `CONTENT_MISMATCH` | 头部、`payload`、`recorded_at` 或 `raw` 逐字节比对不一致 |
| `RAW_PARTS_OUT_OF_BOUNDS` | `payload.parts` 声明的偏移/长度超出 `raw` 实际字节边界 |
| `BROKEN_FORK_OR_PARENT_REF` | 分叉事件不存在、非分段结束事件或子 Agent 触发引用断裂 |
| `LOWER_LAYER_VERSION_MISMATCH` | Block/Conversation 归档引用的下层 `worm_version_id` 与实际归档版本不一致 |

## 5. 合规副本导出规范（对应 §11.10(b)）

核对器同步提供导出能力，面向人工审计与机器复检输出两类副本（优先以 WORM 固定版本为源，并标注核对结论）：

1. **机器可读副本（ZIP 封装 JSON Bundle Set）**：按继承路径导出目标分支的完整祖先分段（每级截断至 `fork_after_event_id`）及当前链的所有归档包原文、分支拓扑清单 `manifest.json` 与核对报告。ZIP 仅用于离线交付，详见[导出约定](data-model.md#worm-归档与核对)。
2. **人可读副本（Markdown / HTML 报告）**：按时间线与分支树呈现对话继承路径、每个 Block 的用户输入、挂载的 Agent 运行（含失败、重试、模型切换、取消与终态）、人工干预与最终交付回答，附带 `recorded_at`（UTC）、操作者标识、WORM `object_key` / `version_id` 及核对结论摘要。
