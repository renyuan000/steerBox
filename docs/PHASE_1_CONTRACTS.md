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

`goal_revision_created` 是当前版本记录 goal/plan 修订预算的正式 task_run 事实；它不替代内部
`goal_revised_and_plan_replaced` / `plan_execution_*` 计划读模型，也不能由内部计划事件推断。
事件信封必须使用 `aggregate_type=task_run`、`aggregate_id=task_run_id`，绑定 project/goal/task/
task_run/attempt/loop，`redaction_class=metadata_only`，并在 `causation_id` 引用同次内部
`goal_revised_and_plan_replaced` 事件的 event_id。payload `schema_version` 只接受 1，字段闭合：
`goal_revision`、`parent_goal_revision`、`goal_object_version`、`plan_id`、`plan_revision`、
`parent_plan_revision`、`plan_object_version`；不记录目标或计划正文。第一次修订从初始
goal revision 1 产生 2（parent=1），之后每次 parent 等于上一次 revision 且 revision 严格加一；
plan revision 第一次必须为 2（parent=1），之后 parent=revision-1 且 `plan_id` 不变。
StateStore 只接受当前 Running Attempt 上的该事件：校验 schema、goal/plan parent 链、`plan_id`
连续、预算 `max_goal_revisions`；要求 `loop_run_id` 非空、`causation_id` 指向已经出现且
sequence 更早的同 task_run/loop/attempt 内部计划事件，并要求内部 payload 中
`goal_revision`、`parent_goal_revision`、`goal_object_version`、`plan_id`、`plan_revision`、
`parent_plan_revision`、`object_version` 与正式事件对应字段完全一致。成功时恰好增加一次
`goal_revisions_used`，将 heartbeat 设为事件 `occurred_at`，并在生命周期收尾增加一次 TaskRun
object_version。内部计划投影、plan object version 和 RecoveryState 仍由各自读模型核对。StateStore 还按
TaskRun 校验正式 `goal_revision_created` 的 `goal_object_version` 与 `plan_object_version`：
首条正式修订两者都必须大于 1，之后两者都必须严格大于上一条已接受的正式修订；不要求正式修订
之间连续 +1（中间计划阶段推进仍由计划投影校验），不跨 TaskRun 共享版本历史，旧日志无正式
事件时不推断或回填。

生产者仅在写有 task_run_started 的 observation 任务中生成正式事件；repair 任务和未记录
task_run_started 的 controller 暂不生成，保持原行为。当前实现按内部计划事件、
`goal_revision_created`、`plan_invalidated` 和 `task_run_evidence` 证据边界四次追加并预留 4 条
容量；任一正式事件或 evidence 追加失败时 controller 不提交
goal/plan/budget/heartbeat/object_version，但可能留下内部事件及部分正式事件前缀；写入/同步后
返回错误的 evidence 也可能已落盘。回归测试要求这些前缀被 RecoveryInput 报告为
InconsistentState。成功后 `goal_revision_created`、`plan_invalidated` 与 evidence 各增加一次
TaskRun object_version，attempt evidence 边界立即覆盖内部计划事件 ID，下一次 observation
边界不重复追加。旧日志没有正式事件时 StateStore 不推断或回填修订次数，也不从内部计划事件
补记预算；当前仍按现有 TaskRun 快照与严格计划投影比较，不实现自动修订迁移。当前不实现
controller resume 或跨进程恢复。

`plan_invalidated` 记录被替换计划修订失效的正式 task_run 生命周期事实，不替代内部
`goal_revised_and_plan_replaced` / `plan_execution_*` 计划读模型。事件信封使用
`aggregate_type=task_run`、`aggregate_id=task_run_id`，绑定 project/goal/task/task_run/
attempt/loop，`redaction_class=metadata_only`，`correlation_id=loop_run_id`，
`causation_id` 引用同次内部 `goal_revised_and_plan_replaced` 的 event_id，`occurred_at` 与该次
`goal_revision_created` 相同。payload 只接受 `schema_version=1` 且字段闭合：
`invalidated_goal_revision`、`plan_id`、`invalidated_plan_revision`、
`replacement_goal_revision`、`replacement_plan_revision`；不记录目标或计划正文。旧/新 goal 与
plan revision 各满足 `invalidated + 1 = replacement`，`plan_id` 非空且与源事件一致。
StateStore 只接受当前 Running Attempt 上、唯一且按 lifecycle sequence 排序的该事件，并要求：
存在当前 TaskRun 最近一次已接受的 `goal_revision_created`；本事件 sequence 晚于该源事件且
project/goal/task/task_run/attempt/loop 与源事件一致，`correlation_id=loop_run_id` 且等于源事件 correlation_id、`occurred_at` 等于源事件 occurred_at、`task_id` 与源事件一致；`causation_id` 指向同 task_run/loop/
attempt 且 sequence 更早的内部 `goal_revised_and_plan_replaced`；内部 payload 的
`goal_revision`、`parent_goal_revision`、`plan_id`、`plan_revision`、`parent_plan_revision`
与 `invalidated_*` / `replacement_*` 字段完全对应；同一旧 plan revision 不得重复失效，
重复 event_id、乱序、终端/非当前 Attempt、缺失源 `goal_revision_created` 或伪造源计划修订均
拒绝。成功时作为生命周期事实恰好增加一次 TaskRun object_version，不消耗
`goal_revisions` 预算，也不独立刷新 heartbeat（生产者复用同次 goal revision 的时间）；没有
`plan_invalidated` 的旧日志和既有 `goal_revision_created` 记录继续兼容，不从内部计划事件推断
或回填。StateStore 不强制每个新 goal revision 都出现 `plan_invalidated`，也不强制其紧邻源事件或位于
`task_run_evidence` 之前，只要求晚于源事件且字段一致；因此无法仅凭 StateStore 区分“旧日志省略”与
“新历史漏发”。严格计划投影只读取内部计划事件，不把该 task_run 事实当作计划阶段或对象版本来源。

