# Memory Scope and Lifecycle Contracts

## 2026-12-29 v2 显式失效入口

`revoke_project_memory` 与 `expire_project_memory` 现在针对当前 active 版本：v2 事件使用
`{memory_id}:v{version}:memory_revoked` / `memory_expired`，payload 仅 `{memory_id, object_version}`，
causation 绑定激活事件；v1 事件 ID/payload 保持不变。失效后默认检索隐藏当前版本，历史
`reconstruct_project_memory_version` 仍可回放接受记录；重复或非当前版本边界 fail-closed。
这不新增审批消费、正文、版本或自动来源发现。

## 2026-12-29 Wiki-first 判定窄切片

`ReadOnlyLoopController::retrieve_wiki_first` 复用显式 Wiki 查询的当前 run scope、PolicyGate、来源复核和审计；仅当前可用 claims 返回 `Wiki`，缺页、撤销/不可用来源、过期或低置信度返回 `MemoryFallbackNeeded`，冲突、权限和审计错误保持错误。fallback 只是提示，不授予 memory 读取权；宿主须单独使用受授权的 project memory 入口。它尚未接入默认运行流程，也不自动发布或消费审批。安全设计与低风险发布前置条件见 [WIKI_DEFAULT_SAFETY_DESIGN.md](WIKI_DEFAULT_SAFETY_DESIGN.md)。

## 文档定位

本文件把 `MEMORY_STORAGE_AND_CONSOLIDATION.md` 的讨论方向收敛为可实现的边界。它是 memory schema、可见性、生命周期和 promotion 的 Phase 1 约束补充；不代表当前仓库已经实现持久记忆、向量索引、图记忆或跨项目共享。

核心原则：

```text
事件是事实源，状态是当前投影，checkpoint 用于恢复，memory 用于复用经验。
```

## 一、四层可见性边界

### 1. Run / Working Memory

当前 `LoopRun`、`TaskRun` 或 `Attempt` 的临时工作集，包括当前计划、已读摘要、待验证事项、假设、工具结果摘要和当前 Goal 上下文。

- 默认只对当前 run 可见；
- 任务结束后可以压缩、归档或丢弃；
- 不得因为出现在 context 中就自动成为 project/global memory；
- 可被 checkpoint 引用，但不能替代 checkpoint。

2026-12-18 已实现的可见性子集：可信宿主在当前控制器调用
`ReadOnlyLoopController::working_memory()`，不能传入任意项目、运行标识或日志路径。
先检查待处理操作、策略审批与 Running 状态，再从持久化 EventLog 重建最近 32 步和当前计划元数据。
步骤只返回开始、完成或失败事件序号及截断标记；计划元数据只返回 plan/goal revision、阶段、
对象版本及终态/验证序号；不返回摘要、正文、plan/goal/loop ID 或项目候选。
步骤完成或计划终态不代表测试通过或恢复授权。视图本身不追加事件或写 StateStore；
`working_memory()` 先执行 `prepare_action()`，待处理人工命令仍可按原流程写审计。

步骤事件的 Project、Goal、Task（若存在）、TaskRun、Attempt、LoopRun、关联标识和 producer 必须吻合；
同一步开始和终止必须属于同一 Attempt。计划元数据由严格只读 `plan_revision_projection`
从完整历史投影，校验 TaskRun 级作用域、loop aggregate、schema、非空 Attempt 身份、序号、
初始版本、修订父子链、阶段转移和终态字段；计划属于 TaskRun，fallback 的 Attempt 切换允许，
不把 correlation_id/producer/task_id 或 Attempt 成员资格作为投影条件。任一投影失败使整个
WorkingMemory 不可用，不返回猜测阶段。日志沿用恢复检查上限（16 MiB、单行 1 MiB、10,000 条），
越限、未封口、断序、低于当前句柄确认水位、重复启动或身份冲突均不返回视图。
每次显式查询重新读取日志，不自动在模型循环逐步执行。水位不能证明跨进程完整性。
项目候选只能经独立的 scope 与 lifecycle 查询；两种结果不互转，不自动注入 prompt。
本接口不是模型工具或授权通道；通用 PolicyGate 接线、计划与假设等内容记忆、
长期归档及跨进程恢复仍未完成。

### 2. Project Memory

项目内部已确认的仓库结构、约定、验证命令、架构决策、失败模式和项目级 tool recipe。

- 默认只对一个 `project_id` 可见；
- 任何记录必须带 `project_id`、来源和适用范围；
- 项目 workspace 的读写权限不能由 memory retrieval 自动授予；
- 项目删除、迁移或脱敏时，关联 memory 必须按 retention policy 处理。

### 3. Global Harness Memory

跨项目可复用的通用工具 recipe、模型能力画像、共享 harness 经验、通用安全规则和经过验证的 procedural knowledge。

- 不能由单个项目的一次成功自动产生；
- 必须经过去重、证据审查、回归验证、版本化、审批和回滚登记；
- global memory 只能提供知识，不自动提供任何项目 workspace 或 secret 访问权；
- policy、skill、routing 等高风险对象必须另行经过对应的 promotion gate。

### 4. Cross-Project Relation Memory

只记录经授权的项目间关系，例如共享组件、依赖、接口契约、共同 incident、兼容性约束、迁移窗口和 evolution proposal。

- 关系记录必须明确 `source_project_id`、`target_project_id`、关系类型和授权范围；
- 默认只暴露关系摘要，不暴露另一个项目的原始文件、日志或凭据；
- 跨项目关联不等于跨项目读写授权；
- 每个项目保留独立 `PolicyGate`、workspace ownership 和 approval boundary。

## 二、核心对象

### MemoryRecord

```text
MemoryRecord {
  memory_id
  schema_version
  object_version
  memory_type              # episodic | semantic | procedural | relation | code_fact
  scope                    # run | project | global | cross_project
  portfolio_id?
  project_id?
  source_project_id?
  target_project_id?
  goal_id?
  task_id?
  task_run_id?
  title
  content_ref               # 结构化内容或受控 artifact 引用，不默认保存敏感原文
  content_digest            # sha256:<64 hex> of the redacted content bytes
  source_event_refs[]       # {event_id, relation}
  source_artifact_refs[]    # {artifact_ref, relation, repository_binding?}
  provenance
  confidence
  applicability
  validated_at
  fresh_until
  visibility
  lifecycle_state
  supersedes_memory_id?
  expires_at?
  created_at
  updated_at
}
```

`content_ref` 不允许成为绕过 EventLog、PolicyGate 或 secret redaction 的自由文本通道。高敏感正文只能保存为经授权的 artifact 引用。

#### Phase 1 MemoryRecord 序列化子集（代码已实现；运行时使用未完成）

本节定义 v1 数据结构及局部校验；代码入口为 `src/memory_record.rs`，测试为
`tests/memory_record_contracts.rs`。这些类型不表示当前仓库已完成记忆发布或使用闭环。
Phase 1 的 `MemoryRecord` 只接受
`scope=project`，并要求 `project_id`。字段不隐含访问授权；读取仍须由宿主从授权项目日志重建记录，
执行当前 PolicyGate、生命周期、来源和适用性检查。单条记录的 lifecycle 值只是投影输入，不是状态证明。
其它 scope 在该版本拒绝，不能把 global 或 cross-project 记录投影成项目记录。
`source_project_id` 和 `target_project_id` 若提供，必须与 `project_id` 相同；跨项目关系由单独的
`CrossProjectLink` 表达，不通过 project-scoped memory 隐式携带。

