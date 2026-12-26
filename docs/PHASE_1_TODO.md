# Phase 1 TODO

## 文档目的

本文件是第一阶段开发任务清单。

它服务于实际开工，不承载长期理论设计。任务完成标准必须可验证。

## 未结委托复核（2026-12-15）

Main 负责复核。12 月 13 至 15 日同一父会话的 32 个具名子会话中，298 轮执行有 290 轮非空回报、
6 轮空回报、2 轮中断无结束记录。336 条指令包含提醒与更正，不能视作 336 项独立任务。
下表按异常轮次编号，非完整验收清单。时间为 UTC，标识为日与时分秒，不含私有会话正文。

| 编号 / 时间 | 原任务 | 接手和证据 | 状态与下一步 |
|---|---|---|---|
| D16 13日20:25:18 | Markdown 执行摘要 | 后续原代理续做，64a4fe9、tests/execution_query.rs | 现有回归通过，成功判定另见 D102 |
| D32 14日02:53:44 | 草案拒绝后预算、暂停、取消、原文漂移 | src/provider_markdown_cli_tests.rs | 已复跑现有专项 |
| D43 13日18:40:56 | 合法历史不可追加时初始化失败及重试 | 原代理报告未落地；补交 ee6821d | 已复跑 tests/init_cli.rs |
| D45 13日19:11:55 | 观察恢复前消费取消命令 | 原审核未落地；后续 recovery.rs 已接 inbox | queued_cancel_prevents_observation_recovery_send 已复跑 |
| D64 14日02:56:03 | 草案授权、顺序、错误角色及额外写入 | tests/execution_query.rs 的 draft_correction 系列 | 已复跑，不能代替 D102 |
| D102 14日02:56:03 | 草案修正授权及误判成功审核 | tests/execution_query.rs 的 correction_evidence 系列 | 已验证预算、Attempt、变更路径冲突及旧格式兼容；只影响历史判定 |
| D195 15日03:23:09 | 只读快照与检查点关联 | 2fab7e6、0e9f5ba | 已验证重复引用、历史检查点和当前文件缺失 |
| D268 15日02:33:42 | 共享日志事件身份与恢复预算父链 | tests/recovery_input.rs、tests/loop_controller.rs、src/provider_markdown_http_tests.rs 的 repair_recovery 系列 | 已验证跨 Loop 同名双向顺序、重复预算拒绝、重开冲突、父 Goal、写后失败证据及重复领取。不授予自动恢复 |
| D279 15日03:24:33 | 快照 CLI 子进程回归 | 0e9f5ba、tests/recovery_compare_markdown_cli.rs | 8 项复跑通过，未授权自动恢复 |

### 多指令轮次对账

按委托摘要对照当前代码和测试，以下 26 轮加上表中 D268 共 27 轮。编号表示历史工作来源，
不是独立验收项。代码存在不证明当时每条指令都已答复或签收；尤其不能用最后一条回复覆盖前面的审核委托。

| 轮次 | 当前可复核的工作 | 证据入口 |
|---|---|---|
| D3、D92 | 只读运行停止原因及收尾错误，Markdown 运行与关闭双错误 | tests/readonly_provider_loop.rs、tests/provider_markdown_runner.rs |
| D14、D17、D60 | 写前预期哈希、独立结果摘要与实际阶段、CLI 产物核对和输出边界 | src/recovery_input/markdown.rs、tests/execution_query.rs |
| D18、D19、D88 | 中转配置元数据、模板初始化、请求动作结构与首次使用示例 | src/profile_cli.rs、tests/init_cli.rs、tests/provider_markdown_runner.rs、README.md |
| D31、D63、D101 | 单次草案授权、写前拒稿、三种协议本地回环 | src/provider_markdown_cli_tests.rs、src/provider_markdown_http_tests.rs 的 check_drafts；安装另见 D294 |
| D47、D48、D84、D85 | 状态校验、领取后暂停或取消、监管设计、重启及 CLI 报告 | src/agent_watch.rs、src/agent_wakeup.rs、docs/AGENT_SUPERVISION.md、tests/agent_watch_store.rs。D85 按更正指令测试原子替换失败，不依赖暂存文件名 |
| D121、D202 | 显式多级备用模型、跨协议预检及用量未知时禁止后续调用 | src/provider_runner/routed.rs、tests/provider_fallback_cli.rs、tests/provider_fallback_run.rs |
| D126、D173 | 孤立终态计数、拒稿终态与先前拒稿关联 | src/model_coverage_cli.rs、tests/model_coverage_cli.rs |
| D139、D217 | 写后修正参数、旧运行重放拒绝及父级限额 | src/provider_markdown_cli.rs、src/provider_markdown_http_tests.rs 的 post_write_repair |
| D187、D243 | 历史超额后再次发送、限额不一致、同一请求重开后过期 | tests/model_call_controller_audit.rs 的 historical 系列、tests/loop_approval.rs 的 check_expired_retry |
| D265、D291、D294 | 状态投影重建、恢复记录格式、交付与验证方向、预算父链及安装包 | tests/recovery_rebuild_cli.rs、src/recovery_input/validation.rs、docs/TRACKS_AND_CAPABILITIES.md、scripts/verify_local_install.sh |