RecoveryInput 在存在 `RecoveryPlanState` 时还要求：
`goal_revisions_used <= max_goal_revisions`，
`plan.goal_revision - 1 == goal_revisions_used`，且 `plan.plan_revision - 1 == goal_revisions_used`。
这记录当前唯一生产者 `revise_plan_objective` 的同步递增与每次消耗一次 goal revision 预算的
不变量；没有 plan 元数据的旧记录继续保持兼容。该只读对账不依赖 StateStore 是否存在 TaskRun
投影，不改变 `resume_authorized`，但可能把 verdict 变为 `InconsistentState`。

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

源码发布完成后，`apply-source`、`apply-source-set` 与 `verify-source` 的回执可包含闭合的
`model_feedback` 元数据（schema `steerbox-source-feedback:1`），仅记录验证状态、相对路径、
前后摘要、验证事件和序号、loop/task/attempt 标识及 `bytes_verified`/`tests_run`，不含源码正文。
下一次有界源码提案可通过 `--after-verification <apply-or-verify-result.json>` 将其转换为只含元数据的
observation；反馈路径必须在该次授权的源码清单中，且 `after_sha256` 必须与当前源码摘要一致，反馈内容纳入
来源预检的授权摘要。默认情况下标识字段只做格式校验，预检和提案入口不核对事件历史，不证明标识真实或与
验证事件对应。显式 `--require-verification-history once`（须与 `--after-verification` 同用）时，预检读取
同一配置的 EventLog，并要求 request project 与 `config.project_ref` 一致；它要求唯一的
`source_bytes_verified` 事件匹配 ID、序号、project/loop/task_run/attempt、path、after 摘要、
`tests_run=false`、`tool_id=edit_source` 与 `verification_result.status=passed`，并要求其前存在唯一、
序号为正且严格递增的 `source_patch_authorized`（before/after 摘要与 workspace root）、
`source_patch_started` 与 `file_change_recorded`（tool_id=edit_source）。链中的
`workspace_root_hash` 还必须等于本次请求工作区按 canonical/dev/inode 规则计算的 root；同一相对路径
和文件摘要但不同工作区的历史仍拒绝。该检查只绑定上述字段和 status，不解析完整 VerificationResult、
不重读工作区源码字节、不验证审批或授权模型调用。
`state_projection` 存在但非 `updated` 的回执不接收为反馈输入。该反馈不授予、也不自动执行后续写入或测试，
不证明模型身份，不绑定为同一 TaskRun/Attempt 的自动续跑；每次后续提案仍须新的来源预检、费用授权和人工审查，
写入仍须独立批准。同一 TaskRun/Attempt 的完整源码反馈闭环仍待实现。

有界源码提案新增显式 `--retain-task once` 基础切片：授权摘要绑定保留策略、继续执行预算
（`max_attempts=3`、`max_steps=limit+2`、`max_model_calls=limit+1`、`max_tool_calls=2*limit+1`）
及按 canonical/device/inode 计算的 `workspace_ref`，并在预检结果中暴露。成功时 proposal Loop 完成、
当前 Attempt 以 `waiting_human`/`verification not_run` 结束，但 root TaskRun 保持 `Running`，
不写 `task_run_succeeded` 或 `task_run_waiting`。该模式是后续 same-TaskRun apply/feedback 的基础，
当前尚无生产续跑入口，不授予 apply、反馈或自动审批权限；默认模式仍在完成后关闭 TaskRun/Attempt。