`content_ref` 使用带判别标签的两种表示：

```json
{"kind":"redacted_summary","value":"已脱敏的项目经验摘要"}
{"kind":"artifact","artifact_ref":"调用方提供的不透明引用"}
```

第一种仅允许经过现有 Redactor 的有界摘要；第二种只保留不透明引用，不在本对象解析或读取 artifact。
记录的 `content_digest` 使用仓库既有 `sha256:<64 hex>` 格式。摘要形式计算 Redactor 输出的精确 UTF-8 字节；
artifact 形式保存 artifact 原始字节摘要，由受控宿主 resolver 验证授权、所属 project、数据分类及摘要。
schema 只验证摘要格式，并对摘要形式重算；它不读取 artifact，也不证明其来源或授权。

`provenance` 固定包含非空 `producer`、`source_kind`、UTC `observed_at` 和
`validation_event_id`。
`source_kind` 为 `tool_failure`、`verification_result`、`user_confirmation` 或
`repository_evidence`。`source_event_refs[]` 每项为 `{event_id, relation}`；
`source_artifact_refs[]` 每项为 `{artifact_ref, relation, repository_binding?}`。`relation` 为
`origin`、`support` 或 `counterevidence`。必须引用至少一个来源事件。同项目验证通过事件以
`validation_event_id` 单独标识，并必须作为 `support` 来源事件之一。宿主必须在同一授权项目快照中
唯一解析事件、核对项目身份、事件类型、事件顺序和验证结果；数据类型校验本身不解析事件或证明来源真实性。
当 `source_kind=repository_evidence` 时，至少一个 artifact 引用必须提供 repository binding；binding
要求完整 40 或 64 位十六进制 commit、非空仓库引用、相对路径和 `sha256` 内容摘要。相对路径拒绝绝对路径、
反斜杠及空、`.`、`..` 路径段。此格式校验不证明 commit 存在或 artifact 内容与仓库相符。

`applicability` 固定包含 project scope、`environment_independent`、可选仓库绑定和环境指纹列表。
环境指纹列表为空时 `environment_independent=true`；非空时必须为 false。仓库绑定同时提供不透明
`repository_ref` 与不透明 `revision_ref`；环境指纹包含 `kind`（`tool_version` 或
`configuration`）、不透明 `subject_ref` 与调用方给出的非空 `fingerprint`。空指纹列表明确表示
来源方声明该经验不依赖额外工具/配置指纹；只有绑定的通过验证事件也明确声明环境独立时才接受该声明。
非空列表中的每项均为适用必需条件。消费端须按当前仓库、工具和配置重新核对适用性。
`validated_at` 必须等于验证事件时间；`fresh_until` 为 UTC 时间且必须晚于 `validated_at`。

Phase 1 `visibility` 仅允许 `project_only`，表示不得跨 project 返回；它不表示项目成员身份、
数据读取权限或 PolicyGate 许可。检索仍需另行授权。

版本 1 的 `lifecycle_state` 只允许 `accepted`、`active`、`stale`、`superseded`、
`expired`、`revoked`、`archived`。宿主必须以当前日志位置重建状态；较新撤销、过期、替代或归档事件
优先于记录快照。`active` 只表示可进入进一步过滤，仍须重新核验来源、验证事件、`fresh_until`、
`expires_at`、project 和环境指纹。accepted 只证明曾通过显式审核，不等于当前有效或获准使用。

### 项目版本 1 的显式激活（91456b9）

1. 可信宿主独立验证通过后调用 `MemoryStore::record_project_validation`。候选最后一个来源 ID
   指向本次新建的验证事件，其余来源必须已经存在于同项目。接口记录验证结果，不代替验证器。
   `memory_validation` 绑定候选完整指纹、脱敏摘要的 SHA-256、适用范围及 UTC 时效。
2. 宿主记录审核，按原发布接口申请及消费一次性审批。带验证信息的审核和 v2 审批能力
   共同绑定序列化来源事件；v2 指审批绑定格式，不是记忆对象版本。撤销先于发布时拒绝消费。
3. `activate_project_memory` 重新核验发布证据后追加一次 `memory_activated`。
   旧的无验证证明记录仍可重建历史，不能自动激活。候选正文及原生命周期均不改写。
4. `retrieve_project_memory` 由当前 Loop 的策略授权。返回 `ProjectMemoryHit`，只含 ID、版本、
   内容哈希、验证事件 ID 及时间边界，不含摘要文本。过期、撤销、替代、归档或环境不符返回空；
   证据损坏返回错误。查询与实际采用分开计量。没有自动注入或运行时采用。

事件、候选、审批三库各自小于 16 MiB、单行含换行最多 1 MiB、最多 10,000 条。
按已确认水位和固定文件描述符检查历史，使用前复核路径和元数据；查询为最多四条审计记录保守预留空间。
要求可信宿主串行协调写入。该检查不提供跨库原子提交、对抗同权限篡改或重启后证明完整历史的保证。
当前按次扫描，未实现分段索引、自动轮转、再验证发布新版或效果归因。

### 项目版本链 v2+（2026-12-29 首个可用切片）

逻辑身份 `(project_id, memory_id)` 保持不变，v1 事件 ID/schema/重建路径兼容。v2+ 必须有独立的
candidate、review、policy、一次性 approval request/consume 和 publication：

- 发布意图/发布/激活事件 ID 分别为
  `{memory_id}:v{version}:memory_promotion_requested`、`{memory_id}:v{version}:memory_promoted`、
  `{memory_id}:v{version}:memory_activated`；v1 保持 `{memory_id}:memory_promotion_requested`、
  `{memory_id}:memory_promoted`、`{memory_id}:memory_activated`。
- v2+ publication payload 固定 `memory_id/object_version/parent_object_version/
  parent_publication_event_id/parent_activation_event_id/promotion_id/candidate_id/candidate_fingerprint/
  review/policy/approval` 等字段；v2+ 审批能力摘要绑定精确版本、父 publication/activation 引用、
  候选指纹、review 序号与 validation evidence digest，旧审批不可复用。
- v2+ 版本号必须为当前唯一 active 父版本 + 1；父版本须为当前 active 且不存在针对父版本的显式
  `memory_revoked`/`memory_expired`/`memory_superseded` 等失效事件（父 freshness/expires_at/环境变化
  阻止父版本默认使用，但不自动阻止持有独立验证的新版本延续）。缺失、跳号、
  回退、分叉、同版本异内容、错误父版本、跨项目、重复事件和审批复用均 fail-closed。
- 激活追加单条完整 `memory_activated` 事件，payload 同时包含
  `parent_object_version/parent_publication_event_id/parent_activation_event_id/
  supersedes_object_version/publication_event_id/publication_sequence/content_digest/
  candidate_fingerprint/lifecycle_state=active`；既有更高版本激活将旧版本视为 superseded。
