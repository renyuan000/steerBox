# Phase 1 Core Contracts

## 文档定位

本文件是 `steerBox` Phase 1 的规范契约层。

它把以下文档中的对象和边界收敛成实现时必须遵守的最小规则：

- `PHASE_1_IMPLEMENTATION_SCOPE.md`
- `PHASE_1_DESIGN.md`
- `PHASE_1_TODO.md`
- `PHASE_1_VALIDATION_PLAN.md`
- `CONTROL_PLANE_DISCUSSION.md`
- `MODEL_PROMPT_AND_CHECKPOINT_POLICY.md`

本文件只约束 Phase 1 的本地、单项目、顺序执行 fixture。它不承诺真实多项目并行调度、分布式 worker、完整 TUI/Web control plane 或完整 self-evolution runtime。

如果长期讨论稿与本文件冲突，Phase 1 实现以本文件为准，并在后续文档同步提交中修正引用关系。新增字段可以向后兼容地扩展；改变既有语义必须新增 schema 版本或 ADR，不能静默改变。

## 一、Phase 1 实现边界

Phase 1 的最小闭环是：

~~~text
one Portfolio
  -> one Project
      -> one Goal
          -> one Task
              -> one TaskRun
                  -> one or more Attempt
                      -> EventLog + StateStore + TraceStore
                          -> BoardProjection / run summary
~~~

必须支持：

- 一个真实软件开发任务的 Goal / Loop / Tool / Verification 闭环
- 一个真实 model adapter、多个静态 model fixture 和规则式路由
- 本地 EventLog、StateStore、TraceStore 和 checkpoint metadata
- Task / TaskRun / Attempt 的最小身份与状态
- 从事件重建只读 BoardProjection
- `ToolUseErrorEvent -> LessonCandidate -> verified local recipe` 的候选链，但不自动提升全局 policy

失败反思查询必须读取完整且有界的本地 EventLog，不得创建、修复或续写日志；只输出固定摘要码、
作用域身份及事件序号引用，不复制错误正文或原始事件 ID。当前仅支持可验证的初始 Attempt；
未建立完整持久 Attempt lineage 的 fallback/recovery 转换必须拒绝摘要。未结构化记录的终止原因保持 Unknown。
只读 CLI 查询不代表失败时自动生成或持久化 reflection。

明确不实现：

- 真实多项目并行调度
- Scheduler 的公平性、分布式 queue 和跨机器 worker
- worktree lease 的并行写入协调
- 多模型 planner/implementer/reviewer 协作 runtime
- 自动 prompt、skill、policy 或模型路由 promotion
- 持续运维、安全评估与漏洞研究、安全运营的完整闭环

## 二、公共标识与版本

所有持久化对象和事件必须使用以下公共规则：

| 字段 | 规则 |
|---|---|
| `*_id` | 由 runtime 生成的不透明稳定字符串；业务不得解析其内部结构 |
| `schema_version` | 对象或事件 payload 的整数版本；从 `1` 开始 |
| `object_version` | 可变状态的乐观并发版本；每次成功状态更新递增 |
| `event_id` | 事件唯一 ID；重复提交不得产生第二份事件 |
| `sequence_no` | EventLog 的单调递增顺序；投影按它消费，不按 wall clock 排序 |
| `occurred_at` | 业务动作发生时间，UTC RFC 3339 |
| `recorded_at` | durable 写入时间，UTC RFC 3339 |
| `correlation_id` | 一次用户命令或一次 TaskRun 的关联 ID |
| `causation_id` | 触发当前事件的上一个事件或命令 ID |

时间戳只用于展示和诊断，不能替代 `sequence_no` 判断事件顺序。

共享日志允许不同 Loop 复用步骤名。控制器保存步骤、模型及工具事件时，若已有
其他 Loop 占用同名事件 ID，则在写入前区分所属 Loop；同一步骤的独立工具调用
也必须分别留证。证据引用使用实际持久化的完整 ID，不能仅凭步骤名跨 Loop 查找。
旧日志不改写，恢复输入仍拒绝存在重复事件 ID 的历史。控制器的命名处理不能替代
写锁，也不代表任意外部追加都已具备幂等保证。

Phase 1 允许 fixture 使用可预测 ID，但生产实现不得依赖固定 ID。

## 三、EventEnvelope 契约

所有 EventLog 事件使用统一 envelope：

~~~text
EventEnvelope {
  event_id
  event_type
  schema_version
  sequence_no
  aggregate_type
  aggregate_id
  portfolio_id?
  project_id?
  goal_id?
  task_id?
  task_run_id?
  attempt_id?
  loop_run_id?
  step_id?
  correlation_id
  causation_id?
  producer
  occurred_at
  recorded_at
  payload
  redaction_class
}
~~~

要求：

1. `payload` 只放该事件的业务数据，不能把完整模型认证请求、API key、token、cookie、credential response 或未授权敏感正文写入事件。
2. 工具输入输出、模型输入输出按敏感性只保存摘要、hash 或 artifact ref；原始正文如果需要保存，必须经过明确的数据分类和 PolicyGate。
3. 事件 append-only；修正事实必须新增补偿或更正事件，不能覆盖历史事件。
4. EventLog append 成功后，StateStore 可以稍后重建；StateStore 是可重建的当前状态投影，不是第二套事实源。
5. 相同 `event_id` 或相同 mutating command 的重复提交必须返回既有结果，不重复执行副作用。
6. StateStore 步骤投影身份为 `(loop_run_id, step_id)`，不同 loop 的同名步骤不可互相覆盖或导致重建冲突；终态不得猜测跨 loop 归属。公开查询及投影 JSON 的新布局、旧非空扁平投影的显式重建边界见 `LOOP_SCOPED_STEP_PROJECTION_CONTRACT.md`；这不代替 TaskRun/Attempt/预算恢复。

