# 受约束的主动自适应模型路由与质量策略

**日期**：2026-10-20
**状态**：Phase 1 设计增量；单次相邻效果升档库入口已扩展到显式 opt-in 的纯观察 foreground runner，须由可信宿主提供 evaluator。CLI 自动质量判断、Markdown/Anthropic 升档、统一测量、预留式硬上限、金额预算及 live 验收未完成。实际验证记录见 `PHASE_1_VALIDATION_PLAN.md`。

## 2026-11-07 显式 foreground 升档接线

`ForegroundProviderRun::prepare_upgrade()` 重新验证并冻结配置，返回独立的 `ForegroundUpgradeProviderRun`；其 transport/resolver 两入口都必须传可信宿主 evaluator。复用原 candidate 工厂和 controller，在同一 TaskRun 的两次调用上限内升相邻一档，固定所选模型及 endpoint/auth_ref、prompt 和权限，共享已报告 token 账本。两次调用复用同一传输实例，不因配置在 prepare 后被修改而变更 child。

旧 one-shot、普通配置 HTTP factory 和 Markdown 仍拒绝 automatic-upgrade profile；不静默增加调用。新入口不提供 CLI 自动质量策略，不将模型自评视为授权，不新增 fallback 或恢复。RequestHuman 不调用 evaluator；接受的 Continue 保持 Running。具体边界和验收矩阵见 `FOREGROUND_EFFECT_UPGRADE_CONTRACT.md`。

## 2026-11-01 单次升档库入口

`RuntimeConfig::build_effect_bound_candidate()` 校验 profile 并将目标档位绑定到具体 OpenAI-compatible adapter；`ReadOnlyLoopController::run_resolved_upgrade_model_step()` 在原 controller/TaskRun 内执行。候选不开放可变字段，不能用普通 adapter 自报标签代替真实 wire 参数绑定。

宿主可在模型 profile 中明确开启以下配置（仅列 `effect`，不包含连接信息或凭据）：

```json
"effect": {
  "selected_level": "fast",
  "automatic_upgrade": true,
  "maximum_level": "balanced",
  "mapping": {"fast": "low", "balanced": "medium"}
}
```

- 默认关闭。`automatic_upgrade=true` 与严格高于初始档位的 `maximum_level` 必须同时声明；初始档位至上限之间的相邻 mapping 必须完整且递增。一次执行最多相邻一档，即使上限更高也不跳级或连续升档。
- 开启自动升档时，仅已解析成功、无工具动作的结果可交给受信任宿主 evaluator；只允许明确的 `LowQuality`/`NoProgress` 发起一次升档。首轮和 child 都须得到明确的质量接受才能完成；child 仍低质量或证据不足则停止，绝不发第三次请求。`RequestHuman` 沿既有人工介入语义返回，不代表 takeover 已实现。
- 新建 child Attempt、RouteDecision、ResolvedPromptPack 和 ModelCall；父项失败证据保留，step/model/attempt 消耗累计。TaskRun 已有 Upgrade Attempt 时不能再取得升档机会。单次上限代替本入口的反复升降/冷却循环；此入口不调用纯状态机的多次 adaptation/cooldown 流程。
- 始终保持同一 model/provider/endpoint/auth_ref、mapping/上限及 prompt/policy/tool/context/privacy/risk 边界；先核验当前 goal/task/loop 和 `allowed_models`，再发请求。parser/provider/action/安全/脱敏/verification 错误不能借升档重调。
- 首轮和 child 的 route 在发送前落盘并绑定 Attempt。质量、升档和耗尽停止事件均为 metadata-only，可由 execution query 查看；审计或进度输出故障先收敛运行状态，不允许再次发送，也不补造未落盘 evidence。

这是原始 transport 注入式库入口，不是 CLI 开关。普通配置 HTTP factory、旧 one-shot foreground 和 bounded Markdown 装配遇到 `automatic_upgrade=true` 仍明确拒绝；新显式 foreground 接线见上节，不能静默降为固定档位。CLI 自动升档、统一 usage/latency/truncation/no-progress 采集、发送前预留硬上限、金额总预算、Anthropic native 效果适配和真实 provider 验收仍待完成。既有次数预算不等于计费预算。下方 2026-10-31/2026-10-20 记录为对应历史切片，不覆盖本节的新入口。