- `reconstruct_project_memory_version(memory_id, object_version, ...)` 显式历史重建；v2+ 递归保留
  父接受记录并校验 `parent_activation` 的 canonical 事件类型与全部 payload，同时要求父激活早于子
  policy/intent 边界（不只是子 publication）。父 publication 也必须通过 `memory_promoted` 类型、
  project/aggregate/payload 字段、确定性 ID 和父 candidate/review/policy 链重建的预期事件校验；
  prepare 校验该链，promote 在消费子审批前额外完整重建父 approval 链。默认 `active_record`（检索/
  采用）只选择最高 active
  版本，不向旧版本回退；历史 v1 adoption/effect 事件仍按原版本回链，默认检索/采用使用当前 active
  版本。
- 父来源撤销按操作边界判定：早于子 publication 阻断 v2 历史重建；晚于子 publication 不重写历史；
  prepare/promotion 及 activation 在当前操作前观察到父来源撤销时均阻断（包括 publication 后、
  activation 前的撤销）。父显式失效事件（`memory_revoked`/`memory_expired`/`memory_superseded`/
  `memory_archived`/`memory_stale`/`memory_rejected`）同样早于子 publication 阻断历史重建、早于子
  activation 阻断当前 active 检索/状态验证，晚于边界不重写历史；prepare/promotion/activation 在操作
  前观察到父失效即阻断。历史 v2+ 重建对目标 candidate 来源使用 publication 边界：早于 publication
  的目标来源撤销阻断，晚于 publication 保持历史；activation 另行检查当前操作前目标来源撤销。
  父 freshness/expires_at/环境变化阻断父版本默认使用但不自动使父激活历史失效，独立验证的新版本仍可
  继续；显式父 revoke/expire/superseded 事件阻断。
- v1 的 `reconstruct_project_memory` 保留 v1 历史接受语义；v1 显式 revoke/expire 事件 ID/payload
  保持原语义。`revoke_project_memory` / `expire_project_memory` 现在按 `current_active_version`
  解析并作用于当前 active 版本：v2 追加 `{memory_id}:v{version}:memory_revoked` /
  `{memory_id}:v{version}:memory_expired`，payload 的 `object_version` 为实际版本；v2 active 仍由
  active_record 检查 freshness/expires_at、环境指纹和来源撤销。历史 v2 重建仍可回放接受记录，重复
  失效或非当前版本边界 fail-closed；未实现自动来源发现、compared/baseline effect、跨项目共享或后台进化。

### MemoryCandidate

运行时从事件、验证结果、失败或用户确认中提取的候选，不等同于已接受 memory。

```text
MemoryCandidate {
  candidate_id
  source_event_ids[]
  source_memory_ids[]
  proposed_scope
  proposed_memory_type
  claim_summary
  evidence_refs[]
  negative_evidence_refs[]
  confidence
  dedup_key
  conflict_set[]
  proposed_retention
  validation_plan
  candidate_state       # new | reviewing | rejected | accepted | superseded
  proposer
  created_at
}
```

### MemoryPromotion

把 candidate 提升为某个 scope 的 `MemoryRecord` 的审计记录。

```text
MemoryPromotion {
  schema_version
  promotion_id
  candidate_id
  from_scope
  to_scope
  decision               # accept | reject | defer | supersede
  decision_basis
  validation_refs[]
  approver_ref?
  policy_decision_ref
  rollback_ref?
  target_memory_id?
  created_at
}
```

Phase 1 的 `MemoryPromotion` 是 `schema_version=1` 的已实现类型；局部校验不证明候选身份或来源，且它不是当前的
`memory_promotion_requested`/`memory_promoted` 事件，也不是 `record_memory_promotion_decision`
已经写入的决策载荷。现有入口不会持久化所有下列字段，不得把决策记录当作生成目标 MemoryRecord 的证明。
`decision` 使用
`accept | reject | defer | supersede`，`from_scope` 使用现有的 project/goal/task scope 枚举，
`to_scope` 仅允许 project。ID、策略/审核/审批/回滚及验证引用均为非空不透明标识，
不规定 URI 语法。`decision_basis` 是经过 Redactor 的有界摘要。accept 必须带验证引用及
`target_memory_id`；但该 typed 对象仍不替代真实的候选指纹、审核、策略、一次性审批、来源事件顺序和
持久化核验，也不自动产生可检索 MemoryRecord。`record_memory_promotion_decision` 现在只接受
`to_scope=project`，并要求 `policy_decision_ref` 唯一指向当前 project/goal/task_run/loop 中工具为
`promote_project_memory` 的真实 `policy_decision` 事件；accept/supersede 还要求该决策为
`allow` 或 `require_human_approval`，reject/defer 仅要求该真实同作用域事件存在。这些门禁只收紧
决策审计，仍不消费审批、不校验
validation_refs 的事件存在性、不产生目标 MemoryRecord。typed decision 与项目发布 API 仍须独立
验证完整审批和持久化。

### 显式失效生产者（host-only）

`MemoryStore::revoke_project_memory` 与 `MemoryStore::expire_project_memory` 是 2026-12-28
加入的显式宿主入口：接收原始 goal、项目 EventLog、审批日志路径和可信 UTC `as_of`。两者都
要求同项目已激活、未被撤销/过期/替代的记录，并核对 activation 事件、`as_of` 不早于发布与
activation；expire 还要求记录有 `expires_at` 且 `as_of >= expires_at`，revoke 拒绝在 `as_of`
时已到达 `expires_at` 的记录（`fresh_until` 产生的 stale 不阻止显式撤销）。成功时追加既有
`memory_revoked` 或 `memory_expired` 事件，payload 仅 `{memory_id, object_version:1}`，绑定
项目并以 activation 为 causation；`occurred_at` 取可信 `as_of`，`recorded_at` 保留实际写入
时间。不消费审批、不写正文、不新增版本，也不产生采用或效果事件。
读取仍只读，不因时间经过自动追加过期事件；失效后检索隐藏该记忆，但接受历史仍可由
`reconstruct_project_memory` 回放。重复、未激活、错误项目/目标和过期边界前调用 fail-closed。

### 来源撤销生产者（host-only）

`MemoryStore::revoke_project_memory_source(project_id, source_event_id, log, as_of)` 是
2026-12-28 加入的显式宿主入口。它只读取已封存项目事件日志并追加一条 metadata-only
`memory_source_revoked`：事件项目绑定 `project_id`，`aggregate_type=memory_source`、
`aggregate_id`/`payload.source_event_id`/`causation_id` 均为源事件 ID，`occurred_at` 取可信
`as_of`、`recorded_at` 保留实际写入时间；不消费审批、不修改记忆文件、不授予采用或执行权限。
源事件必须在本项目日志中唯一存在、不是 `verification_revoked`/`memory_source_revoked`，且
`as_of` 不早于源事件时间；缺失、跨项目、过早、已有匹配撤销或重复调用均 fail-closed/Replay。
既有记忆和 wiki 消费端会在后续读取时把引用该源的证据视为 `source_revoked`，隐藏活动版本但
保留可重建历史。该入口是显式宿主撤销，不检测来源内容变化、不自动触发 revalidation，也不
替代新版本发布或删除流程。

### CrossProjectLink

```text
CrossProjectLink {
  link_id
  source_project_id
  target_project_id
  relation_type           # dependency | shared_component | shared_incident | compatibility | evolution_proposal
  summary_ref
  evidence_refs[]
  visibility
  policy_ref
  lifecycle_state
  created_at
  updated_at
}
```

## 三、生命周期

