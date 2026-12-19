# AgentTrace V1 的 PostgreSQL 组件与 21 CFR Part 11

2026-12-19 · 选型记录，尚未实施或验证。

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

V1 采用 **PostgreSQL 原生机制 + pgAudit + 独立 WORM**。按 [V1 完整性设计](../README.md#v1-如何保护和核对记录)，Agent 和 ConversationBlock 各自在封口时触发归档。数据库审计日志另行归档。核查时从独立清单定位固定版本，逐项比对原文，避免只读取同名对象的最新版本。归档前的特权操作风险单独评估。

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