Phase 1 最小事件集合：

~~~text
goal_created
portfolio_created
project_registered
task_created
task_dependency_added
task_state_changed
task_ready
task_queued
task_run_started
task_run_heartbeat
task_run_step_consumed
task_run_model_step_consumed
task_run_tool_call_consumed
task_run_verification_failure_consumed
task_run_verification_failures_reset
task_run_model_settled
task_run_audit_blocked
task_run_evidence
attempt_started
loop_started
step_started
context_loaded
model_route_decided
prompt_pack_resolved
model_call_started
model_call_completed
tool_call_requested
tool_call_completed
tool_use_error_recorded
plan_created
file_change_recorded
verification_started
verification_completed
goal_alignment_checked
policy_decision
side_effect_recorded
checkpoint_created
lesson_candidate_created
human_intervention
user_command_received
steering_request_classified
goal_revision_created
plan_invalidated
interrupt_requested
interrupt_applied
no_progress_detected
loop_budget_exhausted
human_takeover_requested
task_run_waiting
task_run_succeeded
task_run_failed
task_run_cancelled
task_blocked
task_canceled
attempt_finished
loop_completed
loop_failed
~~~

受控 Markdown 编辑在动作结构与步骤身份校验后、策略评估及审批消费前写入
`goal_alignment_checked`。信封绑定当前任务、运行、Attempt 和步骤；payload 含
`step_id`、`decision`、`reason`、`human_intervention_required`、`missing_stage_goal`、
`outside_scope_count` 和 `plan_target_mismatch`，不记录目标正文、文件路径或替换内容。
范围外或与宿主绑定的工作区/文件不符时 block，需人工调整目标，不能用审批覆盖；
无阶段目标时 warn，匹配时 allow。后两种仍须通过原策略和写入门禁。
检查事件不是授权或生命周期转换；审计失败不写入工作区。

`side_effect_recorded` 使用 [SideEffectEvent](../src/domain/side_effect.rs) 作为版本 1 的 payload。
信封的 `aggregate_type=side_effect`、`aggregate_id=side_effect_id`、`redaction_class=metadata_only`，
版本必须与 payload 一致。事件 ID、关联关系、时间及序号沿用调用方的信封，不从旧记录推测缺失关联。

| payload 字段 | 约束 |
|---|---|
| `schema_version` | 必填，当前只接受整数 1 |
| `side_effect_id`、`tool_call_id`、`tool_id` | 必填，不透明、非空、无首尾空白 |
| `class`、`status` | 必填，非空标签；保留原值，按现有账本别名解析 |
| `summary` | 必填，限已获准的安全摘要；读写均使用现有 Redactor，超限时用固定标记代替 |
| `checkpoint_id`、`approval_ref`、`trace_id` | 可选；存在时与标识规则一致 |

拒绝未知 payload 字段。调用方须保证标识、标签和引用本身不带敏感内容，模式脱敏不能识别任意正文。
未知类别、未知状态或状态不确定均不能作为自动执行依据，未知值会保留但按 fail-closed 处理。分类判断只表示元数据属性，
包括已阻断、失败或已完成记录在内，任何事件都不授予执行、补偿或重放权限。
此定义不改写八字段 `SideEffectRecord`，不代表运行时已向 EventLog 追加该事件。

限定源码提案的 `model_call_completed` 可附 `staged_proposal`，记录原始决策的 `decision_sha256`、
`byte_count` 及域分离的 `authorization_ref`（无 CLI 绑定时为空），不得记录正文、授权参数或私有目录。
仅在暂存文件及目录同步后记录。用事件所属任务、循环、Attempt 和调用 ID 关联，不改变历史事件的必填字段。
暂存失败按 `local_delivery/proposal_staging_failed` 保留已知用量；模型计时不包含暂存耗时。
暂存、循环完成、状态投影、私有文件发布及后续写入授权是独立事实。缺少回执不得推断交付或安全重试。

受控源码发布若声明来源为模型提案，审批审核与应用必须提供同一 `ProposalSourceSelector`，
并从已完成的模型调用事件、所属 Project/Loop/TaskRun/Attempt、终态事件及私有 `final_only` 决策文件
重新推导 `VerifiedProposalSource`。原始决策的 SHA-256 与字节数、授权引用必须匹配；审批摘要同时绑定
原整组源码意图和该来源身份。应用前再次核验，发布事件与回执记录来源事件 ID、调用 ID、身份和摘要等
metadata，不记录决策正文。一次性审批不能重放。人工独立提供的提案必须显式走 `unbound_manual`，
不得标成已验证的模型来源。此机制证明的是本地日志与私有决策字节之间的可复核关联，不证明中转后端
的真实模型身份或模型实际推理过程。事件日志 writer lock 仅协调遵守相同锁协议的进程，不防有权限者
绕过锁直接修改文件；受控发布仍要求可信本地运行目录和独占工作区。

