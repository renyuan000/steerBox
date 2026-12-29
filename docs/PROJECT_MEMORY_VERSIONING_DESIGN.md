# 项目记忆版本链：实施前设计

状态：首个可重建的 v1→v2 项目记忆版本切片已实现（2026-12-29，基线 `6fffd73`）。适用范围为同项目、同一逻辑 memory 的显式版本发布；不包含自动来源发现、跨项目共享或后台自主进化。本文固定新增事件/字段和兼容边界，并列出未完成项。

## 现状与约束

现有 promotion ID 也用作发布记录的 `memory_id`，不同事件 ID 在此基础上加不同后缀；`materialize` 和生命周期校验固定 `object_version=1`。现有 candidate、review、policy、一次性审批和 publication 各自有持久证据；不能用一个未经审批的新版本引用替换这些证据，也不能覆盖已有 publication。采用事件直接保存 `(memory_id, object_version, content_digest)`，效果事件经 adoption 引用间接回链版本；历史解释不能随着当前 active 版本变化。

## 已实现的事件与字段（2026-12-29 定稿）

逻辑身份为 `(project_id, memory_id)`，版本身份为 `(project_id, memory_id, object_version)`。
v1 的既有事件 ID、payload 和重建路径保持不变；v2+ 使用版本化 ID：

- 发布意图：`{memory_id}:v{version}:memory_promotion_requested`，`event_type=memory_promotion_requested`，
  `aggregate_type=memory_promotion`，`aggregate_id=memory_id`。payload 增补/固定：
  `memory_id`、`object_version`、`parent_object_version=version-1`、
  `parent_publication_event_id`、`parent_activation_event_id`、`promotion_id`、`candidate_id`、
  `candidate_fingerprint`、`review_event_id`、`review_sequence`、`approval_request_id`、`capability`。
- 发布：`{memory_id}:v{version}:memory_promoted`，`event_type=memory_promoted`，
  `aggregate_type=memory_record`，`aggregate_id=memory_id`。payload 固定：
  `memory_id`、`object_version`、`parent_object_version`、
  `parent_publication_event_id`、`parent_activation_event_id`、`promotion_id`、`candidate_id`、
  `candidate_fingerprint`、`scope=project`、`lifecycle_state=accepted`、`review_event_id`、
  `review_sequence`、`policy_event_id`、`approval_request_id`。
- 激活：`{memory_id}:v{version}:memory_activated`，`event_type=memory_activated`，
  `aggregate_type=memory_record`，`aggregate_id=memory_id`。单条 v2+ 激活事件同时表达新版本 active 与
  父版本 superseded，payload 固定：
  `memory_id`、`object_version`、`parent_object_version`、
  `parent_publication_event_id`、`parent_activation_event_id`、`supersedes_object_version`、
  `publication_event_id`、`publication_sequence`、`content_digest`、`candidate_fingerprint`、
  `lifecycle_state=active`。v1 激活事件保持 `{memory_id}:memory_activated` 与原 payload。
- v2+ 的独立审批能力摘要为
  `project-memory-version-promotion-v1:<sha256>`，绑定请求、`memory_id`、`object_version`、
  父版本号、精确父 publication/activation 事件 ID、`promotion_id`、`candidate_fingerprint`、
  review ID/序号和 validation evidence digest；仍使用 `promote_project_memory` 工具的独立一次性
  审批请求，旧版本审批不能匹配新版本/父版本。
- 每个 v2+ 版本的 candidate、review、policy、approval request/consume、publication 必须独立；
  父版本必须为同项目同逻辑 ID 当前唯一 active 历史版本；版本只能为父版本 + 1。
- v2+ 重建递归验证父版本完整链和精确父引用，并保留父 `AcceptedProjectMemory`：
  `parent_activation` 必须通过 `check_event(parent_activation, activation_event(parent_accepted,
  materialize(parent_accepted, events)))`，且父激活必须早于子版本 policy/intent 边界，而不是仅早于
  子 publication。父 publication 也必须通过 canonical 校验：`event_type=memory_promoted`、project/
  aggregate/payload 字段、确定性 event ID，以及由父 candidate/review/policy 链重建的预期
  publication/intent/policy canonical 事件。prepare 无审批路径时校验该 publication/candidate/review/
  policy 链；promote 在消费子审批前进一步用完整 approval 链重建父接受记录。v2 promotion/prepare
  也在消费审批前做等价父激活/父来源校验。
- v2+ 重建/推广/激活拒绝缺失、跳号、回退、分叉、同版本异内容、错误父版本、跨项目、重复/篡改事件、
  复用审批和父来源撤销。父来源撤销的时间语义固定为：撤销早于子 publication 阻断 v2 历史重建；
  撤销晚于子 publication 不重写 v2 历史；prepare/promotion 以及 activation 在当前操作前观察到父来源
  撤销时均阻断（activation 即使撤销发生在 publication 后、activation 前也阻断）。
- 父显式失效事件（`memory_revoked`/`memory_expired`/`memory_superseded`/`memory_archived`/
  `memory_stale`/`memory_rejected`）同样按边界判定：早于子 publication 阻断 v2 历史重建；早于子
  activation 阻断当前 active 检索/状态验证；晚于对应边界的失效不重写历史。prepare/promotion 和
  activation 在操作前观察到父显式失效时阻断。