同 TaskRun 源码 apply（Commit 2 切片）新增
`review_scoped_in_task`、`apply_scoped_in_task` 及 CLI
`dev review-source-set-in-task`、`dev apply-source-set-in-task`。
该路径只接受唯一 Running root TaskRun，要求调用方给出的 parent Attempt 就是当前 Attempt 且为
WaitingHuman proposal Attempt；`ProposalSourceSelector` 必须绑定该 root/parent。apply 继承 root 的
origin Project/Goal/Task，创建下一个 child Attempt（`<root>:attempt:2` 或后续编号，reason=resume
并链接 parent）及唯一 apply Loop（`<root>-source-apply-<attempt_no>`），不追加新的
`task_run_started`。在消费一次性审批前，先持久追加 child `attempt_started` 与 apply
`loop_started`；后者带 `source_apply` claim，绑定 root/parent/child/apply loop、approval request、
源码清单摘要、审批摘要及已验证 proposal source。审批摘要绑定 root/parent/child/apply loop/approval
request、selector、源码清单、before/after、workspace root 与 proposal source；apply 前后重新核验
proposal source 与 `workspace_ref`。事件、审批、模型调用、工具调用、checkpoint、side-effect 与 trace
标识必须未使用；错误 root/parent/selector/workspace、字节漂移、已用审批、已有 apply Loop/child
Attempt 或部分前缀均拒绝，且拒绝时不得写入或消费审批。成功时验证事件归 child Attempt，apply Loop
完成，child Attempt 以 `succeeded`/verification `passed` 与 evidence refs 结束，root TaskRun 保持
`Running` 且不写 `task_run_succeeded`；回执返回既有 apply result 与 `model_feedback`，并携带
same-root IDs。新 run 的 `review_scoped`/`apply_scoped_once`/`verify_source` 保持不变。该切片仍不提供
独立的 same-root verify API/CLI（需重新计算 same-root 审批摘要并复核完整发布链，当前不以弱校验入口代替），
该切片本身未包含 held root 的模型反馈阶段或生产续跑入口；后续切片已实现工具自由模型反馈与独立只读
same-root verify（见下节），生产续跑仍未实现。

同 TaskRun 无工具模型反馈（Commit 3 切片）新增 `ForegroundProviderRun::prepare_source_feedback`、
`source_feedback_target`、`BoundedSourceFeedbackProviderRun` 与 CLI
`loop preflight-source-feedback` / `loop provider-source-feedback`。目标校验只接受：
唯一 Running root TaskRun，准确为两个 Attempt（WaitingHuman proposal Attempt 与
Succeeded/verification passed 的 apply child Attempt），当前 Attempt 就是 apply child；root 的 Loop
必须准确只有 proposal Loop 与确定性 apply Loop（`<root>-source-apply-2`）两个，二者均 Completed、
start Attempt 分别匹配，project/goal/task_run 与 origin 一致，不允许额外 completed/active Loop；
apply Loop 的 `source_apply` claim 必须唯一且绑定 root/proposal/apply/child/loop 及 proposal_source
的 project/task/attempt/proposal loop；apply Attempt 的 evidence refs 必须包含 feedback verification
event；来自 apply 回执的闭合 `SourceFeedback` 元数据在项目日志中匹配唯一
`source_bytes_verified`、`source_patch_authorized`、`source_patch_started`、
`file_change_recorded` 链及当前工作区 root，且 `verification_result` 必须满足验证身份字段
（verification_id 为 `<apply_loop>:step-1:source_bytes`、task_id 必须等于 retained root origin
task id（旧 apply 事件缺少 envelope `task_id` 时仍须与 verification_result.task_id 及唯一
 `task_run_started` origin 一致，不能同时缺失）、task_run_id/attempt_id 匹配、
check_type=`source_bytes`、command_or_evaluator_ref=`source_readback_v1`、status=passed、
artifact_refs 含 after_sha256）；没有活动 Loop；feedback Loop/Attempt 与所有相关存储
标识未使用；`config.reported_token_limit` 必须与 root TaskRun 的 reported token budget
`Some/None/limit` 精确一致，且对 feedback model call id 调用 `check_send`，拒绝 blocked/exhausted/
settled；预算仍可容纳下一个 Attempt/step/model call。CLI 只读闭合 apply result 字段（未知字段拒绝），
绑定 apply result 摘要、root/parent/apply/feedback Attempt、feedback Loop、project/goal/task、
workspace 与 canonical/dev/inode `workspace_ref`、provider/model/objective/observation、prompt hash，
并以 `--authorize-feedback` 校验执行授权；不读取源码正文、不向模型提供工具。`--check-credential once`
只在预检阶段检查 `env:NAME` 可用性且不进入授权摘要；执行只允许 `--credential-source env`。