源码发布在启动、审批、写入和完成边界检查恢复输入容量。事件预留包含完整写入后同步失败的尾部，
命令安全边界检查与消费同一批 pending 快照，新到命令保留待处理。容量不足时拒绝继续，
已开始运行或已消费审批的事实仍须保留。该检查不构成跨文件、跨独立写入者的原子容量预留。

## 四、核心对象关系

### 1. Goal / Loop / TaskRun

~~~text
Portfolio
  -> Project
      -> Goal
          -> Task
              -> TaskRun
                  -> Attempt
                      -> LoopStep
                          -> ToolCall / ModelCall / Verification
~~~

- `Goal` 是可验证目标契约，定义 objective、scope、out_of_scope、success criteria、verification plan 和风险边界。
- `Task` 是可调度工作项，不等同于一次执行。
- `TaskRun` 是 Task 的一次执行 lineage，保留 worker、workspace、budget 和最终状态。
- `Attempt` 是 TaskRun 内一次实际尝试；retry、fallback、resume 和 fork 都创建新 Attempt。
- `LoopStep` 是 Attempt 内的可审计执行单元；每个 step 必须有 start 和 terminal result。

### 2. Phase 1 核心对象字段

以下字段是 Phase 1 最小稳定边界；公共 ID、`schema_version`、`object_version` 和 UTC 时间戳规则按本文件第二节执行。未列出的字段不得被实现默认推断为跨模块契约。

~~~text
Portfolio:
  portfolio_id
  name
  policy_scope
  project_ids
  resource_budget
  model_budget
  status

Project:
  project_id
  portfolio_id
  name
  workspace_ref
  policy_ref
  default_model_policy
  status

Goal:
  goal_id
  project_id
  objective
  scope
  out_of_scope
  success_criteria
  quality_bar
  constraints
  risk_level
  allowed_tools
  forbidden_tools
  allowed_models
  model_routing_policy
  verification_plan
  stop_conditions
  human_steering_mode
  checkpoint_policy
  side_effect_boundary
  rollback_or_compensation_plan

Task:
  task_id
  project_id
  goal_id
  title
  task_type
  priority
  risk_level
  domain_state
  dependency_ids
  required_capabilities
  required_artifacts
  success_criteria
  verification_plan
  owner

TaskDependency:
  dependency_id
  project_id
  upstream_task_id
  downstream_task_id
  dependency_type       # finish_to_start | data | verification | approval | resource
  required_artifact_refs?
  created_at

TaskRun:
  task_run_id
  task_id
  worker_id?
  workspace_ref?
  budget
  status
  verification_status
  artifact_refs
  evidence_refs
  blocking_issue_refs
  started_at
  heartbeat_at?
  finished_at?
~~~

`Task.task_type` 保存任务分类字符串并保留调用方指定的自定义值。旧快照缺少该字段时读取为
`unspecified`，不根据标题或历史事件推测分类。现有 `Task::new` 同样使用该中性值，
序列化会显式写出字段。本次兼容扩展保留 schema 1，不改变 Task 状态迁移、权限或路由行为。

`Task.domain_state` 使用本文件第五节的状态机。`TaskRun.status` 只描述该次执行 lineage 的摘要，不能替代 Task 的领域状态。Phase 1 可以让 `worker_id`、`workspace_ref`、`required_artifact_refs` 和 `blocking_issue_refs` 为空，但必须保留字段位置；不得落盘 secret、API key、token 或认证响应。

### 3. TaskRun 与 Attempt 规则

每个 Attempt 必须记录：

~~~text
attempt_id
task_run_id
attempt_no
reason            # initial | retry | fallback | resume | fork
worker_id?
workspace_ref?
route_decision_id?
resolved_prompt_pack_id?
parent_attempt_id?
started_at
finished_at?
status
verification_status
artifact_refs
evidence_refs
~~~

Attempt 结束后不能重新变成运行中。需要继续执行时创建新 Attempt，并通过 `parent_attempt_id` 保留关系。

**生命周期投影 v1**：聚合为 `task_run`，信封必须有 `task_id`、`task_run_id`，
`aggregate_id = task_run_id`。同一 run 的 Portfolio、Project、Goal 绑定保持一致。
旧 v1 记录可以省略 `loop_run_id`；同一 run 显式提供的 Loop ID 必须相同，
且与已出现的 Loop 的 TaskRun 绑定双向一致。仅有任务启动事件的中断前缀仍可重建。
使用 UTC `occurred_at` 还原时间，按日志顺序重放；每条生命周期事件将 run 版本推进一次，
创建为 1。以下是 StateStore 接受的事件，不表示所有控制器已统一发出它们。