- 历史 v2+ 重建对其自身 candidate 的来源使用 publication 边界：目标来源撤销早于 publication 阻断
  历史重建，晚于 publication 保持历史；activation 另行检查当前操作前的目标来源撤销。
- 父版本 freshness/expires_at 到期或环境指纹变化会阻止父版本默认检索/采用，但不会自动使父激活历史
  失效，也不阻断持有独立验证的新版本继续发布/激活；显式父版本 revoke/expire/superseded 事件仍阻断。

公开入口：`prepare_project_promotion_version`、`promote_project_candidate_version`、
`activate_project_memory_version`、`reconstruct_project_memory_version`。默认检索/采用通过
`active_record` 选择最高 active 版本；v1 `reconstruct_project_memory` 和历史版本重建仍可读 v1；
旧 v1 `memory_adopted`/`memory_effect_evaluated` 历史校验保留，不因 v2 active 改写。

## 版本链身份与约束（已实现）

- 逻辑身份为 `(project_id, memory_id)`，版本身份为 `(project_id, memory_id, object_version)`；v1 事件 ID、格式和重建路径保持兼容。
- v2 起每次发布需要独立 candidate、review、policy 和一次性 approval。审批能力摘要须同时绑定逻辑 ID、新版本号、精确父版本号和父 publication/activation 引用、新候选指纹与验证证据摘要；旧审批不可用于新版本或其他父版本。
- 版本号必须恰为父版本加一，父版本须为同项目同逻辑 ID 下唯一最新的已激活历史版本。stale、过期或环境变化阻断当前采用，但不能简单地排除重新验证后的版本延续；来源或显式撤销后的恢复条件须单独定义。跳号、回退、分叉或同版本内容冲突均拒绝。
- `supersedes_memory_id` 保持跨逻辑记录的既有语义；同一逻辑记录的父版本以独立结构字段表达，不能借用它隐式改变含义。

## 切换与恢复

v2 发布、独立审批和激活是分阶段操作。激活切换应在持有同一个项目事件写锁、重新校验快照与审批后，以**单条完整事件**同时表达激活新版本和替代旧版本，绑定新旧版本、publication、activation、候选与摘要。这样重放时不会出现「旧版已失效但新版尚未激活」的两个事件间隙；追加结果不确定时必须停止并重建对账，不能盲目重试或补写。仅由单事件描述原子状态转换，不宣称跨审批账本和文件系统形成事务。

具体事件 schema、确定性 ID、字段范围、幂等/冲突行为和时序验证须在实现前定稿并配套负例；同请求已确认成功、同版本不同内容、结果不确定必须分别处理。本草案不授予发布或执行权限。审批消费、publication 写入和 activation 的失败前缀须逐一规定对账及重试条件；半条记录、同步失败和损坏尾部不能由单事件设计自动解决。

`schema_version`、记忆内容版本、审批绑定格式版本、效果指标规约版本分别命名和解释；现有通用合同将 `object_version` 用作状态更新版本，记忆内容版本是否需要独立字段或专项例外尚待统一，不能自行认定已解决。旧策略和旧审批绑定的解释、旧日志兼容 fixture 也需在实施前固定。

## 检索与历史

默认检索仅返回已通过当前 scope、来源、时效和环境核验的唯一 active 版本；新增采用前重新检查版本及环境。历史重建按确切版本回放版本当时的来源与审批；后续撤销应被保留并影响当前可信性，不改写过去事件曾发生的事实。历史采用的幂等重放只确认既有记录，不表示现在仍可采用。撤销前后的新效果评估规则尚待确定。当前使用遇到缺失、重复、错误项目、失效来源、错序、错误父版本或身份冲突时 fail-closed。

## 验证门槛

至少覆盖 v1 到 v2 的完整独立审批、发布、激活和默认检索；重开与幂等；旧采用/效果的历史回链；重复、跳号、分叉、父版本和审批复用、来源撤销、环境变化与跨项目负例；以及激活追加前后 I/O 故障与不确定结果对账。保留 v1 回归。所有结论须区分离线合成测试和真实长期运行验证。


## 当前实现限制（首个切片）

- 仅实现显式 host-only 的 candidate/review/policy/approval/publication/activation 版本链；未新增自动
  来源发现、后台再验证、跨项目共享或自主进化。
- v2+ 默认检索、采用和 effect 历史绑定使用版本字段；v1 显式 revoke/expire 入口仍是 v1 专项语义，
  v2 的显式 revoke/expire API 尚未提供；active_record 仍会检查 v2 的 freshness、expires_at、环境指纹
  和来源撤销。
- 完整测试集中在 v1→v2；递归 v3+ 规则已按父链实现但未单独作为验收场景。
- 分叉/同版本异内容依赖确定性事件 ID、唯一 memory/version 发布检查和递归父链校验；未作为独立
  fixture 验收。v2 的新 adoption/effect 生产路径复用 active_record；测试覆盖 v2 默认检索、v1 历史
  adoption replay 和 v1 effect 历史校验，未单独验收 v2 新 adoption/effect。v2 显式 revoke/expire
  API 未提供。
- compared/baseline effect、自动来源检测、跨进程恢复、完整 P6 promotion/registry 仍未完成。