反馈阶段不追加 `task_run_started`，以 reason=resume、parent=apply Attempt 启动下一个 child Attempt
（`<root>:attempt:3` 或后续编号）及唯一 feedback Loop
（`<root>-source-feedback-<attempt_no>`）；`loop_started` 携带 `source_feedback` claim
（root/proposal/apply/feedback/loop、闭合 SourceFeedback、prompt hash、workspace_ref）。
prompt 仅包含闭合 SourceFeedback 元数据与调用方 objective/observation；模型适配器只接受
`complete_loop` 且无 action，工具列表为空，最多一次模型调用，拒绝任何 action 或其他 decision。
成功时 feedback Loop 完成、child Attempt 以 `succeeded`/verification `not_run` 与累计 evidence refs
结束，root TaskRun 以 `succeeded` 与同一 `not_run` 结束，累计 evidence 仍包含已验证 apply 的
verification event；`completion_matches` 还要求最终 Attempt 与 TaskRun evidence 包含该 apply
verification event。feedback 阶段本身不运行 verifier，不伪造 `passed`。失败、取消、预算/token 门槛、
provider/action 失败或历史不一致时不得写 `task_run_succeeded`，也不得重复调用模型。该切片没有人类审批（无写入），不自动发起第二次源码提案，也不改变 recovery `resume_authorized`。
独立 same-root verify 由后续切片实现：它不增加模型调用，只读事件/审批账本快照与工作区字节。

独立只读 same-root verify（同任务反馈切片 4）新增 `verify_source_in_task` 与 CLI
`dev verify-source-in-task <config> <root-task-run-id> <absolute-workspace> --apply-result <json>
--proposal-source <loop> <task> <attempt> <proposal-dir> <authorization>
(--source <relative-path> <current_sha256>)...`。事件与审批账本及锁文件以只读句柄取得并加锁，验证结束前后
比较文件/锁 metadata 与工作区 root；不创建或修改事件、审批、状态、工作区，不消费审批、不调用模型。
重构 StateStore 要求唯一 root origin Project/Goal/Task、project=`config.project_ref`、
`workspace_ref` 匹配；允许 root `Running`（仅 proposal+apply 两个 Completed Loop）或 feedback 后
`Succeeded`（仅再增加确定性 feedback Completed Loop，当前 Attempt 3），apply Attempt/Loop 在两种状态下
均须验证。apply 回执必须是闭合字段（`status=applied`、`written`/`bytes_verified`、`tests_run=false`、
`state_projection=updated`、`source_binding=verified_model_proposal`、root/parent/apply/loop/path/
before/after、SourceFeedback、verification_result identity、proposal_source、approval request/digest；
回执 parent Attempt 必须等于 proposal Attempt，可选 `source_set_sha256` 仅允许缺省或等于重算摘要，
null/其他类型拒绝）。
从调用方 ProposalSourceSelector（目录规范化）与独立 `verify_completed_proposal` 重新推导 proposal
source，并与 pinned history、回执、claim、authorized 事件比对；由当前源码版本恢复 apply 前 source set，
重算 `in_task_approval_digest`，并核对回执、apply `source_apply` claim、source_patch_authorized 的
approval request/digest/source set；apply Loop/Attempt 的 claim、source_patch_authorized/started/
file_change/bytes_verified 链及 source_binding/proposal_source、verification_result identity、policy_decision/
step_started/step_completed/loop_completed/attempt_finished 证据与顺序必须唯一且一致，且 apply Attempt
evidence 必须包含 verification event。审批账本要求恰好一个匹配记录：request/status=Consumed/scope=Once、
project/session/task/tool/capability 绑定重新计算的审批摘要及其他关键字段一致，且审批记录的
`resolved_at` 必须满足 `request.created_at <= resolved_at <= source_patch_authorized.occurred_at < expires_at`；
工作区用
`verify_published_files` 对照 supplied 当前版本验证 target 当前摘要等于 after。任何不匹配 fail-closed；
当 root 为 feedback 后 `Succeeded` 时，还验证唯一 feedback `loop_started` 的 `source_feedback` claim
（schema、root/proposal/apply/feedback Attempt、feedback Loop、闭合 SourceFeedback 与回执一致、
prompt_hash 格式、workspace_ref、project/goal/root 绑定）、唯一 feedback Attempt 3 `attempt_started`
（resume/parent=apply/route 与 prompt-pack 标识）、唯一一次 feedback model call（started/completed
identity、model_call_id、route/prompt pack、decision=complete_loop、非空 summary、无 action）、无
feedback tool/action/file_change/source-write/failure 事件、step_started/step_completed/loop_completed、feedback attempt_finished
（succeeded/not_run，evidence 含 apply verification 与实际 feedback model completion），以及唯一
root `task_run_succeeded` 指向 feedback Attempt 且最终 evidence 含 apply verification。当前事件只有
claim 记录 rendered prompt hash，没有第二个 durable prompt artifact 可重算该哈希，因此
`prompt_hash` 仅做非空/合法 sha256 校验；其余 claim 字段均与事件、回执或状态交叉绑定。成功输出
`status=verified`、`bytes_verified=true`、`tests_run=false`、IDs、审批摘要、验证事件/序列、source
set/workspace root 与 `source_binding`。