```text
observed
  -> candidate
  -> reviewing
  -> accepted
  -> active
  -> stale | superseded | expired | revoked | archived
```

- `observed`：事件或验证中出现的事实，仍在 EventLog；
- `candidate`：抽取出的可复用主张，未获得记忆语义；
- `reviewing`：正在去重、冲突分析或验证；
- `accepted`：通过 scope 对应的 promotion gate；
- `active`：允许检索，但仍受 policy 和 applicability 过滤；
- `stale`：证据过期或环境变化，禁止高风险自动使用；
- `superseded`：被新版本替代，保留链路；
- `expired`：超过 retention，按删除/归档规则处理；
- `revoked`：因错误、泄露或策略变化主动撤销；
- `archived`：移入冷归档，仍可通过审计路径恢复，不进入默认 context。

任何状态变更都产生事件；不能直接覆盖历史记录。删除敏感内容时，保留最小化的删除/撤销审计事件，不保留被删除 secret 原文。

## 四、检索与可见性

检索顺序必须先执行权限和范围过滤，再进行相似度召回：

```text
query intent
  -> PolicyGate / visibility filter
  -> project / portfolio / goal / task scope filter
  -> lifecycle and time filter
  -> deterministic metadata query
  -> optional keyword/vector/graph retrieval
  -> provenance and confidence check
  -> conflict resolution
  -> context budget selection
```

- 向量索引、关键词索引和图索引都是派生索引，不是事实源；
- 高风险任务必须先满足确定性 metadata 查询和 evidence 要求，不能只凭向量相似度；
- 召回结果必须携带 `memory_id`、来源、scope、confidence、版本和状态；
- `scope=global` 不意味着对所有项目自动可见，仍需 visibility 与 policy filter；
- 冲突记录必须并列返回或阻断自动使用，不能静默选择一个。

## 五、RAG 与 Wiki 派生视图

RAG 负责检索证据，Wiki 负责把多个 `EvidencePack` 编译成可导航、可版本化的知识视图。Wiki 不是事实源，也不能绕过 `EventLog`、`PolicyGate`、source artifact 或 secret redaction。

- Wiki 页面必须带 `source_refs`、`evidence_pack_ids`、confidence、适用范围、版本和 freshness/expiry；
- Wiki 命中后仍要检查来源状态，过期或低置信度页面只能作为导航；
- 新证据生成新 `WikiRevision` 或 `WikiPageCandidate`，不能静默覆盖旧页面；
- project Wiki 默认 project-scoped；global/cross-project Wiki 必须经过对应 promotion gate；
- 低风险项目页可以自动发布，高风险页面、policy/skill/routing 依据和跨项目关系只生成 candidate 或要求审批；
- Wiki 是 `MemoryRecord` 的可读投影，不等于 memory、event 或 source corpus。

### 显式页面撤销生产者（host-only，2026-12-28）

`wiki::revoke_project_wiki_page(publication, log, as_of)` 是可信宿主入口：调用者提供完整的
项目 `WikiPublication`，实现要求 `lifecycle_state=Published` 并校验 page/revision/packs
一致性、project scope 和 `as_of >= page.updated_at`，随后在有界、与 writer 锁文件身份绑定的
项目日志快照上追加 metadata-only `wiki_page_revoked`。事件绑定 `project_id`、
`aggregate_type=wiki_page`、`aggregate_id=wiki_page_id`，payload 仅含 page/revision/
object_version/reason；事件 ID 以 project+page 派生（按项目隔离），重复撤销同一项目/页面
（页面级，不按 revision 区分）返回既有序列而不追加。它不读取或写入受信发布目录、不消费审批、不修改页面或修订
文件、不发布 revision、不执行默认 wiki-first 检索或自动 revalidation；仅使现有查询在下一次
读取时把该页视为 `page_revoked` 并记录 stale 审计。host 仍负责提供经过授权的发布快照；
该 API 只记录宿主声明，不证明页面或修订存在于权威发布存储。

### 受信发布快照存储与只读 host 适配（2026-12-29）

`wiki::WikiPublicationStore` 是 host-owned 的 append-only JSONL 发布快照存储：`open`、`append`、
`read_all`、`current_publications`。它只接受 `MemoryRecordScope::Project`、
`WikiLifecycle::Published`、`publish_decision=Published` 的完整宿主快照，并用现有
`WikiPage::validate` 校验 page/revision/packs；同一项目/页面首条必须是 `object_version=1` 且
`parent_revision_id=None`，后续必须 `object_version=previous+1` 且
`parent_revision_id=previous.revision_id`。重复 revision、重复 object_version、缺失或乱序 revision
链、覆盖旧快照、畸形/未知字段记录和不安全文件均 fail-closed。存储使用 pinned parent、owner-only/
单链接校验和锁，读写失败返回专用 `WikiStoreError`，不把部分或损坏记录当作成功。
`read_all` 返回完整历史，`current_publications` 每个页面只返回最新快照。每条记录必须以换行结束：
`read_all`/`append` 对非空且末字节不是 `\n` 的 store（包括只有未终止空白尾部的文件）以及空行/
仅空白行（首行、记录间、末尾换行后的空白行）或前后缀损坏的 JSON 一律 fail-closed；append 在读取/
历史校验失败前不写数据。`open` 只做叶路径预检查
和必要的父目录创建，不获取锁或校验已有历史；`append`/读取才获取锁、校验 pinned parent、owner-only
单链接文件和历史。当前实现要求 `revision_id` 在整个 store 全局唯一（强于仅按 page 唯一；如果合同后续
明确为 per-page，应另行调整）。append 不是事务性日志：若宿主写入/同步在物理层失败，可能留下损坏尾部，
后续读取按 `InvalidJson`/`RevisionConflict`/`UnterminatedRecord` fail-closed 拒绝，不自动截断或修复。

`WikiPublicationStoreHost` 在构造时加载一次 store current publications 快照，之后追加不会自动可见；
其父目录必须是可信私有（owner-only）host 目录。它只把该快照提供给既有 `query_project_wiki`；
`authorized_scope`、`now_utc`、`source` 仍委托给单独提供的可信 authority host。store 不授予授权、
不认证来源、不判断 freshness；现有 query 的过期/低置信度导航、来源 changed/revoked/unavailable 和
`wiki_page_revalidated`/`wiki_page_staled` 审计语义保持。该切片不自动发布、不生成 revision、不消费
发布审批，也不写入 `wiki_revision_generated`/`wiki_revision_published`/`wiki_revision_rejected`
等 EventLog 发布审计；默认 wiki-first、低风险项目页自动发布和完整 publication 生命周期仍未完成。

### 显式公开修订审计（2026-12-29）