| 事件 | 信封 Attempt | payload 和约束 |
|---|---|---|
| `task_run_started` | 无 | `budget` 是完整 LoopBudget，`attempts_used=0`，可选 `worker_id`、`workspace_ref`、无符号整数 `reported_token_limit`（缺省关闭，0 禁发）和下述写后修正的 `repair` |
| `attempt_started` | 新 ID | `reason`、可选 `parent_attempt_id`、`route_decision_id`、`resolved_prompt_pack_id`；非初始尝试的父项必须已结束，不允许并行尝试，消耗一次总尝试预算 |
| `task_run_heartbeat` | 当前运行中 | 空对象；仅更新心跳和版本，不证明当前存活 |
| `task_run_step_consumed` | 当前运行中 | 空对象；从现有预算扣一步并更新心跳，拒绝超限或外部指定计数；只记录扣账，不证明步骤完成 |
| `task_run_model_step_consumed` | 当前运行中 | `model_call_id`，要求 Attempt 已绑定路由与提示包；同时消耗一步和一次模型额度并刷新心跳，不证明网络已发送 |
| `task_run_tool_call_consumed` | 当前运行中 | 仅含非空 `step_id`、`tool_id`；同一 TaskRun 内按工具步骤 ID 跨尝试去重，扣一次工具额度并刷新心跳。拒绝超额，不代表已请求、执行或通过 |
| `task_run_verification_failure_consumed` | 当前运行中 | 空对象；消耗一次连续验证失败额度并刷新心跳，拒绝超限。验证结论和恢复指令仍需另查 |
| `task_run_verification_failures_reset` | 当前运行中 | 空对象；仅当连续失败计数非零时归零并刷新心跳。不能替代实际验证证据，也不退还模型、工具或 Token 用量 |
| `task_run_model_settled` | 当前运行中 | 只为已启用 Token 预算且同一 Attempt 尚未结算的 `model_call_id` 记录 `input_tokens` 和 `output_tokens`；未知显式写 null，未知或溢出阻止后续发送 |
| `task_run_audit_blocked` | 当前运行中 | 空对象，标记已启用的 Token 账本审计失败，不等同于模型调用失败 |
| `task_run_evidence` | 当前运行中 | 非空、不重复的 `evidence_refs` 列表，保留已有前缀；供尚未结束的尝试记录证据 |
| `attempt_finished` | 当前运行中 | 终态 `status`、非空 `verification_status`、`artifact_refs`、保留已有前缀的 `evidence_refs`；启用 Token 预算后仍有未结算调用则拒绝成功；不替代旧 `task` 聚合的同名看板回执 |
| `task_run_succeeded`、`task_run_failed`、`task_run_waiting`、`task_run_cancelled` | 当前已结束 | 空对象；分别要求 `succeeded`、`failed`、`waiting_human`、`cancelled`，复制该次验证状态和证据；等待不写终结时间 |

本地 `loop readonly` 在 writer 锁内拒绝重复 Loop 或 TaskRun，初始 Task ID 沿用 TaskRun ID。
先写 run 和 attempt 启动，再写 Loop 启动；扣步在步骤开始前落盘。Loop 终态在 Attempt 和
TaskRun 终态之前，后两者未落盘时不得根据 Loop 补造。终态复制本次尝试的验证结果和证据，
不刷新预算心跳。单次 Provider 观察也启用此序列，以模型步事件代替普通扣步；
调用返回后在最终边界检查待处理命令，暂停保留运行中的尝试，取消关闭尝试和任务。
无命令时 `RequestHuman` 与 `ContinueObservation` 保留运行中证据，不自动续跑或转为
`WaitingHuman`。

显式 `--recover-once` 沿用相同的任务历史，每个 Attempt 最多调用一次，共用两步、
两次模型调用、两次尝试和可选 Token 总额。第一次可恢复错误先落用量（若启用）和
`task_run_evidence`，再检查命令、额度和期限。实际启动重试前再次检查命令，
随后写父 `attempt_finished`、绑定父 ID 和新路由/提示包的子 `attempt_started`。
中断在两者之间时，父尝试已失败，TaskRun 仍运行中，不推造子尝试或授权重发。
第二次尝试的生命周期事件 ID 加入尝试序号，结算与证据不得从父尝试重复取用。

显式 `--fallback-model` 纯观察按主备总数 n（2 或 3）共享 n 步、n 次模型调用、
n 次尝试和可选 Token 总额。启动前只对本次选中的步骤及对应调用 ID 查冲突。
允许切换的失败先保存父项的结算（若启用）和证据，检查命令、预算及候选绑定，
再次检查命令后才结束直接父项（`model_retryable_failure`）。子项以 `Fallback`
启动并绑定自己的路由和提示包，随后记录 `model_route_fallback`，实际调用才扣模型步。
写入结果不确定时不得重发或补造终态。

`loop provider-readonly` 在一次 Attempt 内共享 n 步、n 次模型调用和 2n 次工具调用。
动作和验证各有独立步骤，策略允许后先记工具扣账，再写 `tool_call_requested`。
取消先于扣账时，模型回执不计该工具。进入下一轮前记录本次可选 Token 结算和累计尝试证据；
下一次模型扣账前暂停只追加有增长的证据，不重复结算。暂停不终结 Attempt。
工具扣账结果不确定时仍尝试独立写模型回执；若两者都失败须保留两个错误，不再续写事件。

`loop provider-markdown` 单步替换、追加和写后反馈共用一次 Attempt。写入在检查点及动作审计后、
修改前扣账；链接检查单独扣账。断链先记录失败检查点与恢复指令，再记验证失败扣账。
启用反馈时，首轮验证通过后先保存证据和可选 Token 结算，再尝试第二次模型调用。
额度耗尽不会重做写入；任务可失败而文件验证仍为 `passed`。收尾时新到的暂停保留开放尝试，
取消则终结尝试，均不得重复结算。

写前草稿纠正最多两轮。断链先记 `markdown_draft_rejected` 和一次验证失败扣账，不写文件。
首稿拒绝后先保存可选 Token 结算和尝试证据。同模型沿用原尝试；显式指定另一模型时，
在确认第二轮提示包、路由、命令和预算后，以 `markdown_draft_rejected` 结束失败父项，
创建绑定第二轮路由与提示包的直接 `Retry` 子项。子项启动不代表模型已发送或已扣账。
写后验证通过才清零连续失败计数。成功查询必须核对两轮各自的调用、扣账和尝试归属，
以及拒稿、失败扣账、写后验证和清零的顺序。