同根两 cycle 源码继续（同任务反馈切片 5）将保留任务扩展为 `--retain-task once|twice`：`once`
保持原行为、授权摘要和预检形状；`twice` 为同一 root 预留 6 Attempts、`2*(limit+2)` Steps、
`2*(limit+1)` Model calls、`2*(2*limit+1)` Tool calls 及按 cycle 翻倍的其余上限，在授权范围和预检中
显式绑定 `task_handoff_cycles=2` 与扩大后的预算。feedback CLI 增加 `--continue-task once`：预检始终
暴露 `continue_task`，继续模式进入授权摘要；执行把 feedback Attempt 以 `succeeded`/`not_run` 收尾并
保持 root Running，不写 `task_run_succeeded`，默认模式仍完成 root。随后 source-proposal CLI 可用
`--continue-task <parent_attempt>`（不得与 `--retain-task` 同用）在同一 Running root 下启动下一个
child Attempt 与新的 proposal Loop，不写第二个 `task_run_started`，校验 held feedback（claim、单一
model call、attempt_finished evidence）、同一 project/goal/task 原点、确定性 Attempt/Loop lineage、
唯一 Loop/Attempt/event/model/tool/audit 标识及剩余预算；held feedback 的共享校验与 verifier 同步，
拒绝 feedback 域 `tool_call*`/`model_action*`/`file_change_recorded`/`source_patch_*`/
`source_bytes_verified`/`workspace_recovery_required`/`goal_alignment_checked`/`side_effect_recorded`/
`checkpoint_created`/`verification_*`/`step_failed`/`loop_failed`/`task_run_failed`/`task_run_cancelled`/
`task_run_waiting`，按 feedback Loop 或 feedback Attempt 归集唯一 model call 并要求 aggregate
`loop_run`，将 claim 的 before/after/path/workspace 绑定 apply `source_patch_authorized`，并要求
apply Attempt 的 evidence 含 verification event；continuation 预检只读事件/状态历史，
store/lock 身份检查延后到加锁执行，预检/授权绑定 `task_continuation`（root/parent/proposal
Attempt/loop/workspace_ref/budget）并报告 `continuation_history_checked=true`，成功时 proposal Attempt
仍为 `waiting_human`。apply 审批占用只按新目标 Loop/request 判断：前一 cycle 已 Consumed 审批可共存，
新 Loop/request 的复用/重复/未知审批仍拒绝；不按 root/tool 拒绝其他历史审批。feedback 目标与
completion matching 泛化到 apply Attempt 5 / feedback Attempt 6 及最终 feedback，并验证确定性
Attempt/Loop ancestry；feedback `--continue-task once` 仅允许两 cycle root 且当前为首 cycle，并要求
feedback 后剩余预算可容纳完整下一 cycle，否则预检与执行均拒绝。完整两 cycle 链恰好 1 个
`task_run_started`、1 个最终 `task_run_succeeded`、6 Attempts/6 Loops。`verify_source_in_task` 仍只
验证单 cycle 链，未宣称验证两 cycle root；两 cycle root 会被 fail-closed 拒绝（不部分宣称验证成功）。

