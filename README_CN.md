# steerBox

[README.md](./README.md) | [English](./README_EN.md)

在一个安全、可控、可引导的环境中，通过软件开发、持续运维、安全评估与漏洞研究、安全运营四个专业方向，练习 Harness Engineering。

## 项目定位

`steerBox` 当前首先是一个 `learning-first` 的 Harness Engineering 学习项目。

它关注的核心问题不是“让 agent 会不会做事”，而是如何把下面这些能力稳定组合成一个可持续运行的 harness：

- 长时执行
- 约束控制
- 反馈闭环
- 支持人在环、无人值守、被动观察、主动审批与人工接管
- 行为可审计
- 决策与执行流程可追踪

## 四个专业方向

### 1. 软件开发智能体

当前关注：

- 长时间自动化开发
- 代码管理
- 测试执行
- 重构
- 开发工作流控制
- 持续反馈与持续修正

### 2. 持续运维智能体

当前关注：

- 服务健康、可用性、性能、容量和成本治理
- 部署和变更观察
- 故障定位、恢复编排和恢复后验证
- 混合云资源治理

### 3. 安全评估与漏洞研究智能体

当前关注：

- 授权安全审查与攻击面分析
- 漏洞研究与受控 PoC 模拟验证
- 授权渗透测试与攻击路径验证
- 有证据的修复复测

### 4. 安全运营智能体

当前关注：

- 持续接入并关联日志、告警、资产和威胁情报
- 调查漏洞、后门、病毒和 APT 相关线索
- 编排受控验证和分级处置
- 允许用户随时查询、审批、暂停、恢复或接管长期调查

说明：

- 与高影响安全动作相关的自动化，应默认建立在受控、可审计、可追踪和可介入的前提下
- 需要主动动作的场景，应按风险等级决定无人值守、被动观察、主动审批或人工接管模式

## 核心原则

- `safe`
- `steered`
- `auditable`
- `traceable`
- `human-steerable`
- `long-running`
- `feedback-driven`

## 当前状态