`wiki::record_project_wiki_revision_published(publication, store, log, as_of)` 是 host-only
显式审计入口：验证 publication 为 Project Published/Published 且通过 `WikiPage::validate`，
要求 `store.current_publications()` 中该 project/page 的当前快照与传入 publication 完全相等
（拒绝缺失、旧版本、不同内容、领先或歧义快照），拒绝 `as_of` 早于 `page.updated_at`，然后按
`revoke_project_wiki_page` 相同的 scoped-writer/capacity/snapshot 模式追加一条 metadata-only
`wiki_revision_published` EventLog 事件。事件 ID 为 project/page/revision 的确定性 hash；payload
只含 project/page/revision/object_version/parent revision/evidence_pack_ids/source_refs，不含
page/claim/source 正文。精确重放必须与 canonical expected envelope 的所有确定性字段一致（仅忽略
`sequence_no`、`recorded_at` 及合法 `occurred_at`）；既有事件的 `occurred_at` 必须为合法 UTC 且不早于
`page.updated_at`。若既有事件带有额外 portfolio/goal/task/task_run/attempt/loop/step/causation 或
producer/redaction/schema/aggregate/correlation/payload 差异，或时间早于页面更新时间，均按冲突
fail-closed。重放返回既有序列且不追加；重复/冲突事件、日志快照竞态和写入不确定性 fail-closed。
该入口不修改 store、不生成 revision、不发布 candidate、不消费审批、不建立默认 wiki-first 或低风险
自动发布；store append 与 EventLog audit 是独立操作，宿主应先使 store 成为当前快照再调用审计，
审计失败可安全重试，不承诺跨 store 原子事务。

### 从 source-readback candidate 生成 Draft/Pending WikiRevision（2026-12-29）

`wiki::generate_project_wiki_revision(candidate, log, as_of)` 是 host-only 草稿生成入口：
要求日志中存在唯一且完全匹配的 `wiki_page_candidate_created` 事件（同一 project/candidate，
payload 与 canonical candidate 完全相等）；candidate 必须为 Project 范围，且只支持当前
source-readback marker：`candidate_state="new"`、`validation_plan="source_readback_v1"`、
`freshness_status="verified_at_creation"`、`risk_class="high"`、合法 Wiki `candidate_id`，以及
单个有效 `EvidencePack` 及其 claims/source refs。candidate event 的 `occurred_at` 必须合法且
`candidate.created_at <= occurred_at <= as_of`；`as_of` 还必须不早于 `candidate.created_at`。
依赖来源存在 `verification_revoked`/`memory_source_revoked` 引用时 fail-closed。生成结果使用确定性
page/revision ID，创建 `object_version=1`、`parent_revision_id=None` 的 Draft 页面与 Pending
revision，复制 claims/evidence pack IDs/digests/source refs，使用固定
`generated_by="steerbox-host-wiki-generator"`、`generator_prompt_version="source-readback-v1"`，
并通过 `WikiPage::validate`。随后以 scoped-writer/capacity/snapshot 模式追加 metadata-only
`wiki_revision_generated` 事件：确定性 project/candidate/revision event ID；payload 只含
candidate/project/page/revision IDs、object_version、parent、evidence pack IDs、source refs 与
risk class；不含 title/claim/excerpt/body。精确重放返回既有 Draft/sequence；既有事件的
`occurred_at` 必须合法且不早于 candidate.created_at/candidate event，且其 `sequence_no` 必须严格
大于 candidate event 的 `sequence_no`；canonical envelope 的全部其他确定性字段必须一致，冲突/
重复/事件顺序错误 fail-closed。该入口不写 `WikiPublicationStore`、不写 `wiki_revision_published`、
不消费审批、不建立默认 wiki-first 或低风险自动发布、不发布 candidate。candidate marker 字段是
可信宿主提供的候选元数据声明，不是授权、审批或来源真实性证明；该生成切片本身不产生
`wiki_revision_rejected`；后续拒绝审计切片已补（见下节），多 pack/RAG 生成、来源自动检测、
发布审批、完整 published/rejected 生命周期和默认/自动发布仍未实现。

### 显式草稿拒绝审计（2026-12-29）

`wiki::record_project_wiki_revision_rejected(publication, reason_code, log, as_of)` 是 host-only
拒绝审计入口：输入须为已生成、`Draft` 且 verification/publish 均为 `Pending` 的 v1
`WikiPublication`（`parent_revision_id=None`），并通过 `WikiPage::validate`；`reason_code` 只接受
关闭集合 `conflict`、`insufficient_evidence`、`source_revoked`、`stale`、`verification_failed`、
`policy_rejected`、`superseded`、`manual_rejection`。日志中必须存在唯一、canonical、payload 完全
匹配的 `wiki_revision_generated` 事件（同一 project/page/revision/candidate/object_version/parent）；
同时必须存在该 project/candidate ID 唯一、payload 精确匹配的 `wiki_page_candidate_created` 事件，
`generated.causation_id` 等于该 candidate event ID，candidate 序号早于 generated 且其
`candidate.created_at <= occurred_at <= generated.occurred_at`。candidate payload 必须能按
source-readback marker 解析并通过候选输入校验；以生成事件时间重建完整 Draft/Pending publication
（title/topic_key/claims/content_ref/生成器标签/evidence pack 内容与 fingerprint/evidence_pack_ids/
source_refs/page/revision ID、version、parent、lifecycle/scope/confidence/时间戳及
verification/publish 状态全部字段），传入 publication 必须与重建结果完全相等。缺失、篡改、重复、
payload 不匹配的 candidate/generated 事件或任一 publication 字段篡改均拒绝。`as_of` 必须不早于
生成事件时间；追加的 `wiki_revision_rejected` 事件须位于生成事件之后。拒绝事件使用确定性
project/candidate/page/revision ID，payload 只含 candidate/page/revision、object_version、parent、
evidence_pack_ids、source_refs 与 reason_code，不含 page/claim/source 正文；精确重放须匹配 canonical
envelope、既有拒绝事件 `occurred_at` 合法不早于生成事件、其 `sequence_no` 严格大于生成事件，
冲突/重复拒绝事件 fail-closed。该入口不写 `WikiPublicationStore`、不写 `wiki_revision_published`、
不消费审批、不自动发布、不建立默认 wiki-first 或授权读取/来源；发布审批、发布/rejected 完整
生命周期、低风险自动发布、多 pack/策略驱动生成和 candidate 发布仍未开放。

### 显式一次审批 Wiki 发布（2026-12-29）

`wiki::project_wiki_publish_capability(publication) -> Result<String, WikiError>` 对通过
`WikiPage::validate` 的完整 publication 做确定性 sha256 绑定，包含 canonical page/revision/packs
及 source/evidence 内容（格式 `wiki-publish-v1:sha256:<hex>`）。
`wiki::publish_project_wiki_revision(publication, approval_path, approval_request_id, store, log, as_of)`
是 host-only 发布入口：先复用拒绝路径的完整校验，要求输入是 exact generated Draft/Pending v1
publication（唯一 payload 匹配 candidate/generation event、causation/顺序/时间及重建完整 Draft 全部字段
一致），并要求 `as_of` 不早于生成事件时间。随后只读 `ApprovalStore::inspect`，要求请求 ID 恰好一条
记录：project 匹配、`tool_id="publish_project_wiki_revision"`、capability 等于
`project_wiki_publish_capability`、`status=Consumed`、`scope=Once`、`resolved_at` 存在且满足
`created_at <= resolved_at <= as_of < expires_at`；不再次消费审批。然后构造
Published/Passed/Published 的 v1 快照（`page.updated_at=as_of`，保留 revision 内容/created_at），
`WikiPage::validate` 通过后、任何 store append 之前，先以该 published 快照和 `as_of` preflight sealed
EventLog 与现有 `wiki_revision_published` audit：要求日志 sealed/snapshot 一致，使用确定性
project/page/revision event ID；拒绝已有 audit 冲突、重复 audit、event-id 碰撞、unsealed/unsnapshot
日志或 changed publication；既有 published audit 的 `sequence_no` 必须严格大于生成事件
`wiki_revision_generated` 的 `sequence_no`（preflight 使用校验返回的 generated sequence），preflight
失败不得改变 store。随后处理 store：无当前快照则 append；
当前快照等于发布快照则跳过 append；存在且不同则拒绝。最后调用既有
`record_project_wiki_revision_published` 写/重放 `wiki_revision_published` 审计。该入口不启用低风险
自动发布、默认 wiki-first、多 EvidencePack/策略驱动生成、发布策略门禁（若有）、发布 candidate
工作流或政策/授权授予。store append 与 EventLog audit 非原子；partial retry 必须使用完全相同的
`as_of`：store-only/audit-only 重试在 `as_of` 任一方向变化时均在 store 变更前拒绝；匹配同一
`as_of` 的 audit-only 状态可先 append store 再 replay audit；空 store + 冲突 audit 事件或 unsealed
log 的 preflight 失败保持 store 字节不变。store 已写/audit 失败可安全重试跳过 append；store 冲突
在 audit 前拒绝；重试不会再次消费审批。