写后断链的单次修正使用独立 Loop、TaskRun 和 Initial Attempt。领取文件独占创建后，
子任务的 `task_run_started.repair` 仅含 `parent_loop_run_id`、`parent_task_run_id` 和
`usage`（父调用 ID、输入及输出 Token）。父用量必须完整、无溢出，低于原上限与当前上限的较小值。
继承的只是已结算用量，所有本地消耗从零开始。写完运行启动和 `markdown_repair_claimed`
才允许子调用扣账；按扣账时的调用 ID 和账本位置只结算本地调用，不重复结算父调用。
子记录可单独重放。交付核验还要求核对父失败、领取、原工作区和内容、子步骤及模型回执；
旧子日志没有生命周期也不能忽略领取指向的父历史。查询不重新授权，不允许链式修正。

此投影不从 Loop 事件猜测缺失的 Attempt 或扣账。未接线预算只保留启动值，不能作剩余额度依据。
同一 run 有生命周期事实时，私有恢复输入必须与投影完整一致且 Project、Goal 绑定相符；
记录不全时不推测一致。旧日志无此事实时保留原诊断边界，两种情况均不授予续跑权限。

控制器正常收尾时，`Attempt.status` 表示本次运行是否正常结束，`Attempt.verification_status` 单独说明验证结果。
只观察或模型仅作总结且本次尝试没有验证证据时记为 `not_run`。同一次尝试中，已记录的动作验证通过或带实际验证序号的
Markdown 计划完成可记为 `passed`；明确未通过的动作检查记为 `failed`。后续无动作总结保留该结果，
新动作、开始计划、修订目标或进入快照恢复写入阶段使旧结果失效。新尝试不能继承父尝试的通过结论，重新构造控制器也不能仅凭历史字段认定通过。
此处不改变异常收尾的失败原因，也不凭单步验证或运行终态判定整个任务交付成功。

## 五、Task 状态机

### 1. 状态定义

~~~text
backlog
ready
queued
running
waiting_dependency
waiting_human
verifying
succeeded
blocked
failed
canceled
superseded
archived
~~~

### 2. Phase 1 允许迁移

~~~text
backlog -> ready | canceled
ready -> queued | blocked | canceled
queued -> running | blocked | canceled
running -> waiting_dependency | waiting_human | verifying | failed | canceled
waiting_dependency -> ready | blocked | canceled
waiting_human -> running | blocked | canceled
verifying -> succeeded | failed | waiting_human | canceled
failed -> queued | archived | canceled
blocked -> ready | canceled | archived
succeeded -> archived | superseded
superseded -> archived
canceled -> archived
archived -> terminal
~~~

`terminal` 不是持久化的 Task 状态，只表示不再允许业务迁移。

非法迁移必须：

- 拒绝执行
- 记录 policy/state decision
- 保留当前 `object_version`
- 不产生伪造的成功事件

### 3. succeeded 的强制条件

Task 只能在以下条件全部满足时进入 `succeeded`：

- success criteria 已逐项得到验证
- 至少一个 VerificationResult 为通过
- required evidence 已存在并可反查
- PolicyGate 没有未解决的阻断
- 当前 Attempt 已结束
- 若存在 join/conflict 检查，则已通过

TODO / DOING / DONE 是 BoardProjection 的显示列，不是领域状态。

## 六、BoardProjection 契约

BoardProjection 由以下输入确定性派生：

~~~text
EventLog + rebuildable StateStore
  -> BoardProjection
      -> CLI / JSON / TUI / Web adapter
~~~

Phase 1 只要求单 Portfolio、单 Project、本地顺序 fixture，但 projection 必须保留未来扩展字段：

~~~text
BoardTaskCard {
  portfolio_id
  project_id
  goal_id
  task_id
  task_run_id?
  current_attempt_id?
  domain_state
  board_column
  owner?
  worker?
  model?
  priority
  risk_level
  dependency_summary
  verification_status
  evidence_completeness
  blocking_issue_refs
  last_heartbeat?
  next_action?
  updated_at
}
~~~

显示映射固定为：

| Board column | Domain states |
|---|---|
| TODO | `backlog`, `ready`, `queued` |
| DOING | `running`, `waiting_dependency`, `waiting_human`, `verifying` |
| DONE | `succeeded`, `canceled`, `superseded`, `archived` |
| ATTENTION | `blocked`, `failed` |

Projection rebuild 验证必须比较：

- task domain state
- board column
- current attempt
- dependency summary
- verification status
- evidence completeness
- blocking issues

BoardProjection 损坏不能破坏 EventLog；删除并重建 projection 后结果必须一致。

## 七、命令、幂等与并发

所有会改变状态的 ControlPlaneCommand 或 runtime command 必须包含：

~~~text
command_id
command_type
actor_ref
target_type
target_id
expected_object_version?
correlation_id
requested_at
payload
~~~

规则：

1. 相同 `command_id` 重试返回第一次结果，不重复产生副作用。
2. 提供 `expected_object_version` 时，版本不匹配必须拒绝并返回 conflict；不能覆盖较新的状态。
3. 查询命令不写 EventLog；暂停、恢复、取消、重试、审批和 reprioritize 必须经过 authorization、PolicyGate 和事件记录。
4. Phase 1 不实现多 worker 并发写，但 schema 必须保留版本和 command_id，避免未来无法加入并发控制。