- 第一阶段主语言和构建工具已确定为 `Rust` + `Cargo`
- 当前已实现并验证领域契约、配置校验、append-only JSONL EventLog（含分页读取）、StateStore 重建/持久化、Trace/Checkpoint/SideEffect 记录、GoalAlignment/DriftGuard 最小报告和只读 BoardProjection fixture
- 当前开发垂直切片可执行受审批的 Markdown 文件修改与链接验证，成功/失败均写入 run summary；验证失败会保留事件、状态和摘要并以非零退出
- 当前已通过单一第三方 Chat 接口的真实纯观察、只读工具及一次受控 Markdown append 写入闭环；通用自主源码开发验收仍未完成。Chat、Responses、Anthropic Messages 三种协议已有离线覆盖；一个配置可包含多个后端，按显式协议接入，模型 ID 须唯一。Responses/Messages live、HTTP token streaming 和并行多 LLM 调度尚未验收或实现，见 [接入矩阵](./docs/PROVIDER_PROTOCOL_MATRIX.md) 及 [真实 Chat 证据](./docs/LIVE_CHAT_READONLY_VALIDATION_2026_11_25.md)。`loop provider` 默认不解析凭据；显式 `--credential-source env` 才解析 `env:NAME`。测试辅助程序的文件凭据读取不代表 CLI 已交付非环境变量凭据存储。
- 已有注入式 credential resolver、secret-free profile/auth_ref 配置绑定、规则路由及 opt-in 的 `ResolvedPromptPack` → LoopController → ModelCallStore。成功调用保留 binding/wire hash/usage/finish_reason，失败分支另存 `ModelCallFailureRecord`，不保存原始 provider error 或伪造未知字段；审计错误 fail-closed。routed fixture/model-adapter fallback 已有 child Attempt 与共享预算；只读动作 → PolicyGate → 工具 → 验证闭环及 fake/injected bounded Markdown 写入、链接验证、checkpoint/trace/side-effect 审计已有。workspace/allowed_paths、存储碰撞、软链接和硬链接别名检查是启动前门禁，不是 race-proof OS sandbox。受控 Markdown 追加已有 Chat 协议的真实写入证据；常用源码开发、通用 resolved-provider fallback、通用编辑/文件写入/Bash、后台控制与完整恢复仍未完成；受限 Markdown 的显式单备用 provider-failure fallback 已有合成/本机跨协议回归，真实跨供应商 live 仍未验收。
- 固定 `empty-sum-v1` 修复的终态收尾已接线为 Linux `dev close-empty-sum-recheck`：在事件、审批、模型账本和已存在命令历史的锁内重新推导原失败、发布、双构建/双测试、已消费审批与当前源码，再追加三条连续终态事件；不新增模型、构建、测试或审批。只读 `inspect-empty-sum-recheck` 仍返回 `task_closed=false`，真实付费模型与跨主机恢复仍未验收。见[终态证据合同](./docs/P13_FAILURE_FEEDBACK_CONTRACT.md#repair-terminal-evidence-and-taskrun-closure-v1)。
- 源码 apply/verify 回执现带闭合 `model_feedback` 元数据；下一次有界源码提案可用 `--after-verification` 将其作为 metadata-only observation，路径和当前摘要必须匹配；可选 `--require-verification-history once` 读取同一配置 EventLog，将反馈绑定到 source patch 验证链、要求 workspace root 等于当前工作区，并纳入授权摘要。该检查不重读源码字节，仍不自动批准、写入或测试，也不继承原 TaskRun/Attempt；完整源码反馈闭环待接线。
- 2026-12-28 追加授权的一次干净 HEAD 源码提案 live 运行在隔离合成工作区提出一行补丁（2 次模型调用，1 次授权未用）；随后代理作为可信测试 operator 离线审查并 apply/verify，字节验证通过（`tests_run=false`），反馈历史预检为 `history_checked=true`。这仍不是同一 TaskRun/Attempt 自动闭环，也未证明通用源码/Bash、Responses/Messages、真实 fallback 或账单；累计两次授权共 6 次、使用 5 次、未用 1 次。见 [LIVE_SOURCE_PROPOSAL_2026_12_28.md](./docs/LIVE_SOURCE_PROPOSAL_2026_12_28.md)。
- 源码提案预检新增 opt-in `--check-credential once`：只在本机解析所选 profile 的 `env:NAME` 引用并输出 `credentials_checked=true`；不联网、不构造 transport、不验证远端凭据真实性或余额（仅检查 env 引用和本地值可用性），不进入授权摘要，运行入口不接受该 flag。未启用时保持 `credentials_checked=false` 的原行为。
- 新增 `command listen`：从真实 OS stdin 读取 `UserCommand` JSONL 并提交持久化 inbox，输出不含 payload 的命令摘要；Linux 下 stdin 读取使用独立文件描述，`from_fd` 在 drop 时恢复共享 `O_NONBLOCK` 标志。它是独立进程的 stdin 桥；`loop provider` 与 `loop provider-markdown` 均可用 `--stdin-commands once` 在同一进程内读取 stdin。常驻后台 Agent 仍未实现。
- 新增显式 `ReadOnlyLoopController::retrieve_project_wiki`：宿主提供已授权 scope、已发布页面快照和当前来源状态，经 host-only `retrieve_project_wiki` 工具的 PolicyGate 后复用既有 wiki 查询并返回 citations/claims；不是默认 wiki-first，不建立可信发布存储，不自动发布/promotion、不注入 prompt；策略允许后先记录含授权 scope 的 run-bound `wiki_retrieval_requested`；控制器路径的 wiki 复核/失效事件绑定 loop/task_run/attempt 与 retrieval/policy 引用，直接查询仍保持项目范围无运行绑定。
- resolved 错误契约为 `ResolvedCallFailure`：wire 成功后决策解析或 actionless/bounded Markdown 门禁失败，可保留精确请求 hash、已知逐字段 usage 与白名单 finish reason，不保存原始响应正文/identity。未知保持 `None`，没有额外调用；本失败证据切片自身不实现累计 token/成本预算或自动升档，见自适应路由设计中的失败调用证据契约。
- 纯观察 foreground 的 `prepare_upgrade()` 升档库入口要求 profile 的 `effect.automatic_upgrade=true` 和可信宿主 evaluator；同一 TaskRun 最多调用两次、升相邻一档，共享次数和已报告 token 预算。旧 one-shot、CLI、Markdown 和 Anthropic 不接入自动升档，不代表 live provider 或完整 Phase 1 已验收。见 [升档入口契约](./docs/FOREGROUND_EFFECT_UPGRADE_CONTRACT.md)。
- provider runner 启动前检查同一日志集合中的历史 loop/task 身份及成功、失败调用身份；串行重用会在发送前拒绝，坏历史固定安全失败。它不恢复 TaskRun/累计预算，不保证并发只执行一次，见 [历史身份门禁边界](./docs/PROVIDER_RUN_IDENTITY_GUARD_CONTRACT.md)。

`loop provider` 默认仍单次；显式加 `--recover-once --total-timeout-ms <1..120000>`
才允许三协议纯观察的一次有界恢复，共享原预算与总期限，不重放工具/写入。
`loop preflight-provider` 接受相同参数但只做离线准备，不查凭据、网络或历史、不创建运行日志。
见[纯观察 CLI 合同](./docs/PROVIDER_OBSERVATION_CLI.md)；不表示生产流式或后台恢复已交付。
- StateStore 以 loop＋step 双身份投影步骤，不同运行的同名 `step-1` 不再冲突；查询接口为 `step(loop_run_id, step_id)`。投影 JSON 的 `steps` 改为嵌套布局，旧非空扁平投影须由宿主从原 EventLog 重建，不自动迁移或重新执行任务，见 [步骤投影边界](./docs/LOOP_SCOPED_STEP_PROJECTION_CONTRACT.md)。
- 候选记忆已有 JSONL metadata 持久化、`read_catalog()` 和 controller project/goal/task 范围检索；requested/filtered/used 事件不包含摘要正文，used 仅表示返回候选 metadata。尚不注入 prompt、提升为 active memory、授予权限或形成 Wiki/EvidencePack 完整链
- 历史查询支持 metadata-only `execution list/show/page`，分页是读取全量事件后的 detached snapshot，不是流式读取或 live cursor；CLI 生命周期输出仅在真实完成时报告 loop completed
- 统一只读状态快照 `steerbox status <config.json> [--loop <loop_run_id>]` 聚合 loops/task/plan、活动命令和有效审批；不写 store、不消费审批、不授权控制，不证明进程存活，各来源顺序读取而非原子快照；详见 [RUNTIME_STATUS.md](./docs/RUNTIME_STATUS.md)
- `execution reflection <config.json> <goal_id> <loop_run_id> <task_run_id>` 从有界完整日志查询固定 metadata 失败摘要；结果状态为 `summary`、`no_failure_summary` 或 `execution_not_found`。缺失/损坏历史会固定报错且不创建日志，不自动生成或保存反思记录
- 执行策略已有可验证的库 API 切片：按显式任务特征选择策略，记录选择/调整事件，将倍率分配限制在既有授权预算内，并在需审批时拒绝动作；调整不清零消耗或重复动作历史。验证频率与协作/专业领域策略目前只是需求元数据，不代表自动验证、多 agent 编排或专业操作已执行
- 用户中途接入后台任务已有设计契约，但没有常驻后台 worker 或可连接它的交互控制面；见 [Human Steering Modes](./docs/HUMAN_STEERING_MODES.md) 与 [Control Plane Discussion](./docs/CONTROL_PLANE_DISCUSSION.md)

新增 `loop preflight-markdown` 离线预检模型绑定、授权文件和全部审计/状态目的地；
runtime 须已存在，且与 workspace 不相等、不相互包含。它不解析凭据、不读历史、
不联网、不编辑文件，也不代表模型驱动 Markdown 执行 CLI 或 live 验收完成。
命令和边界见 [Markdown 预检合同](./docs/BOUNDED_MARKDOWN_PREFLIGHT_CLI.md)。

独立的 `loop provider-markdown` 是已实现的受限执行入口：必须显式指定
`--authorize-markdown once`、workspace 和现存 Markdown 路径，至多执行一次模型提出的
编辑及同文件链接验证。它不是通用编码循环、Bash 或可恢复后台 worker；已有 Chat 协议
append-only Markdown 的限定真实写入证据，更广泛的真实写入验收仍待完成。见
[Markdown 执行 CLI 合同](./docs/BOUNDED_MARKDOWN_EXECUTION_CLI.md)。

`tool search <关键词>` 在本地按已注册工具的 ID、名称和描述搜索。命中不授予权限，
实际调用仍受当前 goal 与 PolicyGate 约束；不代表远程 MCP 发现或模型按需加载工具。

`steerbox tool recipe shell-safe-quoting` 离线显示 POSIX shell 单个参数的引用示例、
常见错误和检查项。命令无需项目配置，返回 JSON，`execution_authorized` 固定为
`false`。这条指南不会注册 shell 工具，也不会执行示例或用户输入。

最小验证命令：

新增 `loop provider-readonly` 双协议多步只读入口，要求显式 workspace、Markdown
路径和迭代上限；先检查全部审计／状态目标再打开文件，同任务共享预算并输出实际
停止原因。用法见[受限只读 CLI](./docs/BOUNDED_READONLY_PROVIDER_CLI.md)。这不代表
live provider 全量、通用写入／Bash、后台控制或完整恢复已完成。

```bash
cargo test
cargo run -- runtime init demo-project
cargo run -- config validate /temp/steerbox/demo-project/config.json
cargo run -- event list /temp/steerbox/demo-project/config.json
cargo run -- event append /temp/steerbox/demo-project/config.json note_added note note-1 event-1 corr-1 '{"summary":"fixture"}'
cargo run -- loop readonly /temp/steerbox/demo-project/config.json demo-project goal-1 loop-1 task-run-1 step-1 'inspect repository' 'repository inspected'
cargo run -- loop fixture /temp/steerbox/demo-project/config.json demo-project goal-1 loop-2 task-run-2 local-fixture complete_loop 'repository inspected' 'fixture complete'
cargo run -- execution list /temp/steerbox/demo-project/config.json
cargo run -- execution show /temp/steerbox/demo-project/config.json loop-1
cargo run -- status /temp/steerbox/demo-project/config.json
cargo run -- execution reflection /temp/steerbox/demo-project/config.json goal-1 loop-1 task-run-1
cargo run -- execution page /temp/steerbox/demo-project/config.json loop-1 0 10
```

再次执行 `loop readonly` 时请使用新的 Loop ID 和 TaskRun ID，步骤 ID 不要与 Loop ID 相同。
即使上次只写入了第一条启动事件，原 ID 也不能当作新任务复用。上例成功后可从
`execution page` 查看 10 条事件，含一次尝试、一步预算扣账和检查点。只读观察的
`verification_status=not_run` 表示没有执行验证；历史可重建不代表可以自动续跑。

当前 fixture loop 只使用本地结构化决策，不调用真实模型、不执行工具、不修改文件；它会记录 `model_call_started`、`model_call_completed`，以及 `complete_loop` 或 `request_human` 对应事件。运行数据固定写入 `/temp/steerbox/<project_ref>/.steerbox/`，不写入仓库工作区。

`continue_observation` 和 `request_human` 都不表示 loop 已完成；后者已有人工介入事件，但当前 loop 状态仍为 Running，不应误报 Paused。路由入口目前是库 API，不是上述 fixture CLI 自动使用的入口。审计 schema 拒绝未知认证字段并校验标识/成本，不等于对任意字符串内容做凭据检测。

策略同样显式启用：调用 `ReadOnlyLoopController::start_with_strategy(log, goal, loop_run_id, task_run_id, base_budget, authorized_budget, features)`，或在安全边界调用 `select_strategy(features, &base_budget)`。旧 `start()` 和当前 fixture CLI 不自动启用选择器。`features` 必须由调用者提供，当前不从自然语言猜测复杂度、风险或可逆性；实际风险不会低于 GoalContract。需审批的策略可完成选择并留下审计，后续动作入口返回 `StrategyApprovalRequired`；没有审批 resolver，重选及pause/resume不会解除该门禁。

`base_budget` 是请求的基础分配，`authorized_budget` 是硬上限；同实例后续调整只会收紧当前上限，不重置tracker或action fingerprint。新建 start_with_strategy 不是跨实例恢复入口。策略路径已前置约束 step/model/tool 额度及进展/失败 guard，但 Attempt、GoalRevision 和自动验证失败统计的完整运行时接线仍未完成，不能称八维都已执行。自定义策略配置、模型协作和策略恢复也尚未实现。

策略切片的可复现验证（构建产物不放源码目录）：

```bash
CARGO_TARGET_DIR=/tmp/steerbox-phase1-target CARGO_BUILD_JOBS=2 cargo test --test strategy_selector --test budget_calculator --test loop_strategy --test loop_strategy_controls --test strategy_audit_failure
```

## 文档

- [Harness Principles](./docs/HARNESS_PRINCIPLES.md)
- [Harness Sources](./docs/HARNESS_SOURCES.md)
- [Architecture Direction](./docs/ARCHITECTURE_DIRECTION.md)
- [Architecture Questions](./docs/ARCHITECTURE_QUESTIONS.md)
- [Documentation Map](./docs/DOCUMENTATION_MAP.md)
- [Agent R&D Roadmap](./docs/AGENT_RND_ROADMAP.md)
- [Continuous Operations Agent Design](./docs/CONTINUOUS_OPERATIONS_AGENT_DESIGN.md)
- [Security Assessment Agent Design](./docs/SECURITY_ASSESSMENT_AGENT_DESIGN.md)
- [Security Operations Agent Design](./docs/SECURITY_OPERATIONS_AGENT_DESIGN.md)
- [Shared Harness Security Model](./docs/SECURITY_MODEL_DISCUSSION.md)
- [Tracks and Supporting Capabilities](./docs/TRACKS_AND_CAPABILITIES.md)
- [Goal and Loop Engineering Discussion](./docs/GOAL_AND_LOOP_ENGINEERING_DISCUSSION.md)
- [Goal Alignment Checkpoints](./docs/GOAL_ALIGNMENT_CHECKS.md)
- [AI Agent Efficiency Engineering](./docs/AI_AGENT_EFFICIENCY_ENGINEERING.md)
- [Plugin and Extension Architecture Discussion](./docs/PLUGIN_AND_EXTENSION_ARCHITECTURE_DISCUSSION.md)
- [Model Prompt and Checkpoint Policy](./docs/MODEL_PROMPT_AND_CHECKPOINT_POLICY.md)
- [Prompt, Checkpoint, and DriftGuard Templates](./docs/PROMPT_CHECKPOINT_TEMPLATES.md)
- [Checkpoint Policy Algorithm](./docs/CHECKPOINT_POLICY_ALGORITHM.md)
- [Side Effect Ledger Discussion](./docs/SIDE_EFFECT_LEDGER_DISCUSSION.md)
- [Drift Guard Discussion](./docs/DRIFT_GUARD_DISCUSSION.md)
- [Reference Frameworks and Observability Notes](./docs/REFERENCE_FRAMEWORKS_AND_OBSERVABILITY.md)
- [Agent Evolution Reading List and Notes](./docs/AGENT_EVOLUTION_READING_LIST.md)
- [Agent Evolution Innovation Synthesis](./docs/AGENT_EVOLUTION_INNOVATION_SYNTHESIS.md)
- [Storage and Recovery Discussion](./docs/STORAGE_AND_RECOVERY_DISCUSSION.md)
- [Phase 1 Implementation Scope](./docs/PHASE_1_IMPLEMENTATION_SCOPE.md)
- [Human Steering Modes](./docs/HUMAN_STEERING_MODES.md)
- [Control Plane Discussion](./docs/CONTROL_PLANE_DISCUSSION.md)