验证入口：`tests/config_provider_binding.rs` 与 `tests/model_call_controller_audit.rs` 的 `resolved_effect_upgrade` 测试；本轮最终全量结果在验证计划同步，不把源码审核 PASS 当作测试 PASS。

## 2026-11-01 已报告token后续发送门禁

`enable_reported_token_budget(limit)`仅允许在首次模型调用前显式启用一次；私有可选账本归TaskRun所有，普通resolved、fallback、upgrade和continuation共用，默认关闭。逐字段保存input/output Option，不从total倒算；真实零可继续，未知、冲突、溢出或审计/进度故障永久阻断后续发送。调用ID结算幂等不授权重发；门禁在step/model次数消费前执行，non-resolved入口不能绕过。

成功和失败返回后先保留已知用量，再走审计；TaskRun JSON round-trip及`start_with_task_run`保留累计和阻断，不重建Initial Attempt。独立回归验证高余量、Running、非零已知用量下store/progress故障修复后跨入口仍阻断，以及实际升档child发送后的累计。完整库契约及历史验证见`REPORTED_TOKEN_BUDGET_CONTRACT.md`。

配置接线增量见`REPORTED_TOKEN_RUNNER_CONFIG_CONTRACT.md`：顶层`reported_token_limit`缺省/null关闭、0启用并首发阻断；准备时冻结已校验额度，OpenAI foreground、Anthropic foreground及共用Markdown双协议入口在首调前统一启用。现有OpenAI provider CLI沿用配置加载，无新CLI参数；Anthropic/Markdown本增量验证的是既有注入式库入口。成功outcome提供私有账本快照的只读getter。每次runner仍新建TaskRun，额度不是跨运行配额，快照不是持久恢复；仅限制后续请求，不限制在途单请求超额，不是金额预算或跨进程恢复协调。新片验收单列于`PHASE_1_VALIDATION_PLAN.md`，不复用旧库片结果。

## 2026-10-31 实现边界

- `BoundedAdaptationController` 是任务本地纯状态机，不执行网络、工具或真实 Attempt 创建。`assess` 返回可处理的错误；`apply` 在变更前重新验证 schema、来源级别、单级目标、最大级别、剩余尝试及升级预算/冷却。失败不改状态，不用饱和减法掩盖耗尽。Upgrade 和 Fallback 都要求新 Attempt 标记。
- `apply` 不证明决定的来源，不提供 nonce 或跨任务防重放；同级 fallback 在仍有额度时的重复调用仍须由 runtime 的调用身份与 Attempt 审计约束。升级预算/冷却仅控制升级，Fallback 消费剩余尝试额度。
- `OpenAiCompatibleAdapter::with_effect_policy()` 接受宿主显式声明的 `ModelEffectPolicy` 和选定 `EffectLevel`，不改 `ProviderRequest`，不从模型名或自由 capability 字符串猜支持。策略绑定精确 wire model name；缺失档位、错模型、空策略或不递增映射都拒绝。声明是宿主配置，不等于已验证服务端能力。
- 默认不注入推理参数；显式绑定后普通、resolved 与 stream 请求共用准备入口，生成 native `reasoning_effort`。最终发送 body 的 SHA256 包含参数，prepared 请求发送前按当前策略重新验证，不能跨策略绕过。endpoint、认证、工具权限及 timeout 不受效果选择改变。
- profile 可显式声明固定 `effect`；配置 HTTP factory、foreground 和 bounded Markdown 三入口共用装配 helper。配置及公开字段变异在使用前重新校验，非法效果在 controller 启动前拒绝；无配置仍省略 native 参数。Anthropic 当前拒绝该效果声明，不静默忽略。
- 固定效果不授予自动升级权限。NeedsUpgrade 后自动创建真实新 Attempt/RouteDecision 和重新调用、usage/latency/truncation/no-progress 的统一采集、Anthropic native 参数适配及 live provider 验收仍待完成。

### 固定 profile 配置

在现有 OpenAI-compatible model profile 中可添加以下字段（不包含 endpoint 或凭据）：

```json
"effect": {
  "selected_level": "strong",
  "mapping": {"fast": "low", "balanced": "medium", "strong": "high", "x_high": "xhigh"}
}
```

`EffectLevel` 的配置值为 `fast/balanced/strong/x_high`，native `ReasoningEffort` 为 `low/medium/high/xhigh`。允许稀疏 mapping，但必须非空、严格递增且包含 selected level；重复 key、未知字段/枚举、同值或逆序均拒绝。schema 仍为 v1 的可选扩展，无配置时序列化省略；旧二进制会按未知字段拒绝新配置，不能宣称兼容旧二进制。映射是宿主声明，不代表服务端已实测支持，不能根据模型名推断。

