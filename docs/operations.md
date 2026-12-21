# AgentTrace V1 运行手册

## 安装和迁移

使用 Rust 2024 工具链、C 编译器和 CMake 构建。测试脚本还需 Bash 和 Python 3。测试基线见[验证记录](validation.md)。把 PostgreSQL 的 bin 目录加入 PATH。按[日志模板](../config/pgaudit.conf)合并预加载配置，重启后在目标库执行 `CREATE EXTENSION pgaudit`。生产环境单独配置审计日志外发、保留期和时钟同步。

```sh
cargo build --release --locked --workspace
export PATH="$PWD/target/release:$PATH"
agenttrace migrate
```

用部署系统注入 DATABASE_URL。首次迁移在专用空库使用可创建角色、转移对象所有权的迁移账号。四份迁移依次建立六表、触发器与视图、业务及归档函数、角色权限。SQLx 在业务 schema 外维护迁移版本。不要编辑已部署的迁移。后续改动新增版本，部署前在副本测试恢复并保留基线。迁移失败时先检查 SQLx 记录、角色所有权及数据库日志，恢复到已验证的备份后再重试。

迁移创建四个 NOLOGIN 角色。部署方为应用、归档、核对各建独立登录账号，依次授予 agenttrace_app、agenttrace_archiver、agenttrace_verifier。agenttrace_owner 仅持有对象。运行账号不得继承 owner 或超级用户权限。连接池只服务同类账号。数据库角色不区分租户，应用负责身份核验与授权。

## 应用接入

[SDK 集成示例](../crates/agenttrace-sdk/tests/lifecycle.rs)演示创建会话、发送输入、启动执行、追加工具事件、封口和分叉。调用方持久保留请求 UUID，响应丢失时复用原参数，主动重做时生成新请求号。只在输入事件已返回后向对应 Block 写入。

将 HTTP 或 RPC 的原始正文和头字段分别传入 `capture`，设置字节上限。只保存内容类型、长度与编码头的值，其他头仅留名称。业务正文和配置快照由接入方保证不含连接凭据。直接构造 RawPayload 的调用方也要执行相同的大小与敏感字段检查。分段原文通过 RawPartsBuilder 构建。使用 `HistoryView::open` 加载客户端历史快照，`switch` 切换分支，`rewind` 截断至已结束段，`restore` 恢复该快照。继续写入历史位置时显式调用 `Conversation::fork`。通过 `BundleV1::decode` 读取归档包，`RawPayload::from_event` 和 `split_parts` 按字节还原请求与响应。编解码只检查格式，完整性结论由独立核对器给出。

## 归档和核对

S3 桶启用版本和 Object Lock。通过标准 AWS 凭证链提供相应角色，设置 AWS_REGION 和 AGENTTRACE_BUCKET。兼容存储可指定 AWS_ENDPOINT_URL_S3。按[归档协议](worm-archival-and-verification.md)分配独立读写权限。每组数据库与桶独占归档前缀，避免全局核对时混入其他系统对象。以下命令分别在相应角色下执行，保留天数与告警秒数由部署策略确定。

```sh
agenttrace archiver run --retain-days "$RETENTION_DAYS" --alert-seconds "$ARCHIVE_SLA_SECONDS"
agenttrace verify
agenttrace verify --root "$ROOT_ID"
agenttrace verify --run "$RUN_ID"
agenttrace export --conversation "$CONVERSATION_ID" --output evidence.zip
```

默认使用 COMPLIANCE。仅在测试环境指定 `--mode GOVERNANCE`。实际生产写入前验证桶策略、固定版本读取和保留期，合规模式下的对象可能长期无法删除。每个 Worker 使用独立租约，可多进程部署。用进程管理器监督退出和重启。单次上传及校验需在 120 秒内完成。超时先查已有版本，禁止覆盖。监控 `SELECT * FROM agenttrace.archive_health` 和标准错误流。Worker 每分钟检查积压，等待下层凭据与网络错误自动退避。CONFLICT 立即报警并停止自动领取。保留异常对象和凭据，由授权人员排查存储版本、正文和保留策略后按变更流程处置。任务缺失会自动补建，不能通过删除凭据强制重传。

核对与导出均可选全局、根会话树、对话或执行之一。退出码 0 表示 VERIFIED，2 表示 UNVERIFIABLE，3 表示 MISMATCH。命令执行失败另行报错。先查看 findings 的定位键和异常码，再核实是否存在正在进行的归档。数据库快照与存储清单之间没有跨系统事务，交界时刻应复核。核对按范围将归档包保存在内存，须按数据量配置资源。导出写新文件，包含原始敏感内容，放在受限目录。检查 manifest.json 中的核对结论和缺项后再使用 report.html。

## SQLSTATE

| 编号 | 处理 |
|---|---|
| AT001 | 幂等输入冲突，核对原请求 |
| AT002 | 已封口或顺序不合法，停止追加 |
| AT003 | 段或会话不匹配，重新读取上下文 |
| AT004 | 执行未挂载或有未结束子执行 |
| AT005 | 分叉或重做来源无效 |
| AT006 | 违反审计不可变约束 |
| AT007 | 归档来源或保留信息错误 |
| AT008 | 使用 READ COMMITTED |
| AT009 | 请求字段或事件类型非法 |
| AT010 | 租约已失效，放弃本次回写 |

SDK 对 40001 和 40P01 使用原键最多重试三次。其他约束错误保留数据库错误信息，避免向外部用户或日志暴露报文。

## 本地测试

普通用户运行 `tests/run.sh m1` 可单独验证数据库内核。此模式按版本逐个事务应用四份 SQL 迁移，再运行角色、恢复和多会话测试，只依赖 PostgreSQL 工具、pgAudit、Python 3 和 Bash。运行 `tests/run.sh m2` 单独验证核心编解码、SQLx 重试、SDK 生命周期与历史视图。M2 测试仅使用临时 PostgreSQL 实例和合成归档凭据，无需 S3 或 AWS 凭证。运行 `tests/run.sh` 可同时验证 SQLx 迁移及 Rust 工作区。可选的 S3 协议测试使用本机回环地址和临时测试凭证，不访问生产桶。

```sh
python3 -m venv target/s3env
target/s3env/bin/pip install 'moto[server,s3]==5.2.7' 'boto3==1.45.5'
PATH="$PWD/target/s3env/bin:$PATH" WITH_MOTO=1 tests/run.sh
```

测试脚本创建独立临时数据库，完成后关闭并移除。禁止在业务库单独运行篡改测试。