## 六、Promotion Gate

### Run -> Project

需要：项目范围证据、可复现验证、适用条件、来源 event/artifact、无 secret、冲突处理和项目 policy 许可。

### Project -> Global

需要：至少一个明确复现证据，必要时跨任务/跨 fixture 回归，负面证据记录，兼容性检查，global policy 审批和可回滚版本。

### Project -> Cross-Project Relation

需要：两个项目的显式授权、关系证据、最小化摘要和双方 policy gate；不得通过 relation link 传播原始内容访问权。

### Global -> Runtime Policy / Skill / Routing

需要：独立 proposal、验证数据集、风险评估、人工审批、版本化、灰度范围和 rollback；candidate 或 accepted memory 不能直接改写这些对象。

## 七、Phase 1 规定

Phase 1 的设计范围：

- durable EventLog、StateStore、TraceStore 和 checkpoint metadata；
- `WorkingMemory` 的本地持久化与 run 级检索；
- 项目范围的 `MemoryCandidate`；
- `MemoryRecord` 的最小 metadata 和 provenance；
- 按 `project_id`、`goal_id`、`task_id` 的确定性检索；
- `ToolUseErrorEvent -> LessonCandidate -> verified local recipe` 的候选链；
- memory 写入、检索和 promotion 的 PolicyGate 事件。
- 低风险项目范围的 `WikiPageCandidate`、`EvidencePack` 和 source citation。

Phase 1 不实现：

- 向量数据库、图数据库或自动 embedding pipeline；
- global memory 自动 promotion；
- 跨项目隐式共享或跨项目 workspace 访问；
- 自动修改全局 policy、skill、prompt 或 model routing；
- 完整后台 dream learning、在线自改 harness 或无审批长期自进化。
- Wiki 替代 EventLog/source corpus、无证据自动入 Wiki、global/cross-project 自动发布。

### 现有基线与新增契约

`c6e1f3e` 的 `MemoryCandidate` 保存候选 provenance、来源事件引用、confidence 和 lifecycle state。来源校验对调用方提供的事件检查唯一性与适用的 project/goal/task 身份。候选指纹绑定完整序列化快照，供审核和显式发布使用。`MemoryStore::reconstruct_project_memory` 重建历史接受证据。controller 的 `memory_retrieval_used` 保存 `usage=returned_metadata_only`。基线见 [候选领域对象](../src/memory.rs)、[发布重建](../src/memory_store/reconstruction.rs)、[检索入口](../src/loop_controller.rs) 和 [Phase 1 验证计划](PHASE_1_VALIDATION_PLAN.md) 的 V21/V24。

以下字段、事件和场景是待实施设计。Phase 1 的采用与效果观察限于同一项目内已经显式接受并通过当次使用门禁的经验版本。候选仍可通过既有范围查询供审阅。

### 来源、版本与时效

| 对象或字段 | Phase 1 写入与校验规则 |
| --- | --- |
| `provenance`、`source_event_refs[]`、`source_artifact_refs[]` | 记录 `producer`、`source_kind`、`observed_at`、`validation_event_id`。`source_kind` 区分工具失败、验证结果、用户确认与仓库证据。至少有一个同项目来源事件；验证事件必须以 support 角色引用。仓库证据由同项目事件引用受控 artifact，绑定仓库标识、完整 commit、相对路径和脱敏内容摘要的 hash。每条引用标注 `origin`、`support` 或 `counterevidence`，可附多条。失败事件或用户确认可触发候选，发布还需独立验证证据。 |
| 来源与发布回链 | 宿主在授权项目快照内解析引用，校验唯一性、project/goal/task 约束和事件类型。证据必须先于引用它的审核或发布事件。缺失、越界、重复歧义或已撤销的必需证据阻断发布与采用，留下固定原因码。仅记录受控引用、脱敏摘要与其 hash。 |
| `schema_version`、`memory_id`、`object_version`、`content_digest` | `schema_version` 解释数据格式，未知格式返回 `unsupported_schema`。`memory_id` 标识逻辑记录，`object_version` 从 1 递增。发布绑定候选 ID、候选现有指纹、审核和接受事件引用。内容、证据、适用条件或时效更新时追加新版本，同时写入被替代的 `(memory_id, object_version)`。同一版本的证据和内容不可覆盖。`supersedes_memory_id` 用于跨记录替代。`content_digest` 包含算法标识，校验脱敏后内容的精确字节。历史记录仍按原版本回放。 |
| `applicability`、`validated_at`、`fresh_until`、`expires_at?` | `applicability` 声明作用范围，以及验证实际依赖的仓库 revision、工具版本或配置指纹。`validated_at` 来自通过验收的验证事件。`fresh_until` 由该次验证和版本化时效策略确定，须晚于 `validated_at`。`expires_at` 是可选的保留截止时间，存在时不得早于 `fresh_until`。缺少验证、时效或必需环境指纹的旧记录仅供审阅。 |

宿主记录 UTC `as_of` 与可信项目日志位置，以同一快照判断状态。`as_of >= expires_at` 时进入 `expired`。到达 `fresh_until` 或必需环境指纹不匹配时视为 `stale`，阻断运行时采用。撤销、替代或归档也阻断采用。提交采用前重新检查当前策略、状态和环境，覆盖检索后发生的失效。重新验证通过后发布新版本并追加状态事件。读取、命中或采用本身不会刷新时效。

### 检索、采用与效果归因