验证覆盖 foreground 四档及无配置、bounded Markdown 有/无配置的实际请求 body/SHA256，以及非法公开配置变异的零执行路径。HTTP 出站覆盖仅在 `#[cfg(test)]` 中向共用 helper 注入 loopback transport；公开生产 HTTP factory 仍强制 HTTPS，该测试不证明公开 factory 支持普通 HTTP，也不等于 live provider 验收。

协议参考：OpenAI 官方 [Create chat completion](https://developers.openai.com/api/reference/resources/chat/subresources/completions/methods/create) 说明 `reasoning_effort` 支持值因模型而异。本切片仅提供 low/medium/high/xhigh 的显式 typed 声明，不向未声明模型发送该字段。

## 目标

steerBox 需要同时具备：

- **安全性**：模型不能通过自适应请求降低安全底线、扩大数据出口、改变 endpoint 或取得凭据；
- **灵活性**：多个 Provider、协议、模型能力、成本和延迟档位可以被统一调度；
- **主动性**：后台运行时不因低风险调节反复询问用户，能够根据当前调用的确定性质量信号自动升级、切换或停止；
- **可解释性**：每一次升级、降级、fallback 和停止都有原因、预算、证据和可查询记录。

本文不把模型自评当作安全授权，也不把开放式在线学习纳入 Phase 1。

## 术语与边界

```text
CandidateFilter       运行时硬过滤
StrategySelector      选择初始任务策略
QualityAssessment     评估当前调用质量
AdaptationController  在预算内决定继续、升级、切换或停止
RouteExecutor         创建 Attempt/RouteDecision 并执行已授权切换
ProviderAdapter       使用受保护 endpoint/credential 发请求
```

### 不可由模型改变的硬边界

- provider allowlist、endpoint 绑定和 `auth_ref` 绑定；
- 数据隐私等级、出站规则、工具权限和任务范围；
- 最大成本、最大延迟、最大并发、最大重试和最大 Attempt 数；
- 安全策略、审批要求、审计和停止条件。

模型只能提出候选 profile、效果级别或重试建议；最终决策由运行时重新校验。

### 可以自动调节的运行参数

- 效果级别：`fast`、`balanced`、`strong`、`x_high`；
- 已授权候选模型之间的切换；
- 单次调用 timeout、验证频率和有限重试次数；
- 在预算和并发上限内的局部执行策略。

自动调节不能把已拒绝的模型重新加入候选，也不能通过提高效果级别绕过安全规则。

## 质量评估

`QualityAssessment` 必须优先使用宿主可验证信号，按以下顺序组合：

1. **确定性验证**：结构化输出解析、工具执行结果、测试/链接检查、目标条件和 verification contract；
2. **运行时信号**：超时、截断、网络错误、Provider 状态、延迟和 token 使用；
3. **任务结果信号**：artifact 是否生成、是否产生有效进展、是否重复同一动作；
4. **独立 evaluator**：可选的第二模型评估，只作为证据，不直接获得权限；
5. **模型自评**：仅作低权重参考，不能单独触发安全放宽或无限重试。

建议的质量状态：

```text
Verified       确定性验证通过
Acceptable     当前响应可接受，尚无独立验证通过的证据
NeedsUpgrade   未达目标但仍可在预算内升级
Retryable      Provider/瞬态故障，可创建新 Attempt
Blocked        触碰安全、预算、权限或停止边界
Failed         无法在允许范围内继续
```

### 2026-12-15 模型步骤的证据边界

在没有更高优先级失败信号时，单纯接受响应记为 `acceptable / accepted`。
动作经验证器确认通过，才在该步骤记为 `verified / verification_passed`，并标记证据来自工具或验证结果。
纯模型升档回调不能提供验证凭据，虚报通过会记录为 `failed / insufficient_evidence` 并按原规则阻断。
两种正常结果均可继续，均不因此新增尝试、重置预算或扩大授权。单步通过不能直接计作任务交付成功。

历史日志不改写。旧记录的 `verification_passed` 可能只表示响应被接受，统计时需核对实际验证事件及产物。
新版仍能读取原信号，严格匹配旧枚举的外部读取方需支持新增的 `accepted`。
成功调用记录的 `latency_ms` 只覆盖适配器调用，不能当作首个有效进展或任务总耗时。失败记录缺值时不得按零计。

## 自适应状态机

```text
initial level
  -> call
  -> assess
     -> Verified/Acceptable: continue or complete
     -> NeedsUpgrade: raise one level, if budget/cooldown allows
     -> Retryable: create child Attempt and select next allowed candidate
     -> Blocked: stop without retry
     -> Failed: record evidence and stop/escalate
```

必须满足：

- 每次升级最多跨一个效果级别；
- 同一调用不得无限重试；
- 同一质量信号触发升级后进入冷却，防止 fast/balanced/strong 震荡；
- 升级、切换和重试共享 TaskRun/Attempt 总预算，不清零已消耗额度；
- 模型切换创建新的 `Attempt`、`RouteDecision` 和 `ModelCallRecord`，保留原失败证据；
- 达到上限后进入 `waiting_human`、`blocked` 或 `failed`，不能继续自我加码；
- 成功后的降级只能在明确的稳定窗口后发生，Phase 1 默认不在同一任务中自动降级。

## 路由评分与历史信号

Phase 1 允许使用当前任务内的运行信号修正候选排序，例如：

- 当前 Provider 是否超时或返回可重试错误；
- 当前模型是否通过结构化输出和 verification；
- 实际延迟和 usage 是否超过预算预测；
- 当前 Attempt 是否出现无进展或重复动作。

这些信号只能在本次任务预算和允许候选集合内影响排序。Phase 1 不做跨项目、跨任务的在线权重训练，不把单次异常永久写成模型能力结论。

### Provider client-timeout 元数据边界（Phase 1）

Phase 1 不进行跨项目、跨任务的模型、路由、效果或质量权重在线训练。作为传输层的显式、默认关闭的
例外，宿主在显式 opt-in 后可以使用 operator-scoped、全局、metadata-only 的 provider
client-timeout 统计；该统计只按 `provider_id + endpoint_id + model_id + protocol + streaming`
（必要时加粗粒度 `agent_role`）聚合成功完成且未被客户端 deadline 截断的调用延迟分位、计数、失败
类别和客户端 deadline 元数据，用于推导单次请求的 `client_timeout_ms`。它不得保存或关联 prompt、
objective、observation、响应正文、项目或任务内容，以及 project/task/task_run/loop/attempt 标识、
auth_ref/凭据、完整 endpoint、认证头、原始 request-id 或原始日志；不得参与模型、endpoint、auth、
路由、效果或重试选择。timeout/transport/429/5xx 只记失败或右删失计数，不作为正常延迟样本，也不得
因失败率自动抬高 timeout。显式配置/CLI 覆盖优先；无显式授权、足够样本或数据过期/损坏时回退固定值。
它只影响单次请求的 client deadline，不推导或覆盖 `--total-timeout-ms` 等总 deadline 预算；adaptive
resolver 默认关闭，且任何跨项目权重学习、默认路由改变、自动重试收费调用或未经显式 opt-in 的自适应
推导仍属 Phase 2。

## 并行模型的范围

Phase 1 先实现**顺序自适应**：一次只执行一个模型，质量不足时按规则升级或切换。并行比较、quorum、取消竞赛请求和多模型聚合属于后续阶段，必须另行定义共享预算和取消语义。

## 审计要求

每个 `AdaptationDecision` 至少记录：

- task/loop/attempt 身份；
- 当前效果级别和目标效果级别；
- 质量状态与触发信号类别；
- 候选集合、被拒绝原因和最终选择；
- 预算剩余、重试次数、冷却状态；
- 关联的 `RouteDecision`、`ModelCallRecord`、verification 和 evidence 引用。

记录中不得包含 API key、密码、token、cookie、私钥、认证响应、完整 endpoint 或未授权模型输入正文。

## 验收范围

### Phase 1 必须完成

- 当前任务内的有限效果级别升级；
- 确定性质量信号驱动的受控 fallback；
- 新 Attempt、累计预算和失败证据保留；
- 安全底线不因自适应而改变；
- 自适应决策可审计、可解释、可回放；
- fake/localhost provider 覆盖成功、低质量、超时、不可重试、安全阻断和预算耗尽。

### Phase 2 再做

- 跨任务历史表现学习（模型/路由/质量/效果权重；不含上一节明确限定的 client-timeout 元数据例外）；
- 成本/质量/延迟在线模型（不含上述 client-timeout 例外）；
- 并行 quorum 和多模型聚合；
- provider prompt cache 和跨任务复用；
- 根据长期反馈自动修改路由配置。

## 2026-10-31 决策拒绝分类前置

OpenAI-compatible 与 Anthropic 的决策解析使用 metadata-only `DecisionOutputRejection`：JSON Syntax/EOF、结构 Data/Io、空摘要、动作合同拒绝、摘要脱敏拒绝分别诊断。它只记录首先遇到的拒绝，并不证明剩余内容安全；例如空摘要会先于 action 校验失败，未知 decision 可能先于不安全 action 被拒绝。任何类别均不授予重试或效果升级权限，当前 controller 仍保持 `failed/insufficient_evidence`，不触发新的 Attempt 或 fallback。

这是明确的 Rust 公开错误契约变化：决策 parser 改为 `ModelAdapterError::DecisionOutputRejected { reason }`，调用方穷尽匹配须更新；静态 Display/Debug 不包含响应正文。OpenAI 既有显式 actionless 门禁、Markdown 调用方权限拒绝及缺 action runtime 仍使用原 `ProviderTextUnmappable`；Anthropic actionless 入口通过 `deny_unknown_fields` 拒绝 action，属于本次结构解析错误分类，不增加旧错误兼容层。持久化失败分类仍为 `provider_response/response_unmappable`，失败审计顺序及既有预算不变。

上述分类切片交付时尚未保留解析失败后已取得的 usage/hash/finish reason；后续证据传递契约如下。当前 `LoopBudget` 八维仍为次数限制，不是金额计费上限。

## 2026-10-31 resolved 失败调用证据契约

resolved 调用直接返回 `ResolvedCallFailure`，由静态 `ModelAdapterError` cause 和可选 `ResolvedCallEvidence` 组成；这属于公开 Rust 错误契约变更，无旧签名兼容层。普通 `ModelAdapter` 和决策 parser 继续返回 `ModelAdapterError`。调用方必须显式处理 cause/evidence，不通过隐式转换丢失测量信息。

wire 已成功解析、但决策解析、OpenAI actionless 门禁或 bounded Markdown 后置门禁拒绝时，证据仅投影本地精确请求 body 的 `sha256:` hash、provider 报告的输入/输出 token 数及封闭允许集合中的 finish reason。字段保持私有，通过受限构造和只读访问器暴露；不携带 `ProviderResponse`、响应正文、wire id/model、endpoint 或 auth_ref。未知 finish reason 不回显；缺失/部分 usage 逐字段保留 `None`，实际零保留 `Some(0)`，不由 total 倒算，也不推算账单。

预检、binding、transport 或 wire 解析失败没有可信完成证据，evidence 为 `None`。controller 仅填充既有 failure JSONL 的可选字段，output artifact 和 estimated cost 仍未知；身份继续来自已校验的 route/pack/controller，不取 wire identity。失败审计写入失败仍 fail-closed，次序保持 failure append → failed event → quality → step_failed。

证据保留不发起额外请求，不改变错误分类、保守质量判断、retry 白名单、既有 step/model 次数消耗或 foreground one-shot 限制；不授权自动升级，不自动重试写入。token/金额累计预算、统一质量测量、自动升级闭环及 live provider 验收仍待完成。本轮测试与审核结果在切片冻结后另记，以上契约不替代交付验证证据。

## 2026-10-20 历史状态

截至 2026-10-20，steerBox 已实现并通过 focused 契约测试验证 `EffectLevel`、`QualityAssessment`、`QualityObservation`、`AdaptationDecision` 和纯 task-local `BoundedAdaptationController`，并将 secret-free `plan_adaptation()` 接入普通 routed 与 resolved routed controller 的顺序 fallback 门禁；现有 fallback 会保留父 Attempt 失败证据并创建受预算约束的子 Attempt。普通与 resolved model step 的成功、adapter/provider 失败和 action/verification 结果现在会写入 metadata-only `model_quality_assessed`，并可由 execution query 查询；事件不包含模型响应正文、endpoint 或凭据。`BoundedAdaptationController` 只推进效果级别、Attempt 预算和冷却状态，不执行重试或网络调用；完整 runtime controller、NeedsUpgrade 自动效果升级和根据质量事件自动重路由仍未实现。因此这仍是受约束的运行时切片，不是完整模型连接型 Agent。