同根两 cycle 独立只读复验（同任务反馈切片 6）新增 `verify_source_in_task_cycles` 与 CLI
`dev verify-source-in-task-cycles <config> <root-task-run-id> <absolute-workspace>
(--source <relative-path> <current_sha256>)... --apply-result <cycle1.json>
--proposal-source <loop> <task> <attempt> <dir> <authorization> --apply-result <cycle2.json>
--proposal-source <loop> <task> <attempt> <dir> <authorization>`，按 cycle1→cycle2 顺序只读锁定事件/
审批账本与锁文件、比较 metadata，不写文件、不消费审批、不调用模型。它要求 root `Succeeded` 且恰好
6 Attempts/6 Loops、唯一 `task_run_started` 与唯一最终 `task_run_succeeded`，验证 cycle1 apply
Attempt 2/approval1 与 held feedback Attempt 3（`succeeded`/`not_run`、无任务成功、claim/单模型调用/
无工具/evidence）、proposal2 continuation Attempt 4（同一 root、无第二个 `task_run_started`、held
feedback lineage、`source_proposal` claim）、cycle2 apply Attempt 5/approval2/bytes 与最终 feedback
Attempt 6/root success。独立重推两个 proposal source、重算两个 `in_task_approval_digest` 并核对两条
审批记录（前一 cycle 已 Consumed 审批可共存，当前目标 Loop/request 唯一且 capability/status/time
合法）、两条 apply 链/policy/step/verification/evidence、两个 held/final feedback 阶段与 continuation
claim；由最终 manifest + receipt2 before + receipt1 before 重建 cycle2/cycle1 before versions，并要求
cycle1 后状态等于 cycle2 前状态，最终 workspace 字节与最终 manifest 匹配。两 cycle 复验还按阶段做
事件白名单与根身份绑定：proposal loop/Attempt 只允许只读提案事件（`task_run_started`、
`attempt_started`、`loop_started`、`strategy_selected`、`step_started`、`model_call_started/completed`、
`model_action_started/verified`、`model_quality_assessed`、`policy_decision`、
`tool_call_requested/completed`、`task_run_model_step_consumed/settled`、
`task_run_tool_call_consumed`、`task_run_evidence`、`step_completed`、`loop_completed`、
`attempt_finished`、`loop_stop_condition`、`resolved_loop_stopped`；工具 ID 仅
`rg_fixed`/`read_file`/`file_write_verification`），拒绝写入/验证/失败事件；apply loop/Attempt 只允许
已声明 apply 链及正常生命周期事件（`attempt_started`、`loop_started`、`step_started`、
`policy_decision`、`source_patch_authorized`、`source_patch_started`、`file_change_recorded`、
`source_bytes_verified`、`step_completed`、`loop_completed`、`attempt_finished`），拒绝未计入的
model/tool/verification/goal-alignment/write/failure 事件。引用任一已知 proposal/apply/feedback Loop
或 Attempt、或 root TaskRun 的事件必须满足 project_id=project、goal_id=goal、task_id 缺省或 root、
task_run_id=root，并核对 Aggregate 身份（task_run→root、loop_run→该 Loop、loop_step→该 step、
policy→允许工具），按 Loop 或 Attempt 归属，缺失 Attempt 不绕过。feedback 阶段采用显式允许集合与
基数：`attempt_started`、`loop_started`、`task_run_model_step_consumed`、`task_run_model_settled`、
`step_started`、`step_completed`、`model_call_started`、`model_call_completed`、
`model_quality_assessed`、`loop_stop_condition`、`resolved_loop_stopped`、`loop_completed`、
`attempt_finished` 各恰好 1 次；`task_run_succeeded` 0 或 1 次（最终 root）；未知事件、
`task_run_heartbeat`、第二个 `model_quality_assessed`、`task_run_evidence`（当前 feedback 路径不产生）
或未知 Loop 事件均拒绝。任何跨 cycle receipt/selector
交换、缺失/替换回执、审批/proposal/feedback/model/evidence 篡改、错误 parent/Loop ID、额外 Attempts/
Loops/事件或写入均 fail-closed。单 cycle `verify_source_in_task` 保持原行为并拒绝两 cycle root；
已有单 cycle live 证据仍可离线复验。

源码发布在启动、审批、写入和完成边界检查恢复输入容量。源码发布在启动、审批、写入和完成边界检查恢复输入容量。事件预留包含完整写入后同步失败的尾部，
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
`aggregate_id = task_run_id`。同一 run 的 Portfolio、Project、Goal 绑定保持一致；
同一 TaskRun 下的 Loop 必须匹配该 TaskRun origin 的 Project/Goal/Portfolio
（P13 专用修复发布循环保留合同规定的独立 Goal ID，但仍受 Project、Portfolio 与专用
保留 Loop 规则约束）。旧 v1 记录可以省略 `loop_run_id`；同一 Loop ID 的显式 TaskRun
绑定必须双向一致，且一个 Loop ID 不能同时绑定到不同 TaskRun。一个 Running TaskRun
可以依次拥有多个 LoopRun：同一时刻最多一个非终态 Loop；后续 Loop 只能在前序 Loop
均已终态、TaskRun 仍为 Running、且当前 Attempt 已终态或在前一 Loop 之后已启动新的
child Attempt 时开始；同一 Running Attempt 不能在 `loop_completed` 与
`attempt_finished` 之间开始第二个 Loop。显式携带 `attempt_id` 的 `loop_started` 在 TaskRun
已启动时必须等于当前 Attempt；旧式发布历史中 TaskRun 尚未启动前出现的 loop 事件仍保留兼容。
仅有任务启动事件的中断前缀仍可重建。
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