### 3. 用户插话、计划失效与 Loop guard

用户在一次模型返回、工具完成或任务步骤之间发出的新要求，先进入持久化的 UserCommandInbox，不能直接覆盖当前 context 或跳过 PolicyGate。

~~~text
UserCommandInbox {
  command_id
  actor_ref
  target_type?
  target_id?
  command_kind       # steer | pause | resume | cancel | approve | takeover | new_task
  received_at
  correlation_id
  payload_ref
  status             # pending | classified | applied | rejected | superseded
}

GoalRevision {
  revision_id
  goal_id
  previous_version
  new_version
  command_id
  changed_fields
  impact
  approval_required
  created_at
}

PlanRevision {
  plan_revision_id
  goal_revision_id
  invalidates_plan_id
  replacement_plan_id?
  created_at
}

InterruptRequest {
  interrupt_id
  command_id
  target_type
  target_id
  kind                 # pause | cancel | takeover | reject_action
  approval_request_id? # required only for reject_action
  requested_at
  safe_boundary        # next_boundary | immediate | human_required
  status               # requested | applied | waiting_human | rejected
  side_effect_state    # none | known | side_effect_uncertain
}

NoProgressObservation {
  observation_id
  task_run_id
  attempt_id
  step_id
  action_fingerprint
  progress_kind        # state | evidence | file_boundary | verification | failure_reason | none
  no_progress_steps
  same_action_repetitions
  detected_at
}

LoopBudget {
  max_loop_steps
  max_tool_calls
  max_model_calls
  max_attempts
  max_goal_revisions
  max_no_progress_steps
  max_same_action_repetitions
  max_consecutive_verification_failures
  counters_are_task_run_scoped
}
~~~

处理边界：

1. 普通 steer 指令在模型返回、工具完成、LoopStep 完成、验证开始、checkpoint 创建和 heartbeat 检查点读取；高风险动作前必须重新读取。
2. pause、cancel、takeover、拒绝高风险动作等控制指令优先处理。当前外部动作不能安全中断时，必须记录 side_effect_uncertain 并进入 waiting_human 或 blocked，不能声称已经停止。
3. 与当前 GoalContract、project、workspace 或 TaskRun 相关的指令创建 GoalRevision；旧 plan 必须标记失效后才能重新规划。无关要求创建独立 Task，不把另一项目上下文注入当前 Loop。
4. Goal revision、plan revision、Attempt、step 和预算计数不能因为用户插话重置；每次 retry、fallback、resume 或 fork 都必须创建新 Attempt，并受 TaskRun 总预算限制。
5. 当前 Loop 必须同时受有限预算和无进展检测约束：最大 step、tool call、model call、Attempt、连续无进展步数和相同动作重复次数。达到任一上限时产生 loop_budget_exhausted 或 no_progress_detected，进入 waiting_human、blocked 或 failed，不得无条件重试。
6. 有进展至少应体现为状态变化、新 evidence、文件边界变化、验证结果变化或明确的新失败原因；仅重新生成计划或重复相同失败不算进展。
7. `InterruptRequest` 只在安全边界应用；应用前后必须写入 `interrupt_requested` / `interrupt_applied`，若副作用状态不确定则写入 `side_effect_uncertain` 并等待人工决定。
8. `LoopBudget` 的计数属于 TaskRun/Attempt lineage；用户插话、plan revision、fallback、resume 或人工接管都不能清零。任一上限达到后必须停止继续动作，并写入 `loop_budget_exhausted` 或 `no_progress_detected`。

`reject_action` 的命令载荷只有 `approval_request_id`。目标仍为 Loop，审批必须匹配项目、
Loop 和 TaskRun，且为有效的 metadata-only 待审请求。固定构建、测试使用独立决策入口。
审批锁内核对目标并写入 `interrupt_requested`，拒绝快照同步后才写 `action_rejected`、
`interrupt_applied` 和命令回执。拒绝不改变 Loop 状态或版本；不撤销已决定的授权。
拒绝链中断或副作用不确定时不能推定已拒绝或自动重放，恢复核对不得据此授权执行。

## 八、Verification、Artifact 与 Evidence

`VerificationResult` 至少包含：

~~~text
verification_id
task_id
task_run_id
attempt_id
check_type
command_or_evaluator_ref
status             # passed | failed | skipped | blocked
exit_code?
output_summary?
artifact_refs
failure_category?
started_at
finished_at
~~~

`Artifact` 是产物引用；`Evidence` 是支持某个状态或结论的证据。二者不能只用自由文本互相替代。

Phase 1 的 run summary 必须能从 task、attempt、event、verification、checkpoint、side effect 和 evidence 反查到原始记录。

最小运行摘要至少记录 `project_id`、`goal_id`、`loop_run_id`、`task_run_id`、`final_status`、`step_ids`、`file_changes`、`verification_status`、`event_ids`、`verification_event_ids`、`trace_ids`、`checkpoint_ids`、`side_effect_ids`、`event_count` 和 `generated_at`。当前开发垂直切片只满足已有 loop/event/verification/trace/checkpoint/side-effect 引用的范围；在 Task/Attempt/Evidence schema 和关联事件实现前，不得宣称满足完整反查契约。

### empty-sum-v1 构建与测试证据