| 阶段 | 最小证据与状态 |
| --- | --- |
| 候选检索 | 保留 `memory_retrieval_requested/filtered/used`。新增记录用 `retrieval_id` 将同一查询的请求、过滤与返回关联，保存查询 scope、`as_of`、策略引用、固定过滤原因码及允许返回的候选 ID/指纹或记忆版本引用。拒绝项仅保留授权范围内的原因及计数。成功空集与检索错误分别记为 `empty` 和 `error`。原有 `returned_metadata_only` 保持历史语义。 |
| 实际采用 | 新增 `memory_adopted`。由宿主在实际消费点记录 `adoption_id`、`retrieval_id`、`memory_id`、`object_version`、`content_digest`、`policy_decision_ref` 和 `consumer_event_ref`。事件沿用 `EventEnvelope` 的项目与运行身份，绑定 `loop_run_id`，以及存在时的 `task_run_id`、`attempt_id`、`step_id`。`consumer_kind` 为 `model_input` 或 `local_recipe`，分别引用已提交的脱敏模型请求记录和实际应用 recipe 的执行记录。上下文候选入选或 recipe 建议均停留在检索阶段。消费记录缺失、作用域不符或写审计失败时，采用状态为待核对，统计不计为已采用，也不得为补记而重发消费动作。 |
| 效果观察 | 新增 `memory_effect_evaluated`。记录 `evaluation_id`、参与的 `adoption_ids[]`、`outcome_event_refs[]`、版本化 `metric_spec_ref`、`baseline_ref?`、`attribution_scope`、`status` 与 `reason_code`。指标规约在评估前冻结，声明观测窗口、单位、方向和判定阈值。结果必须对应同一运行身份和窗口，并在采用之后产生。按项目记录，保留有利、无变化和有害结果。 |

2026-12-28 实现（`model_input` 采用）；2026-12-29 扩展（`local_recipe` 基线只读 recipe 采用）：
`ReadOnlyLoopController::record_project_memory_adoption` 由可信宿主在消费点调用。它先校验同一
loop/task/attempt 下完整的 `memory_retrieval_requested` → `filtered(hit)` →
`used(returned_metadata_only)` 链及其检索 policy allow；`consumer_event_ref` 精确指向之后提交的
消费事件；对 `adopt_project_memory` 记录新的 PolicyGate allow 决定，按当前环境重新核对 active
record 的 ID/版本/内容摘要与时效，才追加 metadata-only `memory_adopted`。事件 payload 包含契约
要求的 adoption/retrieval/memory/object_version/content_digest/policy_decision_ref/
consumer_event_ref/consumer_kind，并绑定项目、goal、task_run、loop 与当前 attempt（有则复制
consumer step）。采用幂等键绑定运行身份、消费事件与记忆版本：同键同内容（包括同一
adoption_id）重放返回既有序列且不追加；同键不同 adoption_id 或其他证据、同 adoption_id 不同
键均拒绝。

- `model_input`：`consumer_event_ref` 必须唯一指向之后提交的 `model_call_started` 请求记录，
  保留原有字段与顺序校验。
- `local_recipe`：`consumer_event_ref` 必须唯一指向同一 project/goal/task_run/loop/attempt 中、
  检索 `used` 之后提交的 `tool_call_completed` 事件。该事件 payload 的 `step_id`、
  `tool_call_id`、`tool_id`、`recipe_ref` 必须非空，`executed` 与 `output_redacted` 必须为
  `true`；若事件 envelope 已有 `step_id`，必须与 payload 相等。还要求：
  - 同一 scope/attempt 中在完成事件之前解析**最新**匹配的 `tool_call_requested`（payload 的
    `step_id`/`tool_id`/`recipe_ref` 与完成事件相等；同一 step/tool/recipe 可合法重复调用）；
    完成事件的 `tool_call_id` 必须等于 `tool_call_identity(loop_run, that_request.sequence,
    step_id, tool_id)`。若在解析出的 request 之后还有匹配 request 而 completion 仍绑定较早的
    identity，则拒绝，因此旧 request 可保留在历史中，但最新 request 必须与 completion 的
    identity 一致。
  - 同一 project/goal/task_run/loop 中、请求之前存在该 step/tool 的 `policy_decision`
    （`aggregate_type=policy`、`aggregate_id=tool_id`），且请求之前最新一条匹配决定必须为
    `allow`；同时控制器当前 Goal 的 `forbidden_tools` 必须不包含该工具，非空
    `allowed_tools` 必须包含该工具。
  - 控制器必须已附加 `ToolCallRecordStore`，且其中存在 status=`completed` 的记录，其
    project/goal/task_run/loop/step/tool/tool_call_id 全部精确匹配。未附加 store、缺少 completed
    记录、只有 started 记录或读取失败均 fail-closed。
  - 仅允许 `ToolRegistry::baseline()` 中 `SideEffectClass::None` 的基线只读 recipe，且 profile 的
    `recipe_ref` 必须与 payload 精确相等；工作区写入 recipe（`edit_markdown`、
    `restore_workspace_snapshot`）被排除，因为其写入/审批/验证证据链不同，当前也不产生
    `tool_call_completed` 记录。缺失/错字段、缺失或 identity 不匹配的最新请求、缺失/拒绝/晚于
    请求的 policy、最新 policy 为 block、错误 project/goal/aggregate 或 scope/attempt/loop、
    未注册或错配 recipe、当前 Goal 禁止或不允许该工具、检索前事件、失效 active record 与采用
    policy 拒绝均不追加 `memory_adopted`。
  - 校验通过后，若 consumer envelope 的 `step_id` 为 `None`（真实 producer 不设置该字段），
    `memory_adopted` 事件复制已验证 payload 的 `step_id`。

该 API 的信任边界是**可信宿主提交的 EventLog、控制器当前 Goal 与附加的 ToolCallRecordStore
的一致性校验**，不是独立执行证明：宿主仍可伪造彼此一致的日志与记录，API 不能证明工具实际执行、
不能证明本地 recipe 实际使用了记忆、不能注入 prompt、不授予权限，也不产生
`memory_effect_evaluated`。`model_input` 路径不要求 ToolCallRecordStore，保持原有行为。
`memory_effect_evaluated` 的历史采用校验现在同时接受 `model_input` 与 `local_recipe`；
`local_recipe` 历史采用复用 adoption recording 的严格 consumer/request identity/policy/Goal/
`ToolCallRecordStore` 校验，并核对 adoption 事件 step 与已验证 payload step 一致。效果仍只支持
observed-only/count；`compared`/baseline、已验证的自定义 recipe candidate/registry 与 recipe
promotion 仍未支持。`memory_adopted` 事件 schema 与 `consumer_kind` 取值不变。