常驻控制宿主状态机的限定设计见 [RESIDENT_CONTROL_SLICE_DESIGN.md](RESIDENT_CONTROL_SLICE_DESIGN.md)。该隔离切片不消费持久 inbox、不实现控制器审计或崩溃恢复，不赋予执行权限，也不改变现有一次性入口。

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

### 受限只读动作无进展 v1（合同草案，待实现）

本节定义后续最小切片，不表示现有控制器、生命周期重放或恢复入口已经满足。
该切片只覆盖带 `expected_sha256` 的 `ReadFileVersion`：在既有策略和范围门禁后，
完整读取有界源码，并由独立的 `file_write_verification` 再次核对同一路径和摘要。
只有两次读取均成功、内容完整且未截断、验证通过、结果和身份可核对时才允许比较。
比较使用同一 project、TaskRun、工作区、有效目标范围、工具、规范化相对路径、
源摘要和验证绑定；模型提供的 action ID 与 step ID 不作为动作等价依据。
检查发生在工具执行之后，只能阻止后续自动动作，不能声称第二次读取未发生。

首次完整结果只建立基线。后续完整结果与基线相同，且中间没有尚未分类的目标、
范围、文件、副作用、其他工具或人工控制变化，才可计为一次重复且无新证据。
两次匹配只能证明各次读到的完整字节符合摘要，不能排除期间 A→B→A 或并发写入；
无法由可信观察确认中间变化时必须保持 Unknown。
参数或绑定变化不自动构成进展，也不自动清零；只有已核验的新状态、新证据、
文件边界或验证结果变化等满足上方处理边界的事实，才可按已记录的规则处理进展。
缺少基线、版本漂移、截断、读取或验证失败、脱敏失败、审计不完整和无法确认
中间变化均为 Unknown；Unknown 不能作为无进展、不能清零既有计数，也不能凭空
证明已有进展。普通无摘要读取、Git 状态和差异、搜索及 Markdown 链接检查不在
本版本可比较范围内。

建议以 `task_run_readonly_observed` 作为版本化生命周期事件；名称及闭合 payload
在实现前须固定。事件绑定当前 project、TaskRun、Running Attempt、step、模型调用、
工具完成和独立验证事件，并标记 baseline、repeat 或 unknown；每个逻辑 step 最多
一条。记录可重放比较所需的最小绑定和安全引用，不写入源文、模型正文或原始工具输出；
路径等元数据和摘要须符合数据分类规则，普通哈希不提供保密性。现有工具审计不包含
完整动作与结果，新的本地记录只证明受信执行器报告的事实，不证明独立来源真实性，
也不防同 UID 联合篡改。

每个逻辑 step 的动作观察至多更新一次相应计数，重放从已确认前态和事件重算，
不得接受调用方伪造的计数、重复 step、错 Attempt 或超过预算的增量。动作观察与
现有模型请求指纹检测须区分，不能把同一步重复扣入同一计数；实现前须固定首次基线、
计数起算及同时达到两个上限时的优先级。仅已核验的实际进展可按合同重置连续计数；
Unknown、重规划、插话、暂停和切换 Attempt 不可清零。生命周期事件成功确认后才
推进投影、heartbeat 和 object version，审计失败不得继续自动动作。

已执行的模型调用和工具调用按原路径分别记账。进入下一轮前，先确认本次调用账本、
step 与验证证据，并按现有 `task_run_model_settled` 规则将可结算用量结算一次；
仅 Token 预算已启用时写该结算事件；未启用时保留模型账本的可得用量，不伪造事件。
实际启动的读取与独立验证各按既有规则扣一次工具额度；观察事件不额外扣工具额度。
未知用量保持未知，不借用前一次用量，也不得因观察事件重放再次结算。再持久记录
动作观察；达到上限时写入唯一 `no_progress_detected` 并停止后续调用，正常关闭路径
按上位合同进入 `waiting_human`、`blocked` 或 `failed`。若停止审计
失败，保留原停止原因与审计错误，不补造成功终态，不重复发送或重复结算；暂停、
取消及审计不确定的既有优先级仍须保留。

新事件须纳入 TaskRun 严格重放及快照版本定位。旧日志缺少该事件仍按旧语义读取，
比较基线为 Unknown，不能把缺失解释为零次重复或续跑授权。重启时仅从封口的事件
历史和已核对的 State 重建已确认基线、计数及其引用；工具已完成但观察缺失、事件
或停止审计结果不确定、用量未对账的前缀均需人工复核，不自动重放或续跑。恢复检查、
Running 投影和已恢复计数均不授予执行权限；跨进程续跑仍须另行满足身份、预算、
副作用与人工授权门禁。