该限定配方区分发布前原版复现、发布后原版对照和已发布候选，三者审批不能互换。
发布前 `--reproduce` 使用 `empty-sum-v1:reproduce:1`、`empty-sum-v1:reproduce-test:1`。
复现键由操作者提供，不代表持久 TaskRun。构建只取工作区已核对的原版字节；
发布后 `--baseline` 则使用内置原版，不能代替修前观察。
每次复现操作持锁重读项目事件和三份输入，已有同工作区同目标的发布授权、启动、
源码变更或回读记录即拒绝，包括换键或恢复原文。只有新的构建请求可以在账本与锁均不存在时初始化审批。
这不是对外部修改、跨项目历史、日志整体丢失或同 UID 绕锁改写的检测。

已发布候选有三种构建意图。人工校准候选使用 `empty-sum-v1:build:2`，
已验证模型来源的校准候选使用 `empty-sum-v1:build:3`，其它已验证模型候选使用
`empty-sum-v1:build:4` 及 `artifact_policy=local_build_receipt`。
模式由重新核验的发布来源派生。单独修改回执字段不能取得模型候选资格。
模型路径保留原始完整源码清单及提案身份，固定接口、检查器、探针和工具配方仍参与意图绑定。

构建与测试分别使用独立的一次性审批。构建最多编译一次检查程序和一次探针，失败即停，
不执行产物、不自动重试；校准候选继续核对已知程序摘要。
动态候选由可信本地构建器回读程序并记录实际摘要和大小，测试意图绑定该策略、
三阶段回执字节及实际产物，执行前重新验证整条来源、审批与文件链。
构建成功不计为功能通过，缺少完整结果的退出失败不计为缺陷复现。
不确定现场及已消费审批均不得通过换键或移走目录恢复授权。

构建和测试分别在各自目录用 `finalization-pending.json` 保护成功写入的终态回执。
标记仍在时，即使回执内容完整也不能认证。配方摘要包含构建执行器源码，
升级变更摘要后不能自动复用旧审批或把旧回执作为新意图的证据。
原版复现只有在只读回查核对两次消费、输入、程序、回执、检查器失败 101 及五组探针后
才报告 `defect_reproduced=true`，交付仍为 `incomplete`。未保留原始测试输出，
回查仅验证其摘要格式；不能独立证明模型已观察该失败。

