# AgentTrace V1 的 PostgreSQL 组件与 21 CFR Part 11

2026-12-19 · 选型与控制项对照。工程验证见[验证记录](validation.md)，尚未完成生产合规验证。

## 场景与需求

一次 Agent 运行中工具调用失败，重试后用户取消。核查时要能按顺序读到首次调用、失败、重试和取消，确认执行链以 CANCELLED 封存，并查明谁在何时执行了相关操作。用户后来从历史分叉，仍能取回原分支的完整记录。

V1 不引入应用层哈希链。运行期间要约束写入顺序，封存后要能独立取得原文，核对首尾、中间事件和分支关系。业务事件与数据库操作分别留痕。连接池共用数据库账号时，应用须记录实际操作者、Agent、执行链和请求标识，并能与数据库审计日志关联。

## 组件对比

| 组件 | 可承担的职责 | V1 取舍 |
| --- | --- | --- |
| [PostgreSQL](https://www.postgresql.org/docs/current/explicit-locking.html) | 角色、受控函数、事务、行锁和唯一约束 | 作为主存储，保证追加顺序与封存互斥 |
| [pgAudit](https://github.com/pgaudit/pgaudit) | 记录选定的数据库读写、结构和权限变更 | 选用，日志独立留存，控制敏感参数的记录范围 |
| [pgMemento](https://github.com/pgMemento/pgMemento) | 行版本、事务和表结构历史 | 暂缓，核心事件已按追加方式保存 |
| [PGHist](https://github.com/PGSuite/PGHist) | 表数据变更历史 | 暂缓，待有可变业务表的历史还原需求再评估 |
| [S3 Object Lock](https://docs.aws.amazon.com/AmazonS3/latest/userguide/object-lock.html) | 在保留期内保护指定对象版本 | 作为 WORM 实现参考，具体存储产品未定 |
| [Barman](https://docs.pgbarman.org/release/3.20.1/user_guide/barman_cloud.html) | PostgreSQL 备份、WAL 归档与恢复 | 留给部署层，数据库恢复与单条 Trace 核对分别处理 |
| [set_user](https://github.com/pgaudit/set_user) | 特权角色切换控制与日志 | 超级用户治理另议，不列为 V1 前置依赖 |

## 选型结论

V1 采用 **PostgreSQL 原生机制 + pgAudit + 独立 WORM**。按 [V1 完整性设计](../README.md#v1-如何保护和核对记录)，执行封口、分段结束和对话关闭均在同一事务写入归档任务。六张表中，四张核心表和 `archive_receipts` 只追加。唯一可更新的 `archive_outbox` 负责调度，核对依据为封口事件、凭据与 WORM 固定版本。验收时验证任务重建不改变审计事实，切换客户端视图不写数据库。数据库审计日志另行归档。核查时从独立清单定位固定版本，逐项比对原文，避免只读取同名对象的最新版本。归档前的特权操作风险单独评估。

## Part 11 控制项对照

以下按封闭系统场景选取相关条款，供设计和验证使用。是否适用取决于记录用途和相应监管要求，组件选型本身不能证明系统合规。

| 条款 | 对应的设计与验证要点 |
| --- | --- |
| §11.10(a) 系统验证 | 用已知样本验证缺失、插入、替换、重排和截断可被识别，保留测试证据 |
| §11.10(b) 记录副本 | 可导出人可读及机器可读的完整副本，核对原文与分支关系 |
| §11.10(c) 记录保护 | 明确保留期，验证归档可检索、可读取和可恢复 |
| §11.10(d)、(g) 访问与权限 | 限制应用角色权限，验证越权写入、改写历史和越权导出被拒绝 |
| §11.10(e) 审计追踪 | 系统自动记录时间、操作者及创建、修改、删除操作，保留原值。审计记录至少与对应业务记录保存同样长的时间，可供检查和复制 |
| §11.10(f) 操作顺序 | 验证分叉边界、并发追加、封存后拒写及失败和取消路径 |
| §11.10(k) 系统文档 | 管理文档访问、分发与修订，关联迁移和发布记录 |

依据为[美国政府发布的 21 CFR Part 11 全文](https://www.govinfo.gov/content/pkg/CFR-2025-title21-vol1/xhtml/CFR-2025-title21-vol1-part11.html)及 [FDA 适用范围指南](https://www.fda.gov/regulatory-information/search-fda-guidance-documents/part-11-electronic-records-electronic-signatures-scope-and-application)。电子签名及其他适用的管理要求另行评估。

## 连接池下的审计关联

每个业务写请求使用独立事务，可在其中原子追加多条相关记录。V1 不内置应用鉴权，调用方负责核验操作者身份后传入 `actor_id` / `actor_type`。在业务 SQL 之前通过参数化的单条语句设置事务级标签 `set_config('application_name', 'at:' || $1::text, true)`（标签只含请求 UUID），事务提交或回滚后自动恢复，禁止跨请求共用未结束的事务。

日志前缀包含 `%m %c %p %x %u %d %a`，用于关联时间、数据库会话、进程、事务、数据库用户、库名与请求标签。成功请求直接对照事件行与执行头追溯实际操作者；`application_name` 可由连接设置，仅作关联线索，不能充当身份证明。针对回滚请求的独立外部请求审计记录暂不纳入 V1，后续按需补充。

## 原始报文容量和日志边界

- `raw BYTEA` 随事件保存，常规列表查询只取结构化列。按需读取原文，归档时分批处理。用代表性多模态报文测量 TOAST 空间、WAL 增量、复制延迟和归档吞吐量。配置最大可接受报文，超限时显式拒绝并报警，不静默截断。
- SQL 使用绑定参数，禁止拼接正文。设置 `pgaudit.log_parameter = off`、`log_parameter_max_length = 0`、`log_parameter_max_length_on_error = 0`。关闭参数记录不能遮盖 SQL 字面量。函数异常、应用日志、代理及归档重试只记录必要标识和错误码，禁止输出原始参数、提示词或凭据。
- 验收时在同一连接依次执行不同用户的成功、冲突和回滚请求，确认 `at:<request_id>` 标签不串用。用含唯一测试标记的大报文检查正常及异常日志，要求能定位请求且检索不到正文标记。归档格式及滞留告警见[数据模型](data-model.md#worm-归档与核对)。

参考 [事务级设置](https://www.postgresql.org/docs/current/sql-set.html)、[PostgreSQL 日志参数](https://www.postgresql.org/docs/current/runtime-config-logging.html)、[TOAST](https://www.postgresql.org/docs/current/storage-toast.html) 和 [pgAudit 参数](https://github.com/pgaudit/pgaudit#pgauditlog_parameter)。