2026-12-28 实现（仅观测子集；仅 count 指标；`compared` 尚未支持）：新增 host-only
`ReadOnlyLoopController::freeze_project_memory_metric_spec` 与
`record_project_memory_effect`。前者追加版本化事件 `memory_effect_metric_spec_frozen`，payload
包含 `metric_spec_id`、`metric_spec_version`、`metric_spec_digest`（绑定规约内容的 sha256）、
`unit`（固定 `count`）、`direction`（`higher_is_better`/`lower_is_better`）、`threshold`、
`window`（`anchor=latest_adoption`、`start_offset_seconds`、`end_offset_seconds`）、
`outcome_event_type`（固定 allowlist）与 `min_observations`；同一项目内
`(metric_spec_id, metric_spec_version)` 不可变，同内容重放返回既有序列，同版本异内容或跨运行
冲突拒绝。`metric_spec_ref` 为 `<metric_spec_id>@v<version>`，规约必须先于参与的每个
`memory_adopted` 事件。后者重新校验每个采用事件的检索链、consumer 与 adopt policy allow，
并在采用校验前对所有 in-scope `memory_adopted` 事件强制 `(consumer_event_ref, memory_id,
object_version)` 到唯一 `adoption_id` 的幂等键唯一性（重复键或重复 adoption_id 均拒绝）；
要求全部采用、规约、outcome 与评估属于同一项目/goal/task_run/loop_run/attempt；按最新采用
事件时间及声明窗口重新计算完整 outcome 集合，仅接受 allowlist 中已提交的事件类型，
`outcome_event_refs` 必须与完整集合一致。窗口未闭合、证据不完整或观测数低于
`min_observations` 时记 `status=inconclusive` 及固定 `reason_code`；完整证据按方向与阈值产出
`status=observed`、`observed_value` 和 favorable/neutral/harmful 分类。`attribution_scope` 由
采用数量派生为 `single_adoption` 或 `adoption_group`。幂等键绑定运行身份、采用集合、
`metric_spec_ref` 与 `baseline_ref`：同键同内容重放，同键异内容拒绝；同一项目内相同
`evaluation_id` 即使出现在另一 loop/task_run/attempt 也拒绝。`as_of` 是可信宿主提供的业务时间：
窗口是否闭合、outcome 截止和事件时间均按它判断，API 不读取真实墙钟，也不证明真实时间已经
过去；宿主必须在窗口实际闭合后才调用。提前评估产生的 `inconclusive/window_not_closed`（或
其他结果）会永久占用该幂等键，之后同一采用集合/规约/基线不能再产生新的 `observed` 事件；
需要后续重评时应发布新的规约版本或按合同另开新键。该切片拒绝非空 `baseline_ref` 及 `compared`
（固定 unsupported 错误），不写基线/采用值/差值，不支持任意单位、任意调用方指标值或 allowlist
外事件，不新增模型工具、不注入 prompt、不写记忆、不授予权限，也不追加检索/采用/策略事件。
2026-12-29 扩展：`local_recipe` 历史采用现在也可进入 observed-only effect，并复用严格 provenance
校验；`compared`/baseline、版本替代/再验证、Wiki 与完整效果归因仍未支持。

规约 digest 为 `sha256:` 前缀，规范化为以域行 `steerbox.memory.metric_spec.v1` 开头、按
`metric_spec_id`、`metric_spec_version`、`unit`、`direction`、`threshold`、
`window_anchor=latest_adoption`、`window_start_offset_seconds`、`window_end_offset_seconds`、
`outcome_event_type`、`min_observations` 顺序逐行 `key=value\n` 的字节串；解析时重算并要求
一致。闭集 outcome
事件类型为 `model_call_started`、`model_call_completed`、`model_call_failed`、
`tool_call_completed`、`tool_call_failed`、`model_action_verified`、`model_action_failed`、
`verification_completed`、`step_completed`、`step_failed`，且必须属于同一
project/goal/task_run/loop_run/attempt；未带完整运行身份的同类事件不计入完整集合。固定
`reason_code` 为 `observed`、`window_not_closed`、`outcome_evidence_incomplete`、
`insufficient_observations`；完整集合计数后会写入 observed_value（包括
`insufficient_observations`），只有 `observed` 同时携带 classification。

`status` 取 `observed`、`compared` 或 `inconclusive`。只有运行结果时记 `observed`，可报告验证结果、重试次数等实际观测值。`compared` 要求可回放的离线配对对照，绑定同一 fixture、初始状态、工具与策略版本、预算及确定性替身，仅改变被评估经验的采用条件。记录基线值、采用值和差值。多条经验共同变化时 `attribution_scope` 只能指向该组。证据缺失、窗口未闭合或对照同时改变其他条件时记 `inconclusive`，保留原因。对照结论限于该 fixture 条件。

重放按独立事件身份去重。采用幂等键绑定运行身份、消费事件与记忆版本。评估幂等键绑定采用集合、指标规约和对照引用。同键不同内容报冲突。统计分别计数返回、采用、观察和有效对照，按版本保留分母和未决数量。效果证据可用于后续人工复核，适用范围、时效和发布仍走原门禁。

### 离线验证场景

以下为待实现验收。使用临时项目日志、合成证据、固定时钟和确定性替身。以事件顺序、关联 ID、版本与计数为断言。

| 场景 | 输入与预期断言 |
| --- | --- |
| 来源与版本绑定 | 用同项目工具失败和后续独立验证建立候选，审核并发布 v1。分别替换来源为跨项目、缺失、重复 ID 或晚于审核的事件，发布失败且无接受事件。更换候选内容后复用旧审核也失败。重审发布 v2 后，旧采用仍回链到 v1，默认采用只可见有效 v2。 |
| 时效与竞态 | 固定时钟覆盖 `fresh_until` 前一刻、恰好到期及 `expires_at` 边界。另在成功检索后改变工具版本或追加撤销事件。断言时效状态、阻断原因和零采用事件。验证通过并发布新版本后才恢复可采用。 |
| 候选与消费 | 同一次查询返回候选元数据，检查 `returned_metadata_only` 且采用计数为零。丢弃上下文选择时仍为零。在同项目的有效版本确实进入替身请求或执行后，只产生一条绑定该消费事件的采用记录。跨项目或跨运行引用失败。 |
| 观测与归因 | 固定持续时间窗，用合成 recipe 执行记录与验证结果构造仅观测、成对比较和缺失结果三组。对照组重试 2 次、采用组 1 次时，`compared` 记录差值 `-1`。额外改变工具版本时改为 `inconclusive`。两条经验一起变化只报告组合差值。另用相等值及采用组更差的值校验无变化和有害结果的保留。 |
| 失败、重放与脱敏 | 分别注入检索、采用审计与评估写入故障。断言检索错误与空集可区分，采用未决与失败动作可追溯，缺失评估不计入有效对照。重放相同事件计数不变，同键异载荷拒绝。用合成敏感标记断言持久化、错误和统计输出均不回显原文。 |

## 八、必需事件

```text
memory_candidate_created
memory_candidate_reviewed
memory_retrieval_requested
memory_retrieval_filtered
memory_retrieval_used
memory_adopted
memory_effect_metric_spec_frozen
memory_effect_evaluated
memory_promoted
memory_rejected
memory_superseded
memory_expired
memory_revoked
memory_source_revoked
cross_project_link_created
cross_project_link_revoked
wiki_page_candidate_created
wiki_revision_generated
wiki_revision_published
wiki_revision_rejected
wiki_page_revalidated
wiki_page_staled
wiki_page_revoked
```

事件 payload 必须使用摘要、引用和 hash；不得写入 API key、token、cookie、credential response 或未经授权的敏感正文。

## 九、冲突、删除与审计

- 同一 `dedup_key` 的候选必须进入冲突集合或合并流程；
- 新证据不能静默覆盖旧证据，必须使用 `supersedes_memory_id` 和事件链；
- 项目隔离、用户删除、数据分类变化或 provider policy 变化都可以触发 revoke/expire；
- memory retrieval 失败不能破坏 EventLog，也不能伪造“没有相关记忆”；
- memory 质量指标至少包括 provenance completeness、retrieval precision、staleness、conflict rate、promotion rejection rate 和 rollback count。

## 十、实现顺序

1. 先实现事件、状态和 checkpoint，再实现候选和确定性检索；
2. 再实现项目级 consolidation 和人工确认；
3. 再增加语义索引、时间关系和代码图，并保持派生索引可重建；
4. 最后实现 procedural memory、skill evolution 和 global/cross-project promotion。

任何阶段都不能把“设计存在”写成“runtime 已具备”。