仅上述已复现的只读回查附加 `test_diagnostic`；其它结果省略该字段，旧回执不修改。
其 `projection` 使用 `schema=empty-sum-v1:test-diagnostic:1` 和 `policy_version=1`，
只含固定分类（`source_kind=test`、`category=functional_test_failed`、`failed_case=empty`）、
`test_exit=101`、`probe_exit=42`、`complete=true` 以及原版、构建意图、测试意图和测试回执的
`source_sha256`、`build_intent_sha256`、`test_intent_sha256`、`receipt_sha256`。
`projection_sha256` 为键按字典序排列的紧凑 JSON 投影字节的 SHA-256（`sha256:` 前缀）。
`complete` 只指上述固定诊断完整；摘要不能证明来源身份，不能替代 TaskRun、Attempt、预算或授权。
父任务引用现支持固定 Linux 入口写入的五条 v1 事件；入口只建立事实链，不授予修复权限。
严格要求 begin -> failure -> record -> reopen 的顺序，拒绝重复记录，详见[父任务引用合同](P13_FAILURE_FEEDBACK_CONTRACT.md#pre-fix-parent-reference-v1)。

已领取子尝试的修复请求按[预检合同](P13_FAILURE_FEEDBACK_CONTRACT.md#offline-repair-request-preflight-v1)
核对配置、诊断、输入与费用预留。`review_sha256` 覆盖移除该字段后的紧凑 JSON 报告，
键按字典序排列。`input_hash` 覆盖实际协议请求体。两者都不构成源码披露或收费调用授权。
Linux 可信操作员通过[单次费用确认](P13_FAILURE_FEEDBACK_CONTRACT.md#operator-fee-confirmation)
显式传入当前价目、调用 ID、限额和两项风险决定。凭据引用解析失败时不消费调用次数。
实际账单可能超出本地限额，未确认的结果须先对账，不自动重发或发布。
核对合格的私有提案后，`publication_sha256` 将结算、根任务、修复尝试、工作区和候选内容
绑定到[专用发布审批](P13_FAILURE_FEEDBACK_CONTRACT.md#dedicated-repair-publication-decision-v1)。
仅允许单次批准或拒绝。此决定不消费许可，也不证明写入或验证成功。
[专用发布循环](P13_FAILURE_FEEDBACK_CONTRACT.md#repair-publication-loop-start-v1)
复用已保留的修复循环 ID。重放启动事件时，原任务累计占用一步和一次工具调用；
恢复报告分别展示模型结算和待核实的发布结果。只有启动记录时禁止推断审批已消费或文件已改变。
[发布写入](P13_FAILURE_FEEDBACK_CONTRACT.md#reviewed-publication-write-v1)沿用 edit_source 的
策略、检查点、工具审计和独立回读。专用许可只消费一次。循环结束不关闭修复尝试，不授权编译测试。
[修后预检](P13_FAILURE_FEEDBACK_CONTRACT.md#published-repair-build-review-v1)在同一任务内核对原版回执、
模型记录、已消费的发布许可和实际候选。意图摘要不得替代独立构建审批。
[修后构建决定](P13_FAILURE_FEEDBACK_CONTRACT.md#repair-build-decision-v1)使用新验证键，
同一意图不能换键重复申请。批准不延长有效期，不消费构建或测试预算。
[构建启动](P13_FAILURE_FEEDBACK_CONTRACT.md#repair-build-start-v1)须在同一任务中检查完整发布记录，
先记录一步和一次工具调用，再消费单次许可。启动后禁止再次构建，结果未知时须人工核对。
[修后测试预检](P13_FAILURE_FEEDBACK_CONTRACT.md#repair-test-review-v1)要求齐全的构建回执和产物，
只允许已重放的唯一构建启动记录与原发布共存。测试意图关联同一任务、尝试和构建，不授权执行。
[独立测试申请和决定](P13_FAILURE_FEEDBACK_CONTRACT.md#repair-test-decision-v1)重新核对测试摘要和构建产物，
批准前须检查人工否决，拒绝不得被同一意图的另一把验证键覆盖。
[同任务测试启动](P13_FAILURE_FEEDBACK_CONTRACT.md#repair-test-start-v1)先持久记录并扣除一步和一次工具调用，
再消费测试许可。每个被测进程启动前重查否决和有效期。中断后保留现场，禁止重放执行。

该实现依赖可信本地存储、工具链及独占运行目录，不防御同 UID 有权限者联合重写回执与程序。
资源限额为进程级限制，不构成进程树总配额。五项固定探针只验证有限用例，
编译失败尚无面向模型的诊断反馈。此证据子集不关闭真实模型自主修复或通用开发验收。

## 九、错误、失败和恢复

Phase 1 最小 failure category：

~~~text
schema_error
storage_error
policy_blocked
tool_error
model_error
context_error
verification_failed
checkpoint_error
side_effect_uncertain
human_required
cancelled
timeout
~~~

失败处理规则：

- tool/model/network 失败不直接修改既有 policy。
- retry、fallback、resume、fork 产生新 Attempt，并保留失败 Attempt 的证据。
- side effect 不确定时默认进入 `waiting_human` 或 `blocked`，不能自动重放。
- checkpoint 只承诺 metadata 中明确覆盖的范围。
- 失败信息必须可审计，但敏感正文按 `redaction_class` 处理。

## 十、Schema 与迁移

- 所有持久化表、JSONL、registry 和 artifact metadata 都带 schema version。
- Phase 1 只允许向后兼容的新增字段和新增事件；改变字段语义必须提升版本。
- 读取旧版本时必须显式执行 migration 或拒绝读取，不能静默按新语义解释。
- migration 必须可重复执行，失败时保留原始数据并产生 migration event。
- 任何破坏性迁移在 Phase 1 默认要求人工确认和备份/回滚依据。

## 十一、Secret 与敏感数据边界

- registry、prompt、trace、event、checkpoint、run summary 只保存 `auth_ref`，不保存 API key、token 或认证响应。
- provider adapter 只在调用边界解析 `auth_ref`；解析后的 secret 不进入普通日志和错误摘要。
- 测试 fixture 使用假值或不可用占位符，不能复用真实认证信息。
- 日志与 trace 默认保存摘要、hash 或 artifact ref；保存敏感原文必须经过 PolicyGate 和数据分类。

## 十二、Phase 1 验收映射

实现任务与验证必须能够对应到以下契约：

| 契约 | 最小验证 |
|---|---|
| EventEnvelope | 字段、版本、顺序、重复事件去重 |
| Task state machine | 合法迁移通过、非法迁移拒绝 |
| Attempt | retry/fallback/resume/fork 都产生新 Attempt |
| BoardProjection | EventLog 重建结果稳定 |
| Command | command_id 幂等、version conflict 被拒绝 |
| Verification | succeeded 缺 evidence 时不能通过 |
| Secret boundary | 序列化和 trace 中没有认证明文 |
| Failure category | 失败可分类并可反查原始证据 |

## 十三、Memory Contract 边界

Phase 1 采用 `docs/MEMORY_SCOPE_AND_LIFECYCLE_CONTRACTS.md` 作为 memory scope、lifecycle、provenance、visibility 和 promotion 的补充规范。实现必须遵守以下最小边界：

- `WorkingMemory` 只服务当前 run；
- `MemoryCandidate` 可以从事件和验证结果产生，但不等同于 accepted memory；
- Project memory 必须带 `project_id`、来源和适用范围；
- Global memory 和 CrossProjectLink 在 Phase 1 只保留 schema/事件边界，不自动 promotion、不隐式共享；
- checkpoint、event log、state store 和 long-term memory 不能混成一个事实表；
- retrieval 先执行 PolicyGate、scope、lifecycle 和 provenance 过滤，再使用可选索引；
- memory、recipe、skill 或 routing 的提升必须有证据、验证、版本和回滚引用。
- Wiki 只能作为带 source citation 的派生知识视图；`WikiPageCandidate` 不等同于事实或全局规则。

Phase 1 允许实现：durable event/state/checkpoint、run 级 working memory、项目级 candidate、确定性 metadata retrieval 和 local verified recipe candidate chain。向量库、图数据库、全局自动提升、跨项目隐式可见和无审批自进化均属于后续阶段。

## 当前结论

完成本文件并同步 Phase 1 Scope、Design、TODO、Validation 后，才可以把 Phase 1 标记为：

```text
design contract locked
```

这仍不等于 runtime 已实现；实现完成必须由代码、测试、运行日志和可复现验证证明。