未结：父侧派单失败与线程上限需按接手关系核实；旧版审查报告和逐条收件仍待核对。
D88 已实现[单文件追加](BOUNDED_MARKDOWN_EXECUTION_CLI.md#单文件追加)：单写者条件下，
宿主本地冻结原文摘要、复核版本并拼接；模型只提供新片段。付费中转追加仍未验收。
D121：失败账本不可写、路由停止及升档收尾故障见 tests/model_call_controller_audit.rs。
纯观察和只读工具 CLI 在执行与状态投影同时失败时保留两个诊断对象，显示固定错误类别和失败阶段；
历史读取、状态重建、落盘、只读路径复核和复合停止错误回归见 src/provider_cli.rs 和 src/provider_readonly_cli.rs。
普通只读调用在账本已写后丢失事件、候选绑定拒绝且关闭失败仍保留既有错误优先级；
后续需另行设计兼容诊断，并核查单独状态投影错误的显示边界。
审批过期测试已改用先批准后过期的历史回放（d24a866），核对持久化 Expired 和工作区未变。
D294 固定提交的调试安装和 Release 包内二进制与模板已离线验证，见[交付记录](PHASE_1_DELIVERY_STATUS.md)。
命令查询已改为逐行保留目标待办，见 [D294 实测](PHASE_1_VALIDATION_PLAN.md)（39e27de）。
已补测全部记录均为目标待办时的查询和顺序。仍需评估锁竞争与恢复事件匹配。远程安装与正式发布仍待验收。
宿主显式启用审批来源后已可对账快照恢复的单次授权，见[恢复契约](RECOVERY_INPUT_CONTRACT.md)。
待办：普通工具、可复用授权和审批游标对账，不能把历史消费当作续跑许可。
本地任务通知与后续门禁见 [监管设计](AGENT_SUPERVISION.md)，不代表后台调度或 P5 验收完成。

## 当前阶段目标

第一阶段目标：

```text
实现 shared harness core 的最小闭环，
并用软件开发智能体垂直切片验证 goal、loop、event、checkpoint、policy、side-effect、trace 是否能协同工作。
```

## 最新 live 增量（2026-11-25）

第三方 Chat 的纯观察调用及受限只读工具闭环已通过，usage 扩展字段误拒绝已修复；
详情见 `LIVE_CHAT_READONLY_VALIDATION_2026_11_25.md`。不要继续把“所有路径均未真实
连接模型”当作当前状态，也不要勾选整个 live E2E：其它协议、live mutation/开发任务、
通用文件/Bash、后台控制和完整恢复仍待分别验收。此前安全与恢复依赖不变。

## 当前收口依赖顺序（2026-11-22）

Snapshot SS1（基线 `4586e5f`）限定安全磁盘 I/O 已通过独立审核与隔离树全量门禁；
root/record 操作固定目录FD，保留末级创建、source优先于ID冲突及原private/single-link合同。
最终全量89个harness/1240项、0失败/跳过，严格Clippy/build/fmt/diff通过；
提交/合入复验证据见验证计划与外置SS1收据。
合同见 `WORKSPACE_SNAPSHOT_IO.md`。此片不是原子发布、持久关联重建或自动恢复；
snapshot关联、跨store完整对账、持久恢复输入、fencing与获准live验收仍待完成。

RDI2（基线 `73886fe`）显式 tool/side-effect 日志观察已实现，隔离树全量1219项及严格
Clippy/build/fmt/diff通过，三路独立审核无剩余阻断；提交/合入复验见收据，细项见验证计划。
新增可选文件的有界、零写入独立扫描，固定 status/class 计数与异常位置；
这不是请求/工具/副作用/快照对账，也不推断缺失终态或允许续跑。
后续仍须补 snapshot 存储/关联审查、完整对账、持久恢复输入及 fenced 恢复；
获准 live 验收仍是独立门禁。合同见 `RECOVERY_AUDIT_OBSERVATIONS.md`，Phase 1 未完成。

Workspace editor W1（基线 `c7df098`）限定 Unix 普通文件替换切片已验证：
source FD读/权限及同pinned parent的exclusive temp、文件同步、发布、清理和目录同步；
保留审批/expected/noop/PID-temp语义，发布后同步失败不回滚、不自动重试。
最终全量87个harness/1201项及严格Clippy/build/fmt/diff通过，独立审核无剩余阻断。
合同与边界见 `WORKSPACE_EDIT_IO.md`，提交/合入复验见外置W1收据；不表示snapshot存储/关联、
未获准A1专项、跨store对账、持久恢复输入、授权续跑或live验收完成，Phase 1未完成。

StateStore S1（基线 `ac0070c`）限定 Unix 普通文件切片已通过独立审核与全量验证：
安全 no-create load，同 pinned parent 的 exclusive temp/完整写入/文件同步/rename/目录同步；
普通入口10项、实际FD6项、共享helper15项通过，全量86个harness/1182项，严格Clippy/build/fmt/diff通过。
平台、诊断及发布后同步失败边界见 `STATE_STORE_IO.md`，提交/合入复验见外置 S1 收据。
workspace实际替换端限定W1范围见上方；后续仍须完成持久恢复输入与请求/工具/副作用/快照对账；
A1 未获准专项及 live provider/live mutation 门禁不由本片解除，不能把 State 投影持久化当完整续跑。

Phase 1 尚未完成。实际 runtime I/O 继续逐片验收；零写入检查不依赖全部写端完成。
RDI1 已实现事件/State 投影诊断入口，RDI2 补显式工具/副作用日志的逐记录观察；
两者均不包含请求/工具/副作用/快照对账。
实际修复与续跑仍须先交付安全写端、持久恢复输入及对账协调；supervisor/fencing
及故障演练在合法恢复判定之后，不能拿只读检查成功当恢复许可。
checkpoint/side-effect/trace 共享 JSONL 片已验收；后续 EventLog 五入口安全 I/O
片已实现并通过专项及全量测试，审核/提交状态见交付收据。
ModelCallStore 成败 JSONL 及两实际锁的 M1 已通过独立审核与全量验证（1061 项）；
最终提交/合入复验状态见交付收据。
ToolCallRecordStore T1 已通过独立审核及全量1079项、严格Clippy/build/fmt；提交/合入状态见交付收据。
RunSummary R1 限定切片已验收（基线 `d78fa6f`）：79个harness/1097项、严格Clippy/build/fmt/diff通过；提交/合入状态详见交付收据。
Inbox I1（基线 `d271f7c`）限定切片已验收：80个harness/1122项及严格Clippy/build/fmt/diff通过；提交/合入见交付收据。
RDI1（基线 `75cdb2e`）：`recovery inspect` 有界安全读取、坏尾/schema/序号诊断、
内存 loop/step 重建及可选 State 比较已实现；无修复/续跑，验证/审核见 `PHASE_1_VALIDATION_PLAN.md`
及外置 `recovery-inspect-20261122/RECEIPT.md`。独立审核、全量82个harness/1148项、
严格Clippy/build/fmt/diff通过。后续补请求/工具/副作用/快照对账与完整恢复输入。
ApprovalStore A1（基线 `ee87518`）限定 I/O 增量已实现，验证范围受限；
2026-12-18 已补公开入口特殊路径与 FIFO 回归；2026-12-22 经独立授权验证 Linux 合成数据与锁文件的降权权限，不代表完整收口。
实际结果见 `APPROVAL_STORE_IO.md`、验证计划及外置 A1 收据。
不代表审批完整专项、其余真实锁文件或 State/workspace 替换端已完成验收，
也不放开 live 写 CLI。具体检查点见 `CRASH_RECOVERY_BOUNDARIES.md`。

### 既有交付任务包（2026-10-31）

下列编号用于验收归并，不表示执行顺序、剩余工时或完成百分比；
不是“仅剩六个功能”，各包仍须逐项验收，不能替代上述安全与恢复依赖。

| 编号 | 任务包 | 收口检查点 |
|---|---|---|
| 1 | 模型连接型开发与自适应审计 | 显式 opt-in 单次相邻升档的库入口与纯观察 foreground 接线已实现；安全拒绝不重调、预算不重置；后续补齐统一测量、预留式硬上限、金额约束、生产调度入口和获准 live 验收 |
| 2 | Task 命令与投影 | 合法迁移、版本冲突、幂等及 retry/resume/fork 父链；BoardProjection 可由事实事件重建 |
| 3 | 最小恢复协调 | 独立进程恢复 TaskRun/Attempt/位置与累计预算；不重放已完成 mutation；未知副作用阻断，文件 restore 不代替任务恢复 |
| 4 | 人类接管与 revision | takeover 后停止自动执行；用户纠偏使旧 plan 失效；暂停、恢复和新 revision 不补预算、不解除审批 |
| 5 | 目标对齐、漂移与无进展 | 真实 step 关联决策/事件；重复动作、计划及失败不能借新 Attempt 绕过；每条路径有完成、失败或停止结果 |
| 6 | 失败工具到 recipe candidate | 关联真实 tool call/source event，生成可审查但不自动生效的候选；完成 baseline recipe 与完整 summary/evidence 反查验收 |

最终仍须整体复核 V0–V17 及已纳入的自适应门禁，不能把单包测试通过称为 Phase 1 完成。通用文件/Bash 能力仍按下方原待办推进，不用 bounded Markdown 冒充通用工具执行。

后续新增的前台低价值上下文/compact 摘要投影清理，见 `MODEL_PROMPT_AND_CHECKPOINT_POLICY.md` §7.1；开发备份 provenance/审核后清理，见 `DEVELOPMENT_BACKUP_POLICY.md`。两者已记录但自动工具尚未实现，不替换当前主线，也不增加本阶段门槛。

## 任务分组

### P0. 开工前整理

- [x] 阅读并确认 PHASE_1_CONTRACTS.md 是 schema、event、state 和 projection 的 Phase 1 规范源（Contracts 明确其规范契约定位；Design 与 Implementation Scope 均明确对象字段和实现规则以其为准）
- [x] 确认当前文档变更已提交或明确保留在工作区（2026-12-17 核对：本次仅纳入 Phase 1 契约、清单和交付记录；既有路线图、提示与检查点策略改动和未跟踪的研究文档明确保留在工作区）
- [x] 确认第一阶段按 `PHASE_1_IMPLEMENTATION_SCOPE.md`、`PHASE_1_DESIGN.md` 开发，并以 Contracts 作为对象与状态规则规范源（Scope 和 Design 均明确该优先级）
- [x] 确认第一阶段不创建持续运维、安全评估与漏洞研究、安全运营的完整闭环（Contracts、Scope 和 Design 均列为非目标）
- [x] 确认运行数据目录不会污染源码提交（runtime data root 限定在仓库外 `/temp/steerbox`；仓库内 `.steerbox/` 与 `/target/` 均由 `.gitignore` 忽略，当前 `.steerbox` 无跟踪文件）

验收：

- `git status --short` 输出已检查
- 第一阶段边界无歧义

### P1. 项目骨架

- [x] 选择第一阶段主语言和构建工具（Rust + Cargo）
- [x] 创建最小源码目录
- [x] 创建最小测试目录
- [x] 创建最小 CLI 或 runtime 入口
- [x] 添加基础格式化 / test / build 命令（当前提供 fmt、test、build）

验收：

- 能运行 `build` 或等价命令
- 能运行最小测试
- README 或开发说明中记录命令

### P2. Core Schema

- [x] 定义 EventEnvelope、event_id、sequence_no、correlation_id 和 causation_id
- [x] 定义 Portfolio、Project、Task 和 TaskDependency（[项目契约](../src/domain/project.rs) 校验父子关系和任务端点，Task 补齐 `task_type`，旧快照缺字段时读取为 `unspecified`。已逐字段核对并通过领域及项目专项；不代表跨项目调度和持久化已完成）
- [x] 定义 TaskRun／Attempt 的最小领域 schema、父关系和跨 Attempt 总预算校验（初始 Attempt、routed fixture/model-adapter 与 resolved-provider local contract fallback 的子 Attempt、父链、累计预算与事件证据已接入 controller；retry/resume/fork、resolved-provider fallback 的生产接线与 live 验收、持久化恢复和完整依赖投影仍待完成）
- [x] 定义 Task 状态及合法迁移表
- [x] 定义最小 BoardProjection / BoardTaskCard
- [x] 定义 ToolUseErrorEvent、LessonCandidate 和最小 FailureCategory（schema 与最小 `tool_call_failed` 关联事件已有测试；ToolCallRecordStore 已以 opt-in metadata-only 方式接入只读工具 started/completed/failed 生命周期，并对分页 limit 施加 1024 硬上限；Unix store 已有 owner-only 权限、`O_NOFOLLOW` 和 advisory lock 边界；CLI 已提供只读 `tool-call page` 分页查询；生产默认运行接线和通用工具面仍待完成）

- [x] 定义 `GoalContract`
- [x] 定义 `LoopRun`
- [x] 定义 `LoopStep`
- [x] 定义 `ToolCallRecord`（schema、独立 store 及只读工具与 bounded workspace-edit 的 started/completed/failed runtime 接线已有 focused 测试；分页 limit 有 1024 硬上限；Unix store 的 owner-only、`O_NOFOLLOW`、advisory lock 与并发追加回归已通过；只读工具以 `tool_call_requested`、workspace-edit 以 `model_action_started` 的 EventLog sequence 生成运行内 `tool_call_id`，同一次请求生命周期复用同一 ID，重复调用获得不同 ID，mutation 与 verification identity 分离；identity 字段使用现有安全 ID 字符集和长度上限，并在请求事件前 fail-closed；CLI 已提供 metadata-only `tool-call page` 分页查询；该 identity 不代表跨进程全局唯一或完整恢复；生产默认配置及通用工具面仍待完成）
- [x] 定义 `PolicyDecision`（`PolicyGate` 已提供 Allow/Warn/RequireCheckpoint/RequireHumanApproval/Block 枚举、PolicyRequest/PolicyResult 及 controller 接线；完整跨存储恢复语义仍待完成）
- [x] 定义 [SideEffectEvent](../src/domain/side_effect.rs)（版本 1 的信封绑定、摘要脱敏、未知状态 fail-closed 及旧账本兼容见[契约测试](../tests/side_effect_contracts.rs)；未接入自动发事件、恢复或补偿）
- [x] 定义 `CheckpointMetadata`
- [x] 定义 [VerificationResult](../src/domain.rs)，首次接入本地源码写后回读。仅验证产物字节，功能测试、其他验证器接入及任务成功判定仍待完成。
- [x] 定义 `TraceRecord`
- [x] 定义 `ProviderProfile`、`EndpointProfile`、`ModelProfile`（已有注册/序列化及关联验证）
- [x] 定义并测试 `PromptProfile`、`AgentRolePrompt`、`TaskPromptPack`、`ResolvedPromptPack`（静态 resolver 已验证 registry/provider/endpoint/model/role/task/version 绑定、审批阻断、低信任 user JSON 分层；resolved controller 成功调用的审计路径已有 focused 验收）
- [x] 定义 `RouteDecision`、成功 `ModelCallRecord` 和独立 `ModelCallFailureRecord`（resolved controller 成功调用与 adapter-error 分支分别写入成功/failure JSONL；失败记录不保存 provider 原始错误正文，不伪造未知 response facts；routed fixture/model-adapter 与 resolved-provider local contract fallback 的 Attempt lineage 已接线，live provider、resolved-provider fallback 的生产接线、所有失败路径覆盖和恢复仍待完成）

验收：

- schema 有单元测试或序列化测试
- 字段能覆盖第一阶段端到端流程
- schema 有版本字段或预留版本策略

### P3. Local Storage

- [x] 私有 transcript 存储库基础：fresh-session JSONL、逐条写入、默认 1s/64KiB 批量同步、关键正文同步后 ACK、容量/敏感信息门禁及进程 SIGKILL 回归；仅库接口，详见 `PRIVATE_TRANSCRIPT_STORE.md`
- [ ] 安全 transcript 运行时接线：已支持同步后进程内引用和受保护的只读核验（见 `PRIVATE_TRANSCRIPT_STORE.md` T1）；仍需获准正文来源、整流敏感检查、跨重启引用、受控正文读取、轮转和 opt-in provider/CLI 采集；目前不会自动保存实际聊天或模型正文
- [x] EventLog 重开拒绝未换行封口的尾行，保留异常历史原字节；合成坏尾/UTF-8/CRLF 及已确认 append 后 SIGKILL 重开回归通过。仅检测拒绝，不自动修复、不证明 OS 掉电恢复，见 `CRASH_RECOVERY_BOUNDARIES.md`
- [x] 2026-11-12 审计文件同步片：checkpoint/ledger/trace 共用追加路径在完整记录及换行写入后，同一文件 `sync_data` 成功才返回；同步失败传播并阻止写前编辑，定向回归通过。该片本身不包含目录/路径加固、跨 store 事务或完整恢复，详见 `CRASH_RECOVERY_BOUNDARIES.md`
- [x] checkpoint/ledger/trace 共享 JSONL 安全 I/O 片：逐组件 NOFOLLOW、dirfd-relative 打开，同 fd 验证 regular/nlink=1；每次追加写前同步遍历目录链（含既有目录），完整追加后文件 `sync_data` 再父目录同步。缺失读取不创建，拒绝 symlink/hardlink/device/FIFO/`..`/无 basename 路径，非 Unix fail-closed；每次访问独立 pin，不是生命周期绑定。Linux 模块13/集成54/全量987通过；目录同步性能成本未测，详见 `CRASH_RECOVERY_BOUNDARIES.md`
- [x] EventLog 五入口安全 I/O（基线 `76f31dc`）：安全目录 fd、同 fd regular/nlink 校验，缺失查询不创建；完整追加后文件及父目录同步，再推进序号/ACK；保留只读历史、UTF-8/尾行、identity 全扫描及分页短路。定向209/全量1022与严格Clippy/build/fmt通过；失同步不自动重试，MAX写后溢出仅记录未修复，详见 `CRASH_RECOVERY_BOUNDARIES.md`
- [x] ModelCallStore M1（基线 `0a1ca50`）：成败 JSONL 与两实际锁安全 I/O 已通过独立审核、全量1061项与严格Clippy/build/fmt；同 parent 持锁至 file/parent ACK，identical retry 同步原 history read fd、不改字节。open 准备整链，操作仅最终 parent；查询仍建 RW lock，无尾修/事务/完整恢复，不防 sidecar 替换，锁无 timeout，非 Unix fail-closed，性能未测；详见交付收据
- [x] ToolCallRecordStore T1（基线 `4fe81d9`）：tool JSONL/真实锁安全 I/O、实际fd owner/mode与持锁file/parent ACK已通过独立审核、全量1079项及严格Clippy/build/fmt；metadata-only构造不构成anchored身份保证，O_WRONLY变化已明确，不扫历史/不去重，无尾修/事务/fencing/完整恢复；提交/合入状态见交付收据
- [x] RunSummary R1（基线 `d78fa6f`）：普通JSON安全原位覆盖/读取限定切片已验收，79个harness/1097项及严格Clippy/build/fmt/diff通过；保留inode/owner/mode、pretty无LF、缺失Io与InvalidJson line0，不做UID/owner-only拒绝；验证fd后才截断，file/parent同步后ACK。非atomic/无锁/重试/恢复，parent可读与整链同步成本边界已记录；提交/合入及后续复验状态见交付收据
- [x] UserCommandInbox I1（基线 `d271f7c`）：安全读取/完整JSON+LF追加、同fd与pinned parent ACK；独立审核及全量1122项、严格Clippy/build/fmt/diff通过，提交/合入见交付收据；不新增锁/并发原子判重/尾修，同intent公开重试不重新sync，不保证Applied事务或完整恢复
- [ ] 补齐其余实际 runtime I/O：审批 A1 已验证数据及锁文件符号链接、父目录链接和回退、数据硬链接、数据及锁文件 FIFO、Linux 临时目录降权权限；其余真实锁及 State/workspace 替换端仍须独立验收，各已交付切片不能单独解除 live 写 CLI 的安全阻断
- [ ] 只读崩溃恢复检查、持久 TaskRun/Attempt/预算/授权输入与对账式受控续跑；按[无预警停机要求](CRASH_RECOVERY_BOUNDARIES.md)核对子任务、人工暂停、未决费用和审批。不能以 inbox Resume、顺序 reopen 或显式单文件 restore 冒充进程重启恢复
  - 2026-12-21 增量：本地 `loop readonly` 和受限 `loop provider-readonly` 已接入任务历史。尚需核对写入路径、跨账本未决费用和续跑授权。
- [x] 实现从 EventLog 重建 loop/step current state 的最小 StateStore fixture
  2026-12-18：本地 `dev markdown` 已从 `goal_created` 投影 GoalContract；可复用相同合同、
  拒绝冲突并显式重建仅含 Goal 的历史前缀。统一状态更新和跨进程续跑仍未完成。
- [x] 实现 StateStore JSON 持久化与 reopen 恢复测试
- [x] 从 EventLog 重建 BoardProjection 的最小 fixture（只读 CLI 输出；完整依赖/Attempt 投影仍待实现）
- [x] 显式 TaskRun/Attempt 生命周期事件重放、State 持久化、严格前缀重建及只读冷启动诊断（见核心合同第四节）。生产者统一接入、完整预算和续跑仍按原任务验收。
  2026-12-21 增量：本地单步、普通单次 Provider 观察、显式一次恢复及纯观察备用链已接入；
  覆盖模型步扣账、可选 Token 结算、暂停、取消及重试和跨模型切换的直接父链。
  受限只读循环在同一 Attempt 内记录多轮模型调用、动作和验证扣账以及暂停时新增的证据。
  Markdown 单步替换、追加和写后反馈已记录一次尝试内的模型、写入、验证与失败扣账。
  写前草稿纠正已记录首稿拒绝扣账、轮间证据、同模型继续或换模型直接父链、验证通过后清零。
  写后单次跨运行修正已记录独立子任务和继承用量，查询核验父失败、领取、子交付与两笔用量。
  其他工具和写入、其他切换路径、修订和受控续跑仍未统一覆盖。

- [ ] 初始化 `events.sqlite`（与当前 `EventLog` JSONL 事实源的正式合同尚未对齐；实现范围和 Contracts 使用可重建 JSONL，TODO 仍要求 SQLite。先裁定该文件是否为硬验收要求，再决定迁移；当前未实现 `events.sqlite`）
- [ ] 初始化 `state.sqlite`（与当前 JSON `StateStore` 可重建投影的正式合同尚未对齐；TODO 仍要求 SQLite。先裁定是否为硬验收要求；当前未实现 `state.sqlite`）
- [x] 实现 append-only event write（JSONL 第一切片）
- [ ] 实现 current state update（多个 CLI 在执行后重建并持久化 JSON 投影，包括 `src/main.rs`、`src/provider_cli.rs::finish_with_projection`、`src/provider_markdown_cli.rs`、`src/loop_controller/source_patch.rs::publish_once`；源码发布成功但投影失败时保留发布回执，停止与投影同时失败时保留停止原因，均有定向回归。尚无统一的事件后投影/持久化接线和完整崩溃期间可见状态验收，故保留未完成）
  2026-12-17：provider 观察命令在首次请求前尽力发布 Loop Running 投影，不提前声明 Step 已开始。
  启动投影只扫描一次已存在且封口的日志。投影失败不阻止发送，收尾仍负责终态；发送前取消回归确认零发送。
- [x] 实现 TraceRecord JSONL append/read 最小切片
- [x] 实现 run summary 写入（dev markdown 成功/失败两条路径均写入 `runs/<loop_run_id>/summary.json`）

- [x] 实现 RuntimeConfig JSON 解析、`/temp/steerbox` 路径校验和未知字段拒绝

Memory 最小实现：

- [x] 定义 `MemoryRecord`、`MemoryCandidate`、`MemoryPromotion` 的 Phase 1 子集（局部校验见 `src/memory_record.rs`、`tests/memory_record_contracts.rs`；项目版本 1 激活另见下文）
- [x] 定义 `WorkingMemory` 与 project-scoped candidate 的可见性边界（当前运行仅投影步骤事件序号，项目候选独立按范围查询，不互转；见 `tests/working_memory.rs` 与 `MEMORY_SCOPE_AND_LIFECYCLE_CONTRACTS.md`。不代表完整内容记忆、PolicyGate 或跨进程恢复验收）
- [x] 实现 candidate 的 provenance、confidence、lifecycle state 和 source event refs（MemoryCandidate 最小领域子集）
- [x] 实现按 project / goal / task 的确定性 metadata retrieval（`MemoryCatalog` 稳定过滤/排序；controller 显式接口约束当前运行 scope，在安全边界后经独立 PolicyGate 审计再读取，记录 requested/filtered/used；used 仅表示 returned_metadata_only，不是模型使用、prompt 注入或后续使用授权。非空工具白名单须明确允许 `retrieve_memory_candidates`）
- [x] 为 candidate 提供本地 JSONL metadata persistence（`MemoryStore` 在锁内校验并拒绝重复 ID，`read_catalog()` 复用 catalog insert，保留 lifecycle，错误按物理行报告；整份加载，不做 source-event 自动解析、promotion 或授权）
- [x] 记录候选写入、检索三阶段、发布决策及项目接受事件。显式发布要求审核、策略和一次性审批，见 `tests/memory_store.rs`。
- [x] 从可信存储快照复核项目接受证据（`21ff9b1`），保留候选原生命周期。
- [x] 将接受记录接入检索激活，验证跨存储一致性和失效处理（`91456b9`，可信宿主按 ID 检索项目版本 1；三库快照、撤销、时效和工具版本回归见 `tests/memory_store.rs` 与库单测。不是自动采用或跨库原子事务）。
- [x] 明确 Phase 1 不启用 vector index、graph index、global auto-promotion 或 cross-project implicit visibility（[Contracts §十三](PHASE_1_CONTRACTS.md) 与 [Memory Scope Contracts](MEMORY_SCOPE_AND_LIFECYCLE_CONTRACTS.md) 均明确列为非目标）
- [x] 定义 `EvidencePack`、`WikiPage`、`WikiRevision` 的 Phase 1 子集（scope/lifecycle/version、逐 claim citation、来源哈希绑定、Redactor、opaque Debug、UTC 时效和未知字段边界见 `src/wiki.rs`、`src/wiki/evidence.rs`、`tests/wiki_contracts.rs`；这是结构一致性，不认证来源真实性或授权）
- [x] 实现通过验证结果生成项目范围 `WikiPageCandidate`（`record_source_wiki_candidate` 仅复用已完成 source byte-readback 历史；检查当前字节、批准链、撤销和事件锁，追加可幂等回放的候选事件；测试明确声明功能测试未运行。候选不自动发布）
- [ ] 实现 wiki-first 查询、source citation、expiry 和 revalidation 事件（可信宿主库入口 `query_project_wiki` 已支持项目主题查询、逐项证据回链、过期降级和复核事件；默认运行时优先查询及可信发布目录接线尚缺）
- [ ] 实现低风险项目页自动发布，高风险/global/cross-project 只生成 candidate

验收：

- 写入一轮 fake loop 后，event/state/trace 都能查询
- 进程重启后能读取 current state
- trace 文件可被 `tail` / `rg` 阅读
- candidate 可用 `validate_source_events` 对调用方已授权事件集合做引用唯一性与 project/goal/task 身份校验；不是 EventLog 自动接线或来源真实性证明，insert 不自动执行该校验；project scope 检索不会返回其他项目的候选
- memory candidate 不会自动变为 global policy、skill 或 model routing
- Wiki 页面可以反查 EvidencePack/source ref，过期页面不会直接支撑高风险动作

### P4. ToolRegistry

- [x] 定义 `ToolProfile`
- [x] 注册只读工具
- [x] 注册 shell / command 工具的受控包装（固定 argv 的只读 `git status` / `git diff`；不接受 shell 字符串）
- [x] 为每个工具配置 side-effect class
- [x] 为每个工具绑定 risk level
- [x] 读取 baseline tool recipes

验收：

- 未注册工具不能调用
- 工具调用前能查到 side-effect class
- `rg`、git status、Markdown link check 至少有 recipe

### P5. PolicyGate

- [x] 实现工具调用前 policy check（LoopController 先通过 PolicyGate，才调用只读执行器）
- [ ] 实现文件写入前 policy check（bounded Markdown controller 已接入 policy、生命周期安全边界及强制 checkpoint/ledger 审计门禁；通用模型驱动文件写入仍未完成，保留整体待办）
- [x] 实现高风险动作升级到 human approval
- [x] 实现 forbidden tool 阻断
- [x] 实现 policy decision event 记录

验收：

- 低风险只读工具允许执行
- 未授权写操作被阻断或要求审批
- policy decision 可在 event log 中复盘

### P6. LoopController

- [x] 支持 Task 状态合法迁移和非法迁移拒绝（领域状态机与成功前置条件已有 `tests/domain_contracts.rs` 回归；TaskRun/Attempt 命令 lineage 与持久恢复仍待完成）

- [x] 实现 `single_agent_loop` skeleton（只读 observation loop；无模型、工具和文件副作用）
- [x] 实现 `react_tool_loop` 的最小 step 流程（策略检查 + 受控只读 `git status` 执行）
- [x] 实现 `plan_execute_loop` 的最小阶段状态（显式 `Planning -> Executing -> Verifying -> Completed` 生命周期；活动阶段可失败，阶段推进先通过审计再更新 controller 内存状态；不执行计划内容、不自动重规划、不代表持久恢复）
- [ ] 支持统一的 step start / complete / fail（`LoopStep` 领域对象已有 complete/fail 终态方法；model step 有 start/complete/fail 事件，observation 已补进度/审计错误的运行终态封口，不以 step_failed 覆盖已尝试记录的完成事件；审计不可写时仅保证进程内封口，不代表持久恢复；plan_execute 的统一接线仍待完成）
- [ ] 支持 stop condition（controller 已提供显式评估 API：识别 loop 终态、策略审批标记、step/tool/model-call 预算耗尽及 no-progress，并为连续相同条件去重写入 metadata-only 事件；bounded `run_resolved_model_loop` 已在完成、typed 停止错误及迭代预算出口调用该 API，审计成功时保留原决策/错误。预算停止关联实际 step/pack，零次迭代及较低 caller 上限有审计；pause→resume 清除旧暂停去重标记。R02 已保留原停止错误、审计错误和只读 Provider 收尾错误。仍未统一接入所有执行入口，也未自动迁移所有 loop 状态；human-required/side-effect-uncertain、审计失败后的安全恢复与整体 stop 闭环仍待完成）
- [ ] 支持失败后 reflection summary（`reflection_summary` 提供 metadata-only builder 和只读 CLI 查询 `execution reflection <config.json> <goal_id> <loop_run_id> <task_run_id>`，按完整 EventLog 连续序号回链失败/验证事件并校验初始 Attempt 身份；验证阶段失败同时进入两类引用，fallback/recovery/upgrade/draft-switch 转换在无完整持久 lineage 时 fail-closed。查询不创建/修复日志，缺失或不完整日志固定报错；尚未由失败运行自动调用或持久化，也不推断终止原因，故正式验收仍未完成）
- [x] 实现 LoopBudget 与 NoProgressTracker 的领域级停止规则
- [x] 实现 `UserCommandInbox` 持久化、command_id 幂等和按 loop 的 pending 读取；LoopController 已在安全边界应用 `pause` / `resume` / `cancel` / `takeover`，普通恢复不能解除人工接管
- [x] 增加注入式完整行 `CommandPoller`，并提供 poll → validate → submit → 下一安全边界 apply 的 controller API；真实 OS stdin 和后台 polling 仍待完成
- [x] 实现 `GoalRevision` / `PlanRevision` 的最小可序列化契约与旧 revision 失效（仅领域 metadata/stale-plan boundary；不接后台 takeover、自动重规划或审批恢复）
- [ ] 实现 `InterruptRequest` 的安全边界和 `side_effect_uncertain` 分支（已验证[暂停与取消](PHASE_1_VALIDATION_PLAN.md#中断和拒绝引用复验)、[人工接管](PHASE_1_VALIDATION_PLAN.md#人工接管复验)、[受限拒绝待审批动作](PHASE_1_VALIDATION_PLAN.md#拒绝待审批动作复验)和写入不确定时等待人工；通用高风险动作拒绝、完整后台控制面和跨进程续跑仍待接入）
- [x] 实现 `LoopBudget` 与 `NoProgressObservation`，达到上限后停止自动重试（fixture/resolved model step 已接入基于 `model_id + goal_id + observation` fingerprint 的重复请求检测；完整 action payload、plan revision、失败分类和跨进程恢复仍待完成）

验收：

- 能跑完一个无文件修改的只读 loop
- 能跑完一个有文件修改和验证的 dev loop
- 每个 step 都有 event 和 trace
- 插话不会清零 TaskRun budget、Attempt lineage、retry 或 no-progress counter
- [ ] 重复动作、重复失败和重复计划均能触发 `no_progress_detected`（当前仅已验证 model-step fingerprint 的重复请求检测；其余场景待实现）

### P7. RecoveryCheckpoint

- [x] 实现 checkpoint metadata JSONL 写入
- [x] 记录 checkpoint 与 goal / loop / step 的关系（workspace-edit 路径写入三者标识）
- [x] controller checkpoint hash 改为实际 regular FD 的完整 2 MiB 有界读取，保留路径绑定 hash 格式和 source hardlink；expected/replacement 写前限额及完整 UTF-8 Markdown tool verifier 一并接线，展示读取不变。合成回归已通过；全量/提交/主线状态见本片验证记录，不代表写入 CLI/live 或自动恢复完成
- [x] 记录 checkpoint 前后的文件 diff boundary（workspace-edit checkpoint JSONL 只保存路径绑定的边界 hash，不保存正文或实际 diff；独立 snapshot private record 保存 bounded 正文，采用 content-only hash，与旧 checkpoint hash 不通用）
- [x] 记录 checkpoint 覆盖范围（当前为 workspace-edit action 指定的相对文件路径，非通用多文件范围）
- [x] 记录不可恢复 side effect 引用（当前写入 step 级 side_effect_ref；`SideEffectAuditStatus::Uncertain` 与 restore-audit typed signal 已实现；外部不可逆动作的完整处理仍待完成）

验收：

- bounded Markdown controller 修改前强制 checkpoint/ledger 配置与审计成功，policy Allow/approved 不能绕过；修改后记录 before/after hash 和验证结果。默认 controller 不自动捕获 snapshot，不保证后置审计故障自动 rollback
- 独立 `WorkspaceSnapshotStore` 已有 Unix-only 单个既有 UTF-8 Markdown 文件的 capture/显式 restore primitive：1 MiB 正文、6 MiB + 64 KiB record 上限，workspace 外私有 owner/权限与 project/goal/workspace/scope/path 绑定，并校验当前 content hash。一致时才执行恢复；审批不属于 storage primitive，而由 controller 唯一授权入口通过 PolicyGate、`ApprovalScope::Once`、ApprovalStore 和 SideEffectLedger 完成。人工修改导致 hash mismatch 时拒绝；正文不进入公共 metadata/错误或自动模型/事件上下文。权限非加密/同用户隔离、不抗恶意并发，replacement 后 sync 错误须检查。
- [x] 以 opt-in 方式将 `WorkspaceSnapshotStore` capture/显式 restore 接入 bounded Markdown controller：仅在调用方配置 snapshot store 时 mutation 前 capture，restore 仅由 trusted caller 显式批准并通过 controller binding、snapshot integrity 与 expected current content hash 检查；verification failure 不自动 rollback，不恢复 TaskRun/Attempt、进程或外部副作用
- [x] 将 controller 的显式 restore 纳入统一 PolicyGate、approval store 与 SideEffectLedger 授权/审计路径（`restore_workspace_snapshot_with_authorization` 是唯一 controller restore 入口，强制 metadata-only `ApprovalScope::Once`、snapshot preflight 和 ledger 生命周期；不接受模型 action）
- `CheckpointStore::latest_for` / `latest_for_loop_step` 可按 loop/step 流式查询最后追加的 checkpoint，解释已记录 hash 和 recoverability，给出 `NoAction` / `RestoreRequired` / `ManualIntervention`；非法或歧义 hash、未知 changed-hash 恢复状态和矛盾的 no-write 标记不自动放行
- `CheckpointStore::latest_for*` 查询不重算当前 workspace hash、不校验 snapshot、不执行 restore/replay；这些限制属于只读查询，不否定独立 primitive 的显式文件恢复。查询仍全日志扫描，单条记录大小仍影响内存
- checkpoint 不声称恢复未记录的外部动作；`side_effect_uncertain` 现在会进入 typed uncertain signal 并禁止自动执行，但统一人工处理、补偿或恢复决策分支仍待完成

### P8. SideEffectLedger

- [x] 定义最小 side-effect record schema
- [x] 实现 tool call 到 side-effect event 的记录（只读工具和 workspace-edit 执行路径已写入 TraceStore/SideEffectLedger；并非所有 tool-call registration 都自动产生 ledger record）
- [ ] 支持 read-only、本地可逆、部分可逆、可补偿、不可逆、人工处理的完整分类与状态机（已有基础 `SideEffectDisposition` 派生映射、`SideEffectAuditStatus` 解析及 typed `Uncertain` fail-closed 门禁；部分可逆、补偿、不可逆动作的完整恢复/补偿状态机及执行协调仍未实现）
- [x] 高风险副作用要求 policy gate（workspace-write 已经过 PolicyGate，并在需要时走 approval/checkpoint；uncertain 状态禁止自动执行，但不可逆动作和统一人工处理仍待完成）

验收：

- 已接入的只读工具和 workspace-edit 执行路径有 side-effect 记录或明确 class；通用 tool-call registration 覆盖仍待完成
- 当前未实现的不可逆动作默认不能自动执行；完整不可逆分类和人工处理状态仍待完成
- checkpoint metadata 能查询当前记录的 side-effect boundary；restore/replay 前的完整边界协调仍待完成

### P9. GoalAlignmentCheck

- [x] 实现 root/stage goal 对齐检查报告
- [x] 检查 scope / out_of_scope
- [x] 检查是否需要 human intervention（受控 Markdown 写前检查范围与宿主绑定的阶段目标；不做自然语言语义推断）
- [x] 将检查结果写入 event log（`goal_alignment_checked` 关联步骤，见 [V9](PHASE_1_VALIDATION_PLAN.md#v9-goalalignmentcheck)）

验收：

- 故意偏离任务时能产生 warning 或 block 建议
- 检查结果能关联到 step_id

### P10. DriftGuard

- [x] 检查修改文件数量
- [x] 检查 diff 行数
- [x] 检查核心文件触碰
- [x] 检查大规模重命名 / 删除（静态 `evaluate_with_changes`，须提供完整结构变更；普通摘要不能推断重命名或删除）
- [x] 输出 allow / warn / require_checkpoint / require_human_approval / block

验收：

- 小范围文档修改允许
- 大范围无关修改触发 warning 或 approval
- 核心配置修改触发更高风险决策

### P11. Baseline Tool Recipes

- [x] ToolUseErrorEvent 能关联原始 tool call、failure category 和 LessonCandidate（`source_event_ids` 精确引用持久化的 `tool_call_failed`。可显式生成项目范围的待审 recipe candidate，不自动启用）

- [x] 写入 shell safe quoting recipe（`ToolRegistry::recipe` 和 `steerbox tool recipe shell-safe-quoting` 提供只读指南，Unix 测试回读 8 组字面参数，不增加 shell 执行权限）
- [x] 写入 `rg -F` recipe（`rg_fixed` 固定字符串、固定 argv、workspace scope 与 bounded 输出）
- [x] 写入 git status / diff read-only recipe（固定 executable/argv、workspace scope、bounded 输出与超时）
- [x] 写入 Markdown link check recipe
- [x] 写入 file write verification recipe（固定 workspace path + `sha256:` hash，bounded 读取，只返回验证元数据；不开放任意文件写入）

验收：

- ToolRegistry 能读取 recipe
- tool call 记录能引用 recipe id
- 失败工具调用能生成 recipe candidate

### P12. Model Registry、Prompt Resolution 与规则路由

- [ ] [中转完整性审计与提醒](PROVIDER_PROTOCOL_MATRIX.md#中转完整性审计与提醒) 已有 CLI 模型名差异提示和质量事件标记，包含协议解析后决策无效的失败路径。待核对本机组包、允许别名与计量证据。协议解析前失败或未见证的上游输入仍为未知。
- [x] 实现静态 `ModelRegistry` 和 `PromptRegistry`（注册及 registry JSON 反序列化重验标识/关联；`ModelRegistry`/`RuntimeConfig` 对 `auth_ref` opaque reference 和 endpoint URL 认证材料的 focused 回归已通过；opt-in resolved bridge 已接线，所有入口自动解析与 live provider E2E 尚未完成）
- [x] 建立 provider-neutral OpenAI-compatible adapter、fake transport 和严格错误分类；新增 non-stream HTTP transport、注入式 credential resolver、localhost 安全集成测试和显式 no-redirect/no-retry/response-limit 边界；完成 secret-free profile → provider adapter 绑定（focused 测试通过；配置绑定不调用 resolver、不读取环境变量、不发起网络请求；wire body 不包含 `auth_ref`，transport 只在出站边界解析引用并加入请求头；非 `openai`/`openai-compatible` endpoint 会在 resolved bridge 发送前拒绝；已缓冲 SSE 解析按完整空行 frame 处理多行 `data` 与 CRLF，不意味着 HTTP streaming transport 已交付）
- [x] 增加独立 Anthropic non-stream protocol adapter（独立 `x-api-key` / `anthropic-version` envelope、状态分类、响应解析和 secret-free auth_ref 校验）；HTTP transport、profile binding 和 localhost/fake focused coverage 已有，live credential/provider 调用仍未验证
- [x] 建立 provider-to-`ModelAdapter` bridge（仅接受严格 `decision`/`summary` JSON envelope；固定输出契约放 system，用户目标与 observation 作为 JSON 编码数据放 user，不升格为 system/developer；fake transport 实际请求体已有回归，不代表完整 prompt 解析或提示注入防护）
- [x] 增加 bounded foreground provider runner 库/CLI 入口（加载并重验 profile、冻结 prompt/route、接入 resolved LoopController、ModelCallStore 与 metadata-only ToolCallRecordStore；OpenAI-compatible 与 Anthropic 均有 library-only 注入式 transport seam；bounded Markdown 的 mutation/verification ToolCallRecord 生命周期有 focused 回归；CLI 默认使用拒绝型 resolver，未配置可信 resolver 时 fail-closed，不代表 live provider 已接通）
- [ ] 接入至少一个真实网络 model provider（HTTP transport 和 secret-free profile/auth_ref 绑定已通过 focused 回归；历史获准 Chat live 成功见 `LIVE_CHAT_READONLY_VALIDATION_2026_11_25.md`，不代表当前安装版开发任务 P1-P4 已通过验收，当前验收状态以 `PHASE_1_DELIVERY_STATUS.md` 和 `PHASE_1_VALIDATION_PLAN.md` 的对应记录为准）
- [x] 将既有resolved多步只读循环接入双协议provider库入口：显式workspace/Markdown授权、action/verifier预检、同TaskRun次数/token预算、语义验证失败停止、真实StateStore/ExecutionQuery投影证据；只读范围不等于通用coding agent，Unix以外fail-closed，契约见`BOUNDED_READONLY_PROVIDER_LOOP_CONTRACT.md`
- [x] 新增该bounded只读runner的独立CLI：打开store前校验七条runtime路径及state路径、协议自动分派、保留原执行错误、输出真实停止原因；合成双协议与路径/状态回归已通过，见`BOUNDED_READONLY_PROVIDER_CLI.md`；获准live验收仍待完成，不放开HTTPS门禁
- [x] 新增 `loop preflight-readonly` 离线本地准备检查：复用上述参数、profile/scope 和八目的地门禁；不解析凭据、不联网、不打开 stores、不预留身份。9 项合成回归通过；可写性、transport、历史内容/身份及实际工具语义均不在预检范围，不能据此勾选 live 或完整 Agent E2E
- [x] 新增 `config check-credential` 离线检查：按精确本地 model ID 检查环境凭据引用，输出固定状态 JSON，只有 ready 返回 0；合成 CLI 回归和安装脚本检查不联网、不改运行目录。它不验证中转站认证、余额或真实模型可用性，真实调用仍需显式 `--credential-source env`
- [x] 验收 bounded Markdown library 的纯 pre-open 十路径/可选 state 检查、冻结 workspace 身份、模型前后复核及双协议 resolver；14 项新增及既有 15 项定向、全量 907 项通过，契约见 `BOUNDED_MARKDOWN_RUNTIME_GATES.md`。后续共享 store 已分片接入安全 FD I/O，用户写入 CLI/live 仍须实际执行链复审及获准验收；本地 metadata 检查不等于原子保护或零审计副作用
- [x] 新增 `loop preflight-markdown` 纯离线预检 CLI：复用 Markdown library 的 prepare/runtime 门禁，既有 runtime 与 workspace 须双向不嵌套；固定错误不回显输入，内部不授权，不解析凭据/历史、不联网、不打开 stores、不写运行文件或执行修改。17 项新测试及既有37项通过，规格/质量审核通过；全量/提交/主树复验见验证计划和外置收据。合同见 `BOUNDED_MARKDOWN_PREFLIGHT_CLI.md`；执行片另见下项，状态/取消及获准 live E2E 仍待完成
- [x] 验收 `loop provider-markdown` 单动作执行 CLI（合同见 `BOUNDED_MARKDOWN_EXECUTION_CLI.md`）：强制 `--authorize-markdown once`，本次 scope 的可信宿主授权而非持久 ApprovalStore/可恢复 Once；默认拒绝凭据解析、显式 env 引用、双协议 runner、十一目的地及 runtime 双向隔离、历史身份 guard、投影前重查、执行错误优先和投影失败不报成功。定向75项、隔离树全量1284项、严格Clippy/build/fmt/diff及独立规格/质量审核通过；提交/主树复验见验证计划和外置收据。不包含 live、status/cancel、多步/Bash、重试/fallback 或恢复
- [x] 接入 secret-free `LocalFixtureModelAdapter`，并记录结构化 model decision 事件
- [x] 配置 cheap/fast、strong/slow、specialized、evaluator 和 local profile fixture（`tests/fixtures/model_roles.json`；`tests/model_role_fixtures.rs` 验证角色/能力、风险、预算/延迟、隐私及 fallback 候选过滤；均为虚构配置，非实测模型能力/价格或 live provider 验收）
- [x] 实现按 task type、agent role、能力、风险、成本和延迟过滤与排序的规则式路由，并通过 `ModelAdapterRegistry` 接入 LoopController（需审批时 fail-closed；审批恢复尚未实现）
- [x] 定义、校验并持久化 `RouteDecision` 到 EventLog；routed 模型调用的开始/成功/失败事件关联 route ID
- [x] 实现按 prompt ID/version、role/task 的最小 prompt binding 查询
- [x] 接入 provider/model 兼容条件及角色、任务、skill 和上下文分层，形成可冻结的 `ResolvedPromptPack` 并由 opt-in resolved bridge 使用（fake/localhost 请求已验证模板实际进入最终 messages、logical model 与 wire model 分离、wire body hash 一致；resolved controller 审计路径已接线）
- [x] 定义并校验 `ModelCallRecord`、prompt 版本和验证状态，提供独立 append-only `ModelCallStore` 及有界 `read_page(offset, limit)` 查询（opt-in resolved controller 成功记录与 adapter-error 分支的独立 `ModelCallFailureRecord`/failure JSONL 已接线；失败审计不存原始 provider error 或伪造 response facts，审计错误 fail-closed；resolved-provider local contract fallback 已建立子 Attempt 并保留失败 JSONL；live provider、resolved fallback 的生产接线与 live 验收及完整验证结果仍待完成）
- [x] 定义并校验版本化 `ModelActionEnvelope`、路径范围和 verification contract；fixture/resolved provider 的只读 action 已接入模型输出→PolicyGate→ReadOnlyToolExecutor→verification，并写入最终 `ModelCallRecord` 审计；bounded Markdown runner 已接入模型动作 controller 的 PolicyGate、checkpoint／side-effect ledger、写后验证与失败证据，失败不自动恢复；只读工具 raw output 已从 EventLog/TraceStore/SideEffectLedger 脱敏；模型驱动 Markdown CLI／生产接线、多步写入、通用文件写入／Bash、真实 provider、完整 artifact 与跨进程恢复仍待完成
- [x] 实现能力兼容、非静默的 fallback 事件（routed fixture/model-adapter 路径仅对 retryable provider failure 按声明顺序切换；新建父链可追踪的 Attempt，只引用实际追加的事件，累计预算与 no-progress 不因 fallback 重置；不可恢复失败/额度耗尽后关闭运行；resolved-provider local contract fallback 已有候选 route/prompt 重新解析、子 Attempt／父链、共享累计预算、失败 JSONL 和非静默事件；生产接线、相关分支与 live 验收及跨进程恢复仍待完成）
- [ ] 端到端验证 registry、prompt、provider request、trace、event log 和 checkpoint 均不保存认证明文（registry/config 的 auth_ref 与 endpoint 边界 focused 回归已通过；`ToolCallOutput::redacted_for_model()` 已提供模型交接边界，多步只读 `run_resolved_model_loop()` 已强制通过该边界构造下一步 observation；全链路审计脱敏与 live 验收仍未完成）

### P12.2 紧凑交互与结构化进度边界

- [x] 明确 CLI/TUI/Web 共用结构化 `ProgressEvent`/execution projection，不由各 UI 重新解释事实（设计已记录；当前不代表 TUI/Web 已实现）
- [x] 将 CLI 默认输出收敛为短状态、当前动作、耗时/预算和结果摘要；长参数、trace 和历史改为详情查询（[布局合同](CLI_OUTPUT_FORMAT.md)；宽屏显示本轮耗时和步数预算，窄屏、管道与受控 Markdown 保留各自限制）
- [x] 验证 progress/action 生命周期逐事件 flush，且不输出 API key、endpoint、auth_ref、凭据响应或未授权正文（[V18](PHASE_1_VALIDATION_PLAN.md#cli-进度布局验收)；只读和受控 Markdown 动作含中断与输出故障，不替代全链路凭据验收）
- [x] 验证低风险只读动作、路由建议和性能档位升级不触发重复人工询问；安全边界触发时输出短拒绝原因和可查询审计引用（[V26 离线验收](PHASE_1_VALIDATION_PLAN.md#中断和拒绝引用复验)覆盖只读响应、策略与目标阻断、受控 Markdown 动作拒绝、路由审批和单级升档安全阻断；无审计事实不生成引用。完整凭据隔离和真实中转另行验收）
- [x] 定义[窄屏、宽屏和非交互 stdout 的稳定格式](CLI_OUTPUT_FORMAT.md)，避免大段竖向输出和无意义横向空白（进度已接线，使用 TTY 的 COLUMNS 提示，不代表系统窗口实时缩放）

本项不提前实现完整 TUI/Web control plane；OpenCode 的鼠标交互、DeepSeek Harness 的历史时间线和 Codex 的 TUI 可达性作为后续 adapter 设计参考。

### P12.3 受约束的主动自适应路由

- [x] 定义 `EffectLevel`（fast/balanced/strong/x_high）、`QualityAssessment` 和 `AdaptationDecision` 的版本化契约（`src/adaptive_routing.rs`；focused contract tests）
- [ ] 将结构化输出、verification、工具结果、超时、截断、usage、延迟和无进展计数接入质量评估（`QualityObservation` 与 fail-closed `QualityAssessment::from_observation()` 已完成；resolved provider call 的 metadata-only `model_quality_assessed` 已关联可选用量、缓存读写、适配器耗时、明确截断及无进展计数，并保留缺失与零的区别。普通适配器测量、更多截断来源、统一质量信号分类及测量驱动策略仍待完成；不得把测量采集等同策略升级/重路由）
- [x] 将 profile 显式固定效果配置接入配置 HTTP factory、foreground 和 bounded Markdown 共用装配 helper（配置与公开变异重验；四档/no-effect 请求 body/hash、非法 Markdown 零执行、Anthropic 明确拒绝已有回归；仅在测试模块向生产共用 helper 注入 loopback transport 验证 HTTP 出站，生产 HTTPS 门禁不变，不代表 live 或自动升级）
- [ ] 实现当前 TaskRun 内的单级效果升级，受总预算、最大 Attempt、最大重试和冷却窗口约束（显式 opt-in 的 `run_resolved_upgrade_model_step()` 库入口已接入：宿主质量驱动单次相邻升档、真实新 Attempt/Route/PromptPack/Call、父证据保留、累计次数预算及 child 再验收；一次上限不允许反复升降，无额外循环。纯观察 foreground 新入口接线见 `FOREGROUND_EFFECT_UPGRADE_CONTRACT.md`，必须由可信宿主提供 evaluator；CLI自动质量判断、Markdown/Anthropic升档、发送前预留硬上限、金额预算和统一测量仍未完成，故整项不关闭；安全/动作/脱敏及解析拒绝不升级重调）
- [x] 实现TaskRun已报告token累计与后续发送门禁（`REPORTED_TOKEN_BUDGET_CONTRACT.md`）：默认关闭、首次调用前显式启用、逐字段未知不计零、checked累计、重复ID不重发、成败共用账本、审计/进度故障阻断；恢复与升档累计有独立回归。库片历史全量64套/774项、严格clippy、lib/bin build、fmt/diff通过。不是单请求硬上限、金额预算或live验收。
- [x] 将已报告token门禁接入顶层可选`reported_token_limit`和既有runner（`REPORTED_TOKEN_RUNNER_CONFIG_CONTRACT.md`）：缺省/null关闭、0启用首发拒绝、非法值固定诊断；prepare冻结额度，OpenAI/Anthropic foreground及Markdown双协议共用门禁，零send/零resolver/零invocation及正额度私有快照有回归。该历史切片master独立全量783项、严格clippy、lib/bin build、fmt/diff通过；本身不新增自动升档或CLI参数。新显式foreground升档入口复用同一TaskRun账本，不提供跨运行累计配额或完整TaskRun持久恢复；串行同历史身份重用门禁见下一项。
- [x] 增加 provider runner 历史身份启动前门禁（`PROVIDER_RUN_IDENTITY_GUARD_CONTRACT.md`）：OpenAI/Anthropic foreground与Markdown共用检查，任意事件顶层或typed aggregate的loop/task身份、成功/失败模型历史的task或精确next call ID冲突即发送前拒绝；坏历史固定错误无source。仅可信串行caller、同一日志集合，不是并发原子认领、日志丢失后安全重发、跨运行配额或完整恢复。
- [x] 独立复现并修复跨loop同名step的StateStore投影冲突（`LOOP_SCOPED_STEP_PROJECTION_CONTRACT.md`）：投影按loop→step嵌套索引，公开`step(loop,id)`无歧义查询；明确loop的terminal不跨loop回退，缺省loop只接受全部候选唯一匹配。同名双步骤及双协议foreground共享日志查询有回归；新嵌套JSON可round-trip，旧非空flat投影需从原EventLog重建，不做自动迁移。不改变provider/controller/call ID，不代表完整CLI/live/任务恢复。
- [x] 实现 retryable provider failure 的新 Attempt／新 RouteDecision／失败证据保留；禁止静默覆盖原 Attempt（普通 routed 与 resolved routed controller 已接入 `plan_adaptation()` 门禁，并保留父 Attempt 失败 evidence；完整质量驱动 controller 仍待完成）
- [x] 修复resolved模型白名单旁路（`RESOLVED_MODEL_ALLOWLIST_CONTRACT.md`）：共用路径同时约束request/route模型，routed首选与fallback在resolver前检查，拒绝fallback不创建child且保留原失败；空白名单仍不限制，四个候选resolver/binding错误出口由下方独立增量处理。
- [x] resolved routed候选失败收口（`RESOLVED_ROUTED_FAILURE_CLOSURE_CONTRACT.md`）：primary/fallback的resolver及候选校验失败终结三层状态，保留预算/证据，审计失败优先返回且修复日志后仍不可重发；不含后续route binding/adaptation等出口。
- [x] 普通OpenAI-compatible/Anthropic foreground调用失败的runner终态收尾（`FOREGROUND_FAILURE_CLOSURE_CONTRACT.md`）；保留合法routed fallback，不将共享resolved错误路径一律提前终结。错误时保留预算/证据，非Running不覆盖；主代理全量852项通过。
- [x] controller构造期间初始进度回调失败的生命周期收尾：写入`loop_started`后若初始回调失败，追加`loop_failed`且不返回可运行controller；若终态回调也失败，保留初始回调错误，终态审计写入失败则优先返回审计错误。合成回调错误正文不进入审计。
- [x] 校验自适应决策不能改变 provider allowlist、endpoint、auth_ref、隐私等级、工具权限和安全底线（契约决策不携带这些字段；route planner 只返回已声明 fallback）
- [ ] 对低质量、不可重试、安全阻断、预算耗尽分别生成可解释的 metadata-only 审计事件（resolved 效果升档的步骤、模型调用、Attempt 预算耗尽现记录 route/step、固定停止原因、预算类别与质量 signal；升档观察遇安全/策略阻断、其他非授权质量状态或 child 验收失败均记录 status/signal 后停止且不再请求；resolved retryable fallback 链耗尽也记录 route/step/status/signal；跨所有 provider/adapter 的统一自适应事件矩阵仍待完成）
  普通路由的主模型和备用模型不可重试错误、步骤入口预算耗尽已补停止事件和审计故障回归，见 [V37](PHASE_1_VALIDATION_PLAN.md#v37-普通路由停止审计)。
- [x] 用 fake/localhost provider 覆盖 Verified、NeedsUpgrade、Retryable、Blocked、Failed 和预算耗尽分支（[离线质量矩阵](PHASE_1_VALIDATION_PLAN.md#离线质量矩阵)，不代表跨适配器自动路由已完成）
- [x] 将两协议决策 parser 的 JSON 语法、结构、空摘要、动作合同及脱敏拒绝区分为无正文 typed 诊断（公开错误契约变化；controller 审计仍为 `response_unmappable`、质量仍保守失败，不授予重调/升级；保留首先拒绝而非完整安全结论）
- [x] 让 resolved 解析/后置边界失败保留已知的安全 usage/hash/finish reason 证据；未知用量保持未知，本failure-evidence切片不实现累计预算；已报告token累计与门禁见独立条目，金额预算仍待完成，不能将八维次数预算当作计费预算（`ResolvedCallFailure`/`ResolvedCallEvidence` 已接入 OpenAI-compatible、Anthropic、Markdown wrapper 和 controller；focused 101项、全量62套/733项为该切片历史验收，严格 clippy、lib/bin build、fmt/diff 均通过；不代表自动升级生产入口、金额预算或 live provider 已完成）

Phase 1 不实现跨任务在线学习、并行 quorum、自动修改全局路由配置或根据单次异常永久调整模型权重。

历史验证记录（2026-10-11）：`loop_controller` 25 项、`provider_model_adapter` 7 项、`resolved_provider_model_adapter` 11 项、`model_call_controller_audit` 6 项 focused 测试通过；当轮 focused clippy 通过，构建产物写入 `/tmp/steerbox-phase1-target`。此记录不是当前工作树的完整验收。

此前核验（2026-10-13）：master 独立执行 `CARGO_TARGET_DIR=/tmp/steerbox-phase1-target CARGO_BUILD_JOBS=2 cargo test --offline --tests --quiet`，退出码 0，所有测试目标通过；现有 acceptance 测试仍有 unused variable / unused mut 警告。该次执行包含 Anthropic 7 项、provider bridge 12 项、resolved provider 11 项、本地脱敏 14 项及审批接入 3 项；之后新增测试或修补须重新验收，不能沿用这次结果。该记录当时尚未覆盖后续 checkpoint hash、routed fallback 和 side-effect disposition 切片。

本次 focused 复核（2026-10-13）：`model_registry` 6 项、`config_anthropic_binding` 8 项、`model_call_store` 23 项、`model_call_controller_audit` 18 项全部通过；该结果只证明当前 focused 切片，不替代全量 fmt/clippy、live provider、常驻 runtime、完整审计脱敏、fallback 或跨进程恢复验收。

历史核验（2026-10-13，非当前复跑）：`cargo fmt --all -- --check`、`CARGO_TARGET_DIR=/tmp/steerbox-phase1-target CARGO_BUILD_JOBS=2 cargo clippy --locked --offline --lib -- -D warnings`、`CARGO_TARGET_DIR=/tmp/steerbox-phase1-target CARGO_BUILD_JOBS=2 cargo test --locked --offline --tests --quiet` 和 `git diff --check` 均通过。新增 routed fallback、checkpoint before/after hash、side-effect disposition/status focused 测试通过；全量 acceptance 仍有既有 `ui_responsiveness_test.rs` 的 unused `mut` / unused variable 警告。该结果仍不代表 live provider、真实 credential store、resolved-provider fallback、Attempt lineage 恢复、后台常驻接管、文件写入/Bash 全工具面或完整 Phase 1 已完成。

验收：

- 低风险只读任务可路由到 cheap/fast profile
- 高风险或高质量任务不会只按最低成本选择模型
- 切换模型会创建新的 attempt / route decision，而不是静默覆盖
- 每次调用能反查 provider、endpoint、model、prompt 版本、路由理由和验证结果
- 仅保存 `auth_ref`；测试 fixture 不包含真实 API key 或 token

### P12.1 执行策略选择器

- [x] 定义九个策略标识、显式 TaskFeatures 和纯规则选择器；风险复用 domain RiskLevel，有限值/范围校验及倍率不足拒绝已有回归
- [x] 实现安全预算分配：整数比值运算分配、既有授权/当前上限 clamp、消耗保留、进展/失败 guard 不放宽
- [x] 接入 opt-in `start_with_strategy` / `select_strategy`，记录选择/调整及审批介入事件；GoalContract 风险下限、审批前零动作、step/model/tool 预算和调整不补额度已有测试
- [x] pause/resume 不解除审批，不清零消耗或重复动作历史；PolicyGate forbidden/unregistered/allowed_tools 约束保持生效
- [ ] 自定义策略配置注册与验证调度接线（当前只有固定配置和验证频率元数据，不撤销 goal 验证要求）
- [ ] 策略状态/修订、预算和重复动作历史的完整恢复

验收：`tests/strategy_selector.rs`、`tests/budget_calculator.rs`、`tests/loop_strategy.rs`、`tests/loop_strategy_controls.rs`、`tests/strategy_audit_failure.rs`；策略主审计写入失败保留旧策略、额度和revision，同实例恢复原日志路径后下一修订仍连续；补充审批事件写入失败暂无独立注入测试。审批 resolver 尚未实现。协作和专业领域策略仅是元数据，不代表多 agent 或专业领域 runtime。旧 start/fixture CLI 不自动选择策略；新 start_with_strategy 不是跨实例恢复入口。

### P13. Dev Agent Vertical Slice

失败反馈的实现顺序、诊断投影、Attempt/预算绑定及回归要求见[专项合同](P13_FAILURE_FEEDBACK_CONTRACT.md)。该合同描述目标，不表示闭环已实现。

- [x] 输出只读 BoardProjection / JSON board fixture

- [x] 定义一个小型真实开发任务（Markdown 修改与链接验证）
- [x] 创建 goal
- [x] 加载上下文
- [x] 执行文件修改
- [x] 运行验证命令
- [x] 记录 checkpoint 和 side effect
- [x] 输出 run summary

验收：

- 任务能端到端完成
- event log 可复盘
- trace 可读
- checkpoint metadata 存在
- 验证结果明确

#### 普通源码任务复审

上方勾选项仅对应 Markdown 场景。以下按[固定对照任务](AGENT_CORE_CAPABILITY_BASELINE.md#固定对照任务empty-sum-v1)
跟踪通用能力，不能用人工提供的补丁或测试结果代替模型自主完成的证据。

部分进展：[合成传输测试](../tests/readonly_provider_loop.rs) 已覆盖在调用者授权的文件清单内，
按单文件摘要执行固定字符串搜索、再读取和验证同一文件并返回提案；搜索结果和读取正文仅进入后续模型请求，
审核日志不保存源码正文。执行器级回归覆盖 Unicode 长行截断、命中数上限及摘要漂移拒绝。
[独立命令](../README.md#授权生成源码提案) 已接通授权预检与私有提案交付，三协议仅用本机合成响应验证。
[发布测试](../tests/source_patch_apply_cli.rs) 已在独立审核和发布时从事件日志与私有文件重核并绑定
Project、Loop、TaskRun、Attempt、模型调用、完成事件、授权引用和原始决策摘要；来源错配、候选不符、审核后事件/私有文件漂移、
授权变更与审批重放均有拒绝回归。失败模型调用后的再次发送也由来源验证器拒绝；正常多步成功请求仍允许。
同 UID 有权限的进程绕过 advisory lock 直接改写日志不在保护范围内。仍缺真实模型自主搜索定位和功能验证。
[只读复验](../README.md#只读复验已发布的源码) 核对选定发布的事件、已消费审批和当前字节，不计入功能测试通过。
[固定样例](PHASE_1_VALIDATION_PLAN.md#产品内固定测试) 已接入独立构建和测试审批、数值核对及异常防重放。
另已接通已验证模型提案来源的固定构建和测试审批，合成来源的参考修复通过独立测试，注释版保持功能失败；
构建意图绑定来源身份和原始清单，人工路径兼容。已验证模型来源的其它候选可使用 build:4，
本地构建器回读实际产物，独立测试审批绑定回执及程序摘要；人工路径仍只接受两份校准候选。
历史验证及后续间歇性失败见[交付记录](PHASE_1_DELIVERY_STATUS.md)。仍限定固定接口、检查器、探针及校准环境，
已用合成中转验证同一受控 TaskRun 内原版失败与修后复测，重开仍需人工复核。
尚未证明真实模型观察该失败、自主交付或失败反馈修正。编译诊断尚未进入修正流程。

- [x] 本地预览和一次性批准单文件补丁，写后核对完整字节，见[专项验证](PHASE_1_VALIDATION_PLAN.md#受控源码发布与对账)。
- [x] 发布审批与执行从本地事件日志及私有提案重核来源身份，并绑定 TaskRun、Attempt、完成事件和决策摘要；合成回归覆盖缺证、错配、漂移、失败后重试和重放拒绝。事件日志协作锁不抵御同 UID 绕锁改写；真实中转上游身份仍不可证明。
- [ ] 模型在明确授权范围内自主搜索、读取、定位和提出可审查补丁，越界内容不进入请求。
- [ ] 对编译和测试单独授权，固定工具链、参数、输入版本、资源上限和隔离边界。隔离不可用时停止，不回退到任意宿主命令。
- [ ] 同一测试修前复现、修后独立通过。保留测试版本、退出状态和结果引用；编译失败不运行旧产物。
  - [x] 提供固定配方修前/修后声明的结构化绑定校验（`empty_sum::repair_pair::RepairPairEvidence::validate_claim`）：可信调用方单独提供期望身份和摘要；固定修前失败限定为目标检查器退出码 101，修前外部记录与修后宿主构建/测试记录使用不同结构类型。它仍只检查声明字段，不认证外部修前报告或宿主回执来源，不执行测试，不能关闭本项。
  - [x] 增加发布后原版反事实对照的独立构建、测试审批及双侧回执核验（`inspect-empty-sum-pair`；核对同一发布、工作区、测试定义与运行顺序）。这不是 Agent 修复前的真实失败观察，也不满足同一受控 TaskRun 的真实修前/修后闭环。
  - [ ] 将经过验证的真实修前执行及产品内修后复验接入同一受控 TaskRun，并持久关联来源事件与回执。
    已有[父任务启动与失败记录](PHASE_1_VALIDATION_PLAN.md#p13-父任务写入)和[只读回查](PHASE_1_VALIDATION_PLAN.md#p13-修前父任务回查)，新版[联合用例](PHASE_1_VALIDATION_PLAN.md#p13-单次修复预留与重建拒绝)已单独获准并通过一次。
    本地领取唯一子尝试时核对两个模型账本并预留纳美元上限。[新版 CLI 联合用例](PHASE_1_VALIDATION_PLAN.md#p13-报价与确认预留)已通过。
    [请求预检](PHASE_1_VALIDATION_PLAN.md#p13-单次修复请求离线预检)已绑定诊断、原文及实际编码摘要。
    允许单独申请或决定源码披露。可信宿主在另行取得单次费用确认后可记录本地调用扣账并消费许可。
    Linux [单次请求命令](P13_FAILURE_FEEDBACK_CONTRACT.md#operator-fee-confirmation)要求显式声明本次费用决定，
    输入 token 上限尚未证明，宿主必须取得明确的人工例外决定，不允许根据报价自动发送。
    重建拒绝普通 Retry 降级和父证据截短。领取后仅能重放一次绑定的调用扣账，
    [冷启动](PHASE_1_VALIDATION_PLAN.md#p13-调用扣账重放)要求复核，不推断实际费用。
    [单次请求](P13_FAILURE_FEEDBACK_CONTRACT.md#single-repair-model-invocation-v1)已用合成中转接通私有提案交付，
    [本地结算](PHASE_1_VALIDATION_PLAN.md#p13-本地结算重建)可重开核对，已支持[单独审批发布](../README.md#单独审批修复提案的发布)。
    已用合成中转验证[专用许可消费和源码发布](../README.md#发布已批准的修复)，写后回读保留原任务与第二次尝试。
    已接入[只读修后构建预检](../README.md#只读核对修后构建输入)及[独立构建审批](../README.md#审批修后构建)。
    已接入[同任务单次构建入口](../README.md#运行一次修后构建)和[只读测试预检](../README.md#只读核对修后测试输入)。
    已接入[独立测试审批](../README.md#审批修后测试)和[单次执行](../README.md#运行一次修后测试)，
    仍需结果核验与任务收尾、故障对账和真实中转验收。
    [发布前复现入口](../README.md#发布前复现固定样例)已接入独立构建、测试审批与只读回查；
    [同任务联合用例](PHASE_1_VALIDATION_PLAN.md#p13-同任务修后测试与重开)已验证两次尝试和累计预算，仍缺持久结果收尾。
- [ ] 失败时在剩余预算内根据证据修正或报告未完成。模型自述完成、字节一致或退出码为零不能单独计入验收成功。

### P14. Documentation Update

- [x] 更新 PHASE_1_CONTRACTS.md 的引用（当前实现状态在本 TODO、Scope 和 Validation Plan 中维护）

- [x] 更新 README 或开发说明中的运行命令
- [x] 更新第一阶段完成状态
- [x] 记录已实现能力和占位能力
- [x] 记录已知限制
- [x] 明确运行数据写入 `/temp/steerbox/<project_ref>/.steerbox/`
- [x] 增加 metadata-only execution history/query 投影、`execution list/show/page` CLI 和 detached snapshot 分页（底层仍使用 `read_all()`，不是 live cursor）
- [x] 明确用户插话、计划失效和死循环停止契约

验收：

- 用户能按文档跑最小验证
- 文档不把占位能力写成已实现能力

## 第一阶段暂不做 TODO

以下不要在第一阶段拆任务：

- 跨任务历史表现驱动的在线自适应多模型路由
- 多智能体 supervisor-workers
- 向量记忆检索
- 图记忆推理
- 自动 skill 生成
- 安全响应自动处置
- 插件市场
- 交互式 TUI/Web control plane
- 分布式 worker

## 完成定义

第一阶段完成必须同时满足：

- 一个真实开发任务端到端完成
- 事件日志完整
- trace 可读
- checkpoint metadata 可查
- side-effect ledger 可查
- policy decision 可查
- goal alignment 或 drift guard 至少触发一次有效检查
- 验证命令有明确结果
- 至少一次模型路由、prompt 解析和调用记录能通过 event / trace 复盘
- Task 状态迁移和 BoardProjection 重建至少各有一次通过记录
- 失败工具调用至少生成一次可审查 LessonCandidate