验收须包含完整同版本重复、参数和已验证证据变化、Unknown 不清零、唯一事件和计数、
模型用量不重复结算、每次实际工具调用各扣账一次、停止审计失败及每个中断前缀；还须覆盖篡改引用、顺序、
Attempt、计数、重复事件、旧日志和旧 State 前缀重建。所有用例使用合成数据，
不以本合同草案或测试 fixture 声称完整 P6、崩溃恢复或真实 provider 验收完成。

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
[只读结果核验](P13_FAILURE_FEEDBACK_CONTRACT.md#repair-verification-inspection-v1)为待验收方案：
拟重读两侧回执并关联任务、测试输入和审批时序，结果不改变任务状态。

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

### Provider client deadline 与全局 timeout metadata store（Phase 1 窄例外，默认关闭）

模型调用 timeout 是本地客户端截止时间（client deadline），不是供应商官方 timeout。adaptive timeout
只能影响单次请求的 `client_timeout_ms`，不得改变 model/provider/endpoint/auth/route/effect，也不得推导
或覆盖 `--total-timeout-ms` 等总 deadline 预算。解析值必须在准备/预检阶段冻结并进入授权摘要与审计
metadata；运行中不得随全局统计或质量事件变化。显式配置/CLI 覆盖优先；adaptive 默认关闭且需显式
opt-in；全局 store 不可静默覆盖显式配置。

Phase 1 默认不进行跨项目、跨任务的模型、路由、效果或质量权重在线训练。作为传输层的显式、默认关闭的
窄例外，宿主在显式 opt-in 后可以使用 operator-scoped、全局、metadata-only 的 provider
client-timeout 统计，仅按 `provider_id + endpoint_id + model_id + protocol + streaming`（必要时加粗
粒度 `agent_role`）聚合成功完成且未被客户端 deadline 截断的调用延迟分位、计数、失败类别和客户端
deadline 元数据，用于推导单次请求的 `client_timeout_ms`。该统计不得保存或关联 prompt、objective、
observation、响应正文、项目或任务内容，以及 project/task/task_run/loop/attempt 标识、auth_ref/凭据、
完整 endpoint、认证头、request-id 或原始日志；不得参与模型、endpoint、auth、路由、效果或重试选择。
timeout/transport/429/5xx 只记失败或右删失计数，不作为正常延迟样本，也不得因失败率自动抬高 timeout。
无显式授权、足够样本或数据过期/损坏时回退固定配置。任何跨项目权重学习、默认路由改变、自动重试收费
调用或未经显式 opt-in 的自适应推导仍属 Phase 2 合同变更。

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
- 全局 provider timeout metadata store 不得复制完整 `ModelCallRecord`/`ModelCallFailureRecord`，必须使用字段 allowlist 投影；不得保存 prompt、项目/任务内容、凭据、完整 endpoint 或原始 request-id。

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
- Global provider timeout metadata store 不是 Global/Project Memory 或 CrossProjectLink，不参与 retrieval/promotion。

Phase 1 允许实现：durable event/state/checkpoint、run 级 working memory、项目级 candidate、确定性 metadata retrieval 和 local verified recipe candidate chain。向量库、图数据库、全局自动提升、跨项目隐式可见和无审批自进化均属于后续阶段。

### 候选记忆检索策略 v1

可信宿主显式调用 `retrieve_memory_candidates` 时，在既有命令、生命周期及查询
project/goal/task 范围检查后，使用独立 host-only 工具 `retrieve_memory_candidates`
评估当前 Goal 的 PolicyGate，并在读取候选 store 之前持久记录 `policy_decision`。
仅审计成功的 Allow 可继续；其他决策、审计失败均不读取 store 或返回候选。空
`allowed_tools` 沿用现有 PolicyGate 语义；非空白名单须明确包含此工具，
`forbidden_tools` 优先阻断。不自动修改 Goal 白名单，该工具不加入模型基线。

成功路径仍依次记录 `memory_retrieval_requested`、`memory_retrieval_filtered`、
`memory_retrieval_used`，保留原 scope、过滤、排序和 `returned_metadata_only`
语义；策略事件使用独立 ID。事件并非原子事务，失败可留下已确认的前缀，
不得伪造成功结果。候选对象可含脱敏摘要，但策略与检索审计不得复制摘要或
来源正文；候选不等同已激活记忆，不自动注入模型或授予其他权限。

## 当前结论

完成本文件并同步 Phase 1 Scope、Design、TODO、Validation 后，才可以把 Phase 1 标记为：

```text
design contract locked
```

这仍不等于 runtime 已实现；实现完成必须由代码、测试、运行日志和可复现验证证明。
