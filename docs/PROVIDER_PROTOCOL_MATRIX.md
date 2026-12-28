# Provider Protocol Matrix

状态：设计基线及受限实现更新（2026-12-28；Chat、Responses 与 Messages 均已有单一第三方的受限纯观察 live 证据；Messages 先因响应形状安全失败、后在 reasoning-block 支持后复验成功；不代表其它协议能力或 Phase 1 全部完成）

## 结论

steerBox 必须支持 OpenAI，但“OpenAI”不是单一 wire protocol：

1. `openai-compatible-chat`：当前已经实现的 `/chat/completions` 风格协议。
2. `openai-responses`：OpenAI 原生 Responses API；不能直接复用 `messages -> text` 解析器。

Anthropic Messages 已作为独立协议接入。协议差异必须由 provider-specific adapter 处理，不能只替换 URL 或 provider 名称。

## 分层支持矩阵

| 协议族 | 典型接口 | 当前状态 | 设计边界 |
|---|---|---|---|
| OpenAI Chat Completions 兼容 | `/v1/chat/completions` | 已有 adapter、fake/localhost 测试、bounded Markdown runner；单一第三方纯观察及只读工具 live 闭环通过 | usage 扩展仅在 wire 边界忽略，内部统计契约严格；基础 SSE 仅离线解析验收，HTTP token streaming 未验收 |
| OpenAI Responses | `/responses`（也可显式配置 `/v1` 或完整地址） | 已实现受限、同步、非流式 adapter；离线注入与 localhost 测试覆盖；2026-12-28 单次纯观察 live 成功（含在途 cancel；无工具/流式） | 独立 input/output/status 解析、`store:false`、固定 `reasoning.effort`；原生工具调用、SSE、续接未实现，不自动降级成 Chat |
| Anthropic Messages | `/v1/messages` | 已有独立 adapter、fake/injected 覆盖；2026-12-28 首次纯观察 live 因响应形状以 `UnsafeTermination` 安全失败；后续支持 `thinking`/`redacted_thinking` 与单个 text block 后在干净 HEAD `2e0ec83` 复验成功（`finish_reason=end_turn`，含在途 cancel） | 独立 system、消息块、认证 header、响应解析和错误分类；显式协议允许自定义中转 provider 名称；原生工具/SSE/续接未实现，成功记录未映射 reasoning/reported total |
| Google Gemini 原生 | `generateContent` / `streamGenerateContent` | 未实现 | 独立 `contents/parts`、工具调用、缓存和安全设置；不能仅依赖 OpenAI 兼容层 |
| Google Gemini OpenAI 兼容入口 | OpenAI 风格 endpoint | 未单独验收 | 可复用 OpenAI-compatible adapter，但必须做 endpoint/provider capability 声明和 fixture 验证 |
| AWS Bedrock Converse / InvokeModel | AWS provider APIs | 未实现 | 独立 SigV4/credential boundary、模型族 request schema 和响应映射；不能把云凭据放入 auth_ref 之外 |
| Cohere Chat / Mistral Chat 等 | 厂商原生 chat APIs | 未实现 | 优先通过 OpenAI-compatible 兼容入口；原生 adapter 只有在工具、缓存、流式或错误语义需要时新增 |
| 本地服务 | Ollama、vLLM、SGLang、llama.cpp 等 | 仅可作为 OpenAI-compatible 目标推断 | 必须以实际 endpoint fixture 验证，不因“兼容”字样假定 tool、stream 或 JSON schema 完全一致 |
| 实时/语音协议 | OpenAI Realtime、厂商 WebSocket/RTC | 未实现 | 独立 session、双向流、取消和音频安全边界，留到 Phase 2+ |
| Agent-to-Agent / tool protocol | MCP、A2A 等 | 非模型推理协议 | 作为能力/任务边界接入，不替代 provider adapter、PolicyGate 或审计链 |

## 多后端配置规则与本轮接入审核

2026-11-30 纯观察 CLI 增量：`loop provider` 默认单次；显式
`--recover-once --total-timeout-ms <1..120000>` 允许最多两次共享预算/总期限的纯观察调用，
不引入工具或写入。`loop preflight-provider` 仅离线解析/prepare，不查凭据、网络或历史。
普通单次 resolver 修正为按三协议分派 Messages/Chat transport；没有新增 wire 协议、
流式、跨后端调度或 live 证据。合同见 `PROVIDER_OBSERVATION_CLI.md`。

2026-11-27 恢复复审修复：三协议 EOF 与 HTTP 成功 body 读取中断时保留已收到的
拒绝/工具/过滤证据，不能因后续截断而触发修复请求；transport 新增 `UnsafeResponse`。
非 2xx 不读取错误正文，保留 status；晚到的明确错误不被 deadline 覆盖。
`ResponseTooLarge/InvalidResponse/Redirect/Other` 现在映射不可恢复的 `ResponseParse`，
只有 `Network` 保留 `Transport` class；相应 routed fallback 行为也随之收紧。
没有新增 wire 协议、生产流式或 live 验收；支持范围仍以上表和真实调用证据为准。

2026-11-27 完整性/恢复增量：三种 resolved 协议在 decision 解析前检查收尾；明确拒绝、
工具/过滤/未知状态不可恢复，明确 EOF 与输出上限可作为固定缺口；通用解析错误不重试。
公开 adapter 增加 `GenerationRejected` 安全错误变体，class 保持 response_parse；resolved
层转换成固定 decision 拒绝原因并保留已知 usage 与宿主输入 hash，不携带拒绝正文。
`prepare_recovering` 显式纯观察宿主入口最多两次调用、共享预算，无工具重放；既有入口
不新增隐式重试。合同与验收边界见 `PROVIDER_RESPONSE_RECOVERY.md`，并非协议能力全覆盖。

2026-11-27 中断防护增量：基础 Chat SSE 已缓冲解析要求一致身份、有效正文、finish 与
DONE 双终止确认；缺终止帧、reasoning-only 或终止后继续输出均拒绝，兼容合法 usage 尾块。
Chat/Responses 与 Messages 的 HTTP 响应体超时现在保留 `Timeout` 分类，心跳不延长
已有总期限。本段中断防护切片不包含语义进展 watchdog、自动重试或断流续接；
后续显式纯观察恢复见上段，生产 HTTP 仍是有界非流式。
缺陷证据、Unicode 回归范围及后续门禁见 `PROVIDER_INTERRUPTION_GUARDS.md`。

- 一个 `model_profiles` 可以同时配置 Chat、Responses、Messages；`provider` 是后端标识，
  `endpoint_protocol` 决定 wire 编解码及认证方式。显式 Messages 不再要求后端必须叫
  `anthropic`；工厂和 runner 均保留用户配置的后端标识。不按域名判断是否第三方中转。
- 省略协议字段时，现有 JSON 默认规则仍为：`provider=anthropic` 使用 Messages，
  其它名称使用 Chat。自定义中转必须显式选择 Responses/Messages，不能只改 provider 名称。
- `endpoint_mode=base_url`（默认）在配置地址后追加协议路径：`/chat/completions`、
  `/responses` 或 `/messages`；`full_url` 原样使用完整地址。不会自动补 `/v1`、探测协议
  或试错降级；常规第三方 base URL 无需额外设置 `full_url`。
- 当前运行入口按 `model_id` 选择 profile，因此该 ID 在一个配置内必须唯一。
  JSON 加载与三个公开适配器工厂现在都会拒绝重复 ID，包括直接修改公开结构后的重复项；
  在解析凭据或发送请求前返回 `ConfigError::DuplicateModelProfile`，不再静默取第一个后端。
  可选 `wire_model` 指定实际发送的上游模型名，省略时沿用 `model_id`。两个中转可以分别使用
  `relay-a/sonnet` 与 `relay-b/sonnet` 作为本地 ID，而 `wire_model` 使用同一个上游名称。
  路由、调用审计和报价使用本地 ID，请求体与 effect 策略使用上游名称。
- 删除不再适用的公开错误项 `UnsupportedAnthropicProvider`；调用方应处理实际的
  `UnsupportedEndpointProtocol`。协议不匹配、能力不足、非法 effect/auth/endpoint 仍拒绝。
- 混合协议回归按与配置不同的顺序选取三个模型，分别核对实际请求地址、wire 结构、
  模型名、认证引用、调用数、usage 与审计后端身份，并检查认证引用/endpoint 不进入模型审计。
  见 `tests/multi_backend_binding.rs`、`tests/config_anthropic_binding.rs` 和
  `tests/config_provider_binding.rs`。本轮仅离线验证，没有新增真实服务调用。

尚未完成的相关能力：Messages/Responses 原生工具/SSE/续接、HTTP token streaming、统一
原生工具调用、通用 resolved-provider fallback、跨后端自动切换及并行多 LLM 调度。
2026-12-28 已补 `loop provider-markdown` 的单备用模型 provider-failure fallback 生产接线
（合成/本机跨协议 fixture 覆盖，非 live 跨供应商验收）；它仍是单次显式选择，不是通用自动
fallback。自动相邻档位升档当前仅有 Chat 的显式宿主库入口，不代表其它协议已具备相同能力。CLI 内置凭据解析仍仅有
显式 opt-in 的环境变量方式；真实 Chat 测试的文件读取辅助程序不是已交付的文件凭据功能。
Chat/Responses 使用 Bearer，Messages 使用 `x-api-key`；自定义认证头/云签名不在本轮支持范围。
真实调用证据见 `LIVE_CHAT_READONLY_VALIDATION_2026_11_25.md`、
`LIVE_P14_REVALIDATION_2026_12_28.md`、
`LIVE_CANCEL_AND_PROTOCOL_REVALIDATION_2026_12_28.md` 和
`LIVE_MESSAGES_RETEST_2026_12_28.md`；不将混合配置测试当成并行调度验收。

本轮验证（2026-11-25）：全量离线测试 95 个 harness（含空 doctest）/1351 项通过，
0 失败/跳过；严格 all-targets Clippy、实际 lib/bin 构建、fmt/diff 检查通过。
构建显式使用项目外 `--target-dir /temp/codex/steerbox-validation/foreground-upgrade-20261102/master-target`；
全量测试、Clippy 和构建日志在 `/temp/codex/steerbox-validation/multi-backend-20261125/`。
两类缺陷均实际先失败再修复通过；审核为主代理源码/diff 自审，不是独立模型审核。
本轮回滚依据为精确 Git diff/提交，不另复制受版本控制的源文件。

## 审批模型与人工授权

审批模型选择可通过 `steerbox approval model <config.json> --set <model_id>` 切换。
省略选项可查看当前选择，`--clear` 清除选择。模型 ID 必须在项目配置中注册并支持文本。
选择保存在项目的 `.steerbox/approval-models.jsonl`。评估使用 `.steerbox/approvals.jsonl` 中
属于本项目、有效且待人工审批的 `metadata_only` 请求，工具必须已在基线注册表登记。

```text
steerbox approval preflight <config.json> <request_id> <review_run_id>
steerbox approval review <config.json> <request_id> <review_run_id> --credential-source env
```

预检仅做本地准备，跳过凭据、网络和运行历史检查。实际评估请使用新的运行 ID。
评估将注册工具的名称、用途、副作用和风险等级作为观察内容发送给所选模型。
结果必须为 `request_human`，风险摘要限定为 `LOW_RISK`、`HIGH_RISK` 或 `NEEDS_CONTEXT`。
模型调用完成后还要核验请求和响应，业务结果见 `approval_review_completed` 或
`approval_review_failed`。评估保留人工授权状态，不执行工具。
有效的 `HIGH_RISK` 或 `NEEDS_CONTEXT` 在完成事件和 CLI 成功输出中附带
`approval_request_id` 与 `disposition=pending_human`。CLI 中的请求 ID 是 JSON 字符串。
原请求保持 `Pending`，由人工另行决定。此提示仅记录于本地，不主动发送外部通知。
审计写入或状态投影失败时，CLI 返回错误。

## 中转完整性审计与提醒

**已接入的第一项提醒**。观察、只读、受控 Markdown 和审批复核 CLI 收到适配器接受的
模型决策时，比较非空响应模型名和本次请求的 wire 名。不同则在 stderr 提示
`warning=reported_model_differs`，成功输出一次后本次命令不再重复。提醒不展示名称或
正文，不改 stdout、审批、预算或重试条件。合法别名和模型快照也可能触发，请先核对映射。
本地三协议用例见 `real_http_markdown_warns_only_when_reported_model_differs_from_wire`。

对于协议已解析、随后被判定为无效决策或动作的响应，失败证据在内存中保留模型名差异标记，
控制器按同一规则提醒。三协议离线回归见
`real_http_markdown_unmappable_decision_warns_only_on_wire_model_mismatch`。
响应包无法解析、协议层提前拒绝、缺少有效调用摘要或响应模型名时，无法据此判定差异。
stderr 不可写时可能收不到提醒。名称一致也不能证明实际模型身份或最终输入。
控制器写入本次 `model_quality_assessed` 时，仅在观察到差异的情况下附上
`reported_model_differs: true`。可用 `steerbox execution show "$config" "$loop"` 或
`steerbox execution page "$config" "$loop" 0 50` 查看该事件及序号。标记不包含响应模型名。
字段缺失可能来自历史数据、名称一致、模型名未知或评估事件未写入，不能证明上游身份。
旧记录不追溯。多跳审计、别名集合与主代理通知留待后续实现。

目标：利用原有调用自动报告证据差异，不增加模型请求，不向提示词追加探针，不污染缓存前缀。
本地计算、存储和通知仍有开销。先回答“哪里有证据”，再回答“哪里不同”。

### 证据边界

假设路径为 steerBox → 中转 A → 中转 B → 服务商入口 → 模型输入。若 A 或 B 改写消息，
却返回与未改写时相同的响应和用量，两次调用在本机不可区分。因此无独立见证时，
即使模型名称、费用、用量、回复都正常，也只能报告“上游输入未知”。不要让模型复述系统
消息来举证，不把 HTTPS 到第一跳、本机哈希、中转自签日志或模型自述当成最终输入证明。

| 观测点 | 当前实现 | 可用结论与缺口 |
|---|---|---|
| 本机组包 | Chat/Responses 在 `src/provider_adapter.rs` 对准备好的 body 取摘要，发送前重验；`src/anthropic_adapter.rs` 的摘要与发送分别组包 | 可追溯本机请求；不是上游签收证明。先让 Anthropic 也复用同一份冻结字节 |
| 模型标识 | `src/provider_runner.rs` 解析 wire 名；三个协议解析返回的 model；`src/loop_controller.rs` 记录本地模型身份 | 需在丢弃响应元数据前比较，不能从旧账本推断返回模型，也不能用本地别名代替请求名 |
| 用量与结算 | `src/model_economics.rs` 排除冲突计量、统计缓存样本；下节命令可核对事件、调用和外部账单 | 只说明计量是否一致。若账单和响应来自同一中转，不是独立证据 |

### 首批本地提醒（建议）

1. 发送前：按协议把已授权意图和最终请求映射到同一结构，核对有序角色、消息块、工具范围、
   模型和关键选项。显式声明 system 合并等允许的转换；未知映射标不可比较。字节不同但
   仅 JSON 对象键顺序变化不算语义改写。确认本机越出授权范围时在发送前阻止该调用。
2. 接收时：只比较该路由版本冻结的 wire 名与允许的快照别名集合。返回值为空或不可用记未知；
   未匹配记 `reported_model_unexpected`，不能据此认定换模。响应正文始终作为不可信提议，
   本地工具白名单、审批、预算、写入范围和产物验证独立生效。中转不能通过回复授予权限。
3. 对账时：分别提示 token 自相矛盾、用量不完整、缓存不可测、结算缺口。缺字段不是零，
   旧日志归并为未知的值不能反推缺失原因。未给价格表不算中转异常。若做趋势分析，按
   路由版本、协议、模型、模板、输入规模和缓存口径分组，样本不足不报警；峰时价格、分词、
   模板开销、上下文裁剪或缓存失效都可能造成偏差。禁止把 token 差值换算为插入的文本。
4. 提醒投递：拟用独立的 `relay_integrity_observed` 记录调用引用、阶段、证据来源、原因码、
   可比较性和处置。CLI 用 stderr，保留原 JSON；主代理按路由版本和原因去重，首发、升级、
   恢复时通知，重复只累计。缺少回执默认按路由首次提示，不逐请求刷屏。提醒失败可查，
   不回放模型请求，不自动改路由、追加费用、解锁暂停或替代人工审批。其他独立任务可继续。

示例（合成，不是当前 CLI 输出）：

- 提醒：调用 42，响应模型标识不在该路由的允许集合内。请核对快照映射；最终输入未知。
- 信息：调用 43，输入用量已报告，缓存读量不可测。未计为零命中。
- 差异：调用 44，本机出口至独立上游入口之间多一个 system 块；中间跳缺回执，责任方未知。

### 有合作上游时如何定位

对经授权的见证点分别采集入口与转码后出口清单。回执须绑定一次性调用标识、时效、签发者、
观测阶段、路由和转换版本、请求与响应关联、模型、块序号、角色、类型、长度和内容摘要。
本机独立配置可信签发者及有效范围，检查覆盖字段、时效和重复回执。签名证明签发者的声明，
不保证声明属实。设计参考 RFC 9421 §7.2.1–7.2.2；这不是现有中转支持回执的承诺。

只在相同语义和可信范围内比对：用稳定块 ID 或唯一可对齐的有序摘要定位新增、删除、替换、
重排或角色变化；重复块或无法逆转的协议转换标为不确定。相邻观测点缺一端时只能报告区间，
不能归责某一跳。服务商入口相同也不证明内部模板或模型最终输入相同。需要硬保证的任务应
预先限定可信路线，无合格路线时仅挂起相关任务并请人工决定，不能事后靠提醒撤回已发送内容。

默认不落正文、原始响应、任意上游标识、请求头、完整 URL 或密钥；短文本逐块裸哈希也可能
泄露内容，区段比较在内存中做，持久层仅保留脱敏差异。精确到字句须有两端获授权的原文视图，
仅本地临时比较，不回送给其他模型，不发送到聊天通知。只有摘要时无法还原被插入的文字。

### 离线验收门槛

用本地 fake transport 和合成回执覆盖三协议：合法别名和转码、仅键顺序改变、增删改及重排、
多跳缺口、签发者不可信或回执过期、完全相同的可见响应、用量冲突、缓存未知与明确零命中。
断言：无见证时不报“已验证无篡改”；有差异时给出区间和可证实的最小粒度；正常请求仍一次、
本机拒绝零次、通知失败不重发、正文不出现在日志与提醒中，成功判定和原始计费记录不被改写。

## 中转成本与缓存计量

先在停止写入后运行 `steerbox model-call coverage <config.json>` 核对事件、成功和失败调用日志。
只读查询不创建缺失文件，只输出计数。新事件使用显式调用 ID，旧事件按 Loop ID 和完整步骤 ID 关联。

用 `steerbox model-call coverage <config.json> --by-task` 定位缺口。返回按 `task_run_id`
升序排列的数组，每行的 `coverage` 包含与汇总相同的九项计数。无法归属的历史事件归入
首行 `task_run_id: null`，空历史返回空数组。跨任务重复调用 ID 仍拒绝输出。
与按任务用量查询一样，任务 ID 不符合公开标识规则时拒绝整个分组输出；默认汇总不展示 ID。
与 `usage --by-task` 按任务 ID 核对时保留只有启动事件的任务；没有用量行不代表费用为零。

- `resolved_started_calls` 为可识别的启动数，等于 `matched_success_calls`、
  `matched_failure_calls` 和 `started_without_record` 之和。启动不能证明已发包或计费。
- `record_without_start` 和 `terminal_without_start` 分别统计缺少启动的记录与模型终态。
  `started_without_model_terminal` 表示缺少模型完成或失败事件，可能已有费用记录，例如动作验证失败。
- `audit_write_failures` 是事件明确报告的写入失败数；`unclassified_legacy_events` 包含无法归类的
  历史或非 resolved 模型事件。各类缺口可能重叠，不要相加。重复调用 ID 或关联身份冲突会拒绝输出。
  空历史或缺口为零不能证明账单完整。

在停止写入后，用 `steerbox model-call failures <config.json> --by-task` 查询失败原因。
结果依次按任务运行、供应商、端点、模型、失败阶段和失败类别分组排序，`count` 为组内调用数。
例如 `provider_invocation` 下的 `timeout` 表示调用超时，供应商是否收费仍需查账。
查询只统计已落账的失败调用。空数组不保证任务成功，事件与账本缺口需另用
`model-call coverage` 检查。两份账本内或跨账本重复调用 ID 会使整份查询失败。

在已停止写入的项目上运行 `steerbox model-call usage <config.json>` 查看调用与缓存统计。
需要估价时追加 `--prices <call-prices.jsonl>`，每个有历史报价的调用写一行，例如

```json
{"model_call_id":"call-loop-preview-step-1","price":{"identity":{"provider_id":"synthetic-relay","endpoint_id":"foreground:relay-chat","model_id":"relay-chat"},"input_usd_per_million":2,"output_usd_per_million":3,"cache_read_usd_per_million":1}}
```

命令只读成功和失败日志，不加写锁，两个文件之间没有原子快照。每组返回 `identity`、
`usage` 和 `unpriced_calls`。缺少报价或用量的调用保留在总数中。成功调用数不能用作
成功任务数，估价也不能代替中转商结算账单。重复调用 ID、重复报价 ID 或匹配时身份冲突均拒绝输出。

追加 `--by-task` 可按项目内的 `task_run_id` 归集费用。任务行的 `models` 保留各模型明细，
`usage` 汇总所有已记录调用，包括失败重试和模型切换，并按合计样本重新计算缓存命中率。
`usage.estimated_usd` 是已计价调用的小计。只有全部已记录调用都可计价时，
`complete_estimate_usd` 才有值。根任务的验收结果、未落盘的调用、账单和非模型费用
仍需单独对账，才能计算每个成功交付的实际成本。

核对中断、重试或跨模型修正的费用时，建议同时检查事件和调用记录。

```bash
steerbox model-call usage "$config" --by-task --reconcile --prices call-prices.jsonl
```

每行增加与 `coverage --by-task` 一致的 `coverage`。缺开始事件、终态事件或调用记录，
审计写入失败、旧事件无法分类，都会使该任务的 `complete_estimate_usd` 为 `null`。
无法归属任务的事件单列为 `task_run_id: null`，此时所有任务只报告小计。
仅有事件的任务也会显示，`models` 为空，记录数为零不代表免费。
例如首笔估价 2 美元，备用模型仅有开始事件，已知小计仍为 2 美元，完整估价未知。
三个日志分开读取，运行中出现缺口应在任务停止写入后复查。证据冲突时命令拒绝输出。

### 按调用核对结算明细

在已停止写入的项目上，可将已核实的中转商结算明细与上述估价并排查看：

```bash
steerbox model-call usage "$config" --by-task --reconcile --bills call-bills.jsonl --prices call-prices.jsonl
```

`--prices` 可省略。`--bills` 要求同时指定 `--by-task --reconcile`。命令不联网、不导入数据库，
也不验证账单来源。调用者须先将本项目的最终费用按调用归并成非空 JSONL，每次调用一行，例如：

```json
{"schema_version":1,"bill_line_id":"relay-a:line-72","model_call_id":"call-loop-preview-step-1","task_run_id":"task-preview","identity":{"provider_id":"synthetic-relay","endpoint_id":"foreground:relay-chat","model_id":"relay-chat"},"amount_usd_nanos":1250000}
```

每行及其 `identity` 必须为具名 JSON 对象；拒绝空白行、位置数组、重复字段及额外字段。
金额和分组小计为非负 64 位整数纳美元，例中为 0.00125 美元。只接受已归并的美元净费用，不做汇率换算或按
Token 猜测费用。供应商未确认是否收费时，**不要填零**，应省略该行。费用为零也要有明确依据。
明细 ID 和本地调用 ID 在该文件中分别唯一；任务、供应商、端点和模型须与本项目成功或失败
账本匹配。不得仅凭模型名或时间猜测调用关系。未知调用、重复、矛盾、金额越界或累计溢出时
拒绝整份报告。输入仅用脱敏的关联标识和金额，不要附带原始发票、凭据或对话正文。

不传 `--bills` 时不输出 `billing`。任务和各模型行的 `billing` 与 `usage.estimated_usd` 独立。`billed_calls` 和 `unbilled_calls`
只统计已有调用记录；只有事件的缺口见 `coverage`。`subtotal_usd_nanos` 是已匹配金额的小计，
无明细为 `null`。`complete_usd_nanos` 还要求本行所有记录均有明细、所在任务事件对账完整，
且没有无法归属任务的事件。即使金额完整，也只覆盖所提供的模型调用证据，不表示根任务成功，
不包含人工、CI 等非模型开销。不得把任务行与下属模型行重复相加。

写入前发现 Markdown 草案含断链时，`markdown_draft_rejected` 记录断链数。
成功调用账本写入后，`model_call_draft_rejected` 通过 `draft_rejection_sequence`
引用该证据，随后记录 `step_failed`。此调用计入 `matched_success_calls` 和费用，
工具执行次数为零。判断任务交付还需单独验证最终产物。旧历史缺少该调用终态时，
仍计入 `started_without_model_terminal`，不能仅凭断链事件补齐完整估价。

写入后，若验证工具明确报告断链，模型响应仍是一次有用量的调用，但开发任务失败。
`model_call_verification_failed` 记录调用身份及 `verification_failure_sequence`，后者引用
同一步骤的 `model_action_failed`（`phase=verification`、`verification_failure=missing_local_links`、
断链数为正整数），不是验证工具完成事件的序号。调用记录须为 `verification_status=failed`、
`error_class=verification_failed`、两次工具调用。`matched_success_calls` 表示对上了模型响应账本，
不表示产物合格；修正时原调用的用量和费用不能抹掉。工具出错或验证结果无效不生成此终态。
旧历史无此事件时保留缺口，不修改旧账本，不凭费用完整性授予重试或恢复权限。

`bash scripts/verify_local_install.sh --committed` 和 `--release-package` 两种模式均从同一提交提取程序、
模板和测试，要求指定测试恰好通过一次并输出六个安装复验标记。也可用以下命令单独复测。
请求由测试进程在本机回环发送，同版本安装程序只读核对产物与账本，不验证远端接入。
每种方向首稿断链、备用模型修正，写入一次。安装版核对产物检查点、验证事件序号和零断链后，
测试方才将此任务列为一份合格交付。两次调用的合成估价为 0.000017 美元。
只给修正调用的 9,800 纳美元账单时，有小计但无完整费用与交付单价。再给首稿 6,700 纳美元账单后，
两次调用的合成结算额为 16,500 纳美元，分母为 1。每次对账后核对项目文件未变。

```bash
STEERBOX_TEST_INSTALLED_BIN="$(command -v steerbox)" cargo test --offline --locked \
  --bin steerbox cross_protocol_draft_correction_writes_once -- --nocapture
```

### DeepSeek 思考模式与中转计量

当前 Chat 请求省略 `tools`，按 `content` 解码受控动作，忽略响应中的 `reasoning_content`。
只含推理字段的回复不能替代决策，非空原生 `tool_calls` 仍被拒绝。当前未实现原生工具续轮。
合成 SSE 测试逐片检查 `delta` 和 `message` 中的原生工具调用、旧式函数调用与拒绝字段，
任一违规片段使整轮输出失效。解析器只保留 `stop` 或 `length` 结束标记并要求收到 `[DONE]`。
`length` 仍表示截断。生产 HTTP 入口尚未启用流式请求。
按 [DeepSeek 思考模式协议](https://api-docs.deepseek.com/guides/thinking_mode)，
未带 `tools` 可省略历史推理。带 `tools` 的思考模式需要完整回传全部历史助手轮次的原始推理字段，
包括没有实际调用工具的轮次。不能仅根据上一条回复是否包含 `tool_calls` 来决定。

后续接入原生工具时，按协议、供应商、端点、模型和会话绑定续轮数据，保留原始工具调用 ID、
结果顺序和协议要求的字段。只在对应会话的私有通道传递，禁止用推理正文生成工具指令、
公开日志或跨模型记忆。切换后端时重新构建获准的任务上下文。恢复缺少必要字段时提示重新开始，
禁止伪造推理或自动重发可能计费的请求。验收需覆盖连续工具调用、流式分片拼接、压缩、重启和换模型。
可参考 [OpenCode 问题记录](https://github.com/anomalyco/opencode/issues/24190)
和 [RockyCode 的对照评测](https://github.com/cicialgo/rockycode)。让评测复用实际执行循环，
对同一组任务固定输入、验证器、上下文起点和预算，每次只改变一个策略变量，
比较验证成功率、耗时、重试与每个成功任务的实际账单。缺失账单时单列估价覆盖率。

依据 [Chat 计量字段](https://api-docs.deepseek.com/api/create-chat-completion)，
`completion_tokens_details.reasoning_tokens` 为输出细分，预算和估价只统计 `completion_tokens` 一次。
非流式 Chat 和 Responses（`output_tokens_details.reasoning_tokens`）分别从各自的明细提取数字，
在成功或保留用量的失败记录中以可选 `reasoning_tokens` 保存，旧记录缺失时不补零。
旧版严格读取器可能拒绝带新字段的记录，升级前保留账本快照，不要让新旧版本共写。
`steerbox model-call usage "$config" --by-task` 的任务和模型均可显示 `usage.reasoning`：
`measured_calls` 是有可信分项的调用数，`reasoning_tokens` 与 `output_tokens` 是同批样本的推理与总输出。
明确零值进入样本；缺少输出、推理分项重复、非法或大于输出、总量冲突时不采样。没有样本时省略整个对象。
仅当样本输出合计大于零时才可计算推理占比。该比例不代表有效工作量或任务成功率，
不能把剩余输出直接当成有用 Token；应与独立验证结果、失败重试、耗时和实付账单一起比较。
Chat 已报命中量且提供非空 `prompt_cache_miss_tokens` 时，检查未命中量为非负整数、相加不溢出，
且两者之和与已报 `prompt_tokens` 一致。异常时缓存读取量未知，保留输入、输出和总量。
未命中量不计作写缓存，不用于倒算缺失命中量。计数自洽无法证明中转实际转发的内容或上游账单。

### 用量与缓存统计

- `model_economics::usage_by_model` 按 `(provider_id, endpoint_id, model_id)` 汇总成功和失败调用，
  拒绝重复的 `model_call_id`。Chat 支持 `prompt_tokens_details.cached_tokens` 和中转字段
  `prompt_cache_hit_tokens`，两者冲突时读缓存量未知。Responses 读取 `input_tokens_details.cached_tokens`。
  Responses 的 `usage` 仍要求输入和输出计数。中转省略 `total_tokens` 或返回 null 时，
  总量保持未知，已报告的输入、输出与有效缓存读取量仍可用于成功记录和生成拒绝证据。
  Chat 和 Responses 若输入输出之和溢出、与已报总量不符，或仅有的分项大于总量，
  则 `ProviderUsage::has_token_conflict()` 返回真。原始计数保留，预算仍按分项结算。
  成功和失败账本在有上报总量时保存 `reported_total_tokens`。缺少该字段的旧记录仍可读。
  冲突调用计入调用次数，排除在计价与缓存样本之外。任务与模型各自的
  `usage.token_conflict_calls` 仅在存在冲突时显示。其他调用保留已知小计，
  受影响任务的 `complete_estimate_usd` 为空。未报告总量的历史无法事后核对总量。
  Chat 返回空 `choices` 或普通结束时缺少消息正文，已解析的用量随
  `provider_invocation / response_parse` 写入失败账本。
  Chat 和 Responses 的结构解析失败时，独立提取用量允许 `total_tokens` 缺失或为 null，
  保留无歧义的合法分项，重复键、非法主计数或冲突仍阻止该提取。计量恢复不会接受失败响应中的动作。
  Responses 观察结果提供有效总量时允许省略输入或输出分项，分项显式空值和错误类型仍拒绝。
  受控执行收到动作提案且用量对象缺分项时，拒绝动作并将已知计量写入失败账本。
  总量单独保存，不反推缺失分项。严格预算以 `UnknownUsage` 阻止后续发送，
  缺输入分项的调用不参与缓存命中率计算。
  Messages 的总输入包含普通输入、缓存读取和缓存写入。非空畸形分项或加总溢出使总输入未知。
- 按调用命中率的分母是具有有效总输入和缓存读取量的调用数，显式读取零计为未命中。
  按 Token 命中率用同一批样本的缓存读取量除以总输入 Token 数。无可用分母时返回空值。
  报告同时给出样本数和有报价的调用数，方便判断统计覆盖率。
- 用 `steerbox model-call usage "$config" --by-task` 对比任务总计和各模型的 `usage.cache_writes`。
  `measured_calls` 统计同时有有效输入总量和缓存写入量的调用，包含失败调用和明确的零写入。
  `write_calls` 只计正写入，`write_tokens` 和 `input_tokens` 是这批已测调用的写入量与总输入量。
  两者不能再相加。已知读写之和超过输入、输入输出计数冲突的调用不进样本。没有有效写入样本时省略该对象。
  当前 Chat、Responses 不提供写入计量。Messages 若报告普通输入 3、写入 5、未报告读取，
  该次总输入按 8 统计，写入量为 5，不计入读取命中率的分母。读写样本可能不同，不能相减推算未命中量，
  也不能仅凭写入量判定换模导致的额外费用。
- 报价由调用方按同一三元组提供，单位为 USD／百万 Token。估价需要已知总输入和输出，按普通输入、
  输出、缓存读取和缓存写入分项计价。对单个缓存分项，数量和费率都缺失时沿用普通输入费率；
  报了费率但数量未知，或有正数用量却缺费率时，该调用不纳入估价。结果适用于给定报价下的估算，
  `estimated_usd` 仅为 `priced_calls` 的小计。相同身份的历史记录统一套用传入价表，
  改绑中转或上游时应分配新的本地 ID，费率变更时应按生效期分批传入记录与报价。
- 如有逐次历史报价，使用 `usage_with_call_prices`，由宿主按 `model_call_id` 提供当次费率。
  同一模型可跨费率汇总。缺少当次费率仅统计用量，报价身份与调用三元组不一致时拒绝整份报告。
  当前运行时尚未自动保存费率快照。
- `route_with_cold_cache_quote` 用调用方提供的预估输入和输出按缓存零读取、零写入报价。
  未能匹配完整三元组的 profile 不参与选择。`RouteRequest.budget_limit` 在此入口以 USD 为单位，
  既有路由规则仍检查能力、风险和隐私并综合评分。预算只约束单次报价，额外缓存写费和多次调用可使
  实际费用超过报价。该入口目前供宿主库调用，CLI 运行仍按显式 `model_id` 选取。

### 每份验收合格交付的模型成本

在项目停止写入后，使用外部独立验收方准备的交付清单生成只读报表。核算实付金额时另提供按调用归并的账单。
这是 JSON 增量扩展。原有模型列表和 `--by-task` 的任务及模型行也可能增加 `usage.tokens`，
严格拒绝未知字段的消费者需要同步更新。仅对同时报告输入和输出且主计数无冲突的调用求和，包含失败调用。
`measured_calls` 是配对样本数，`input_tokens` 和 `output_tokens` 是同批样本小计。
零值参与统计，缺分项不补零，无配对样本时省略该对象。推理已包含在输出中，缓存读取已包含在输入中。

```bash
steerbox model-call usage "$config" --by-task --reconcile --deliveries deliveries.jsonl
steerbox model-call usage "$config" --by-task --reconcile --bills call-bills.jsonl --deliveries deliveries.jsonl
```

`deliveries.jsonl` 必须是非空的严格 JSONL 文件。每个委托任务占一行，列全该委托的初次运行、
重试、审批和子任务等所有运行 ID。以下合成清单包含两份委托，第一份经历两次运行。

```jsonl
{"schema_version":1,"delivery_id":"job-a","task_run_ids":["run-a","run-b"],"outcome":"accepted","evidence_ref":"check-a"}
{"schema_version":1,"delivery_id":"job-b","task_run_ids":["run-c"],"outcome":"failed","evidence_ref":"check-b"}
```

`outcome` 仅允许 `accepted`、`failed`、`cancelled`、`pending`。每行必须提供非空的
`evidence_ref` 和非空的 `task_run_ids` 列表。清单必须恰好覆盖当前项目对账中所有已归属的
任务运行 ID。漏项、未知 ID 或重复使用交付 ID、证据标识、运行 ID 都会导致整份报表被拒绝。
交付 ID 和证据标识使用项目的安全标识符格式，最长 128 字节，不含斜杠。仅有预取消等
未进入调用对账的运行无法单独列入。全项目报表只适合比较任务范围和验收标准一致的样本。

指定 `--deliveries` 时，输出为 JSON 对象。`tasks` 保留原任务数组，`delivery_cost` 汇总交付结果。
有 `--bills` 时，`cost_basis` 为 `submitted_model_call_bills`，金额只代表调用方提交并与本地
调用对账的模型账单。没有 `--bills` 时仍输出各类交付结果的数量、Token 和缓存
测量结果；`cost_basis`、总实际费用、每成功交付实际成本及逐份实际金额均为 `null`。
任务与模型行在无账单时省略 `billing`。`--prices` 只能提供本地价目估算，不能替代交付账单。
`accepted_delivery_costs` 按清单输入顺序，仅列出 `accepted` 交付；每项提供其关联 TaskRun 数和自身完整模型账单金额。
任一关联 TaskRun 缺少完整账单时，该项金额为 `null`。此金额包含关联运行中的失败调用与重试。
假设三个运行的完整对账金额依次为 80、70、50 纳美元，失败委托的 50 纳美元也计入总额。
两份委托中有一份验收合格，预期的 `delivery_cost` 字段如下。

```json
{
  "outcome_source": "external",
  "cost_basis": "submitted_model_call_bills",
  "deliveries": 2,
  "accepted": 1,
  "failed": 1,
  "cancelled": 0,
  "pending": 0,
  "complete_usd_nanos": 200,
  "per_accepted_delivery": {"usd_nanos": 200, "divisor": 1},
  "accepted_delivery_costs": [
    {"task_run_count": 2, "complete_usd_nanos": 150}
  ]
}
```

总额只累加已完整对账的任务行，包含失败和取消产生的费用。下属模型行不重复计入。
累加溢出时拒绝生成报表。`per_accepted_delivery` 是整批总费用除以验收合格委托数的均摊值，不代表某份交付自身费用；逐份金额见 `accepted_delivery_costs`。

- 存在无法归属到任务运行的事件、缺失事件或缺失账单等金额不完整的情况时，
  `complete_usd_nanos` 和 `per_accepted_delivery` 均为 `null`。
- 金额完整且仍有 `pending` 委托或验收合格数为零时，保留总额，`per_accepted_delivery` 为 `null`。

`delivery_tokens` 汇总全部委托已落账的调用，包括失败、取消和重试产生的记录。
无法据此发现未落账的上游消耗，也不能将调用次数当作重试次数。用 `measured_calls` 与
`recorded_calls` 比较计量覆盖率。无样本时输入输出为 null，部分覆盖时只展示配对小计。
事件对账完整且所有调用均有配对样本时 `complete` 才为真。此时若至少一份交付合格且无待定结果，
`per_accepted_delivery` 给出 `input_tokens`、`output_tokens` 两个分子和共用的合格数 `divisor`。
账单和 Token 的完整性分别判定，缺账单仍可计算完整的 Token 比值，缺计量仍可展示完整对账金额。
比较模型时固定任务集和验收标准，分别观察每份合格交付的输出量、金额及实测耗时。
多模型协作的合格数属于团队，不能给每个参与模型各记一次成功。高峰价格应取对应时段的账单，
不对已包含费率变化的金额再次乘系数。

调用方负责核实验收方的独立性、证据和交付结论。报表无法自动证明交付成功。
输出不回显输入文件路径、证据标识或 `delivery_id`。查询不写入历史，也不改变授权。

## steerBox 的统一抽象

统一层只承诺以下语义：

- `ResolvedPromptPack`：已绑定的 provider、endpoint、model、prompt contract 和消息摘要。
- `ResolvedModelAdapter`：一次 resolved invocation，返回严格的 decision/action envelope 和 secret-free usage/error metadata。
- `ProviderTransport`：Chat/Responses 共享的 bearer HTTP transport 边界；wire 编解码由显式协议分别选择。
- 独立 transport/adapter：协议有独立认证、消息结构、工具调用、流式事件或错误分类时使用。
- `ModelCallStore`：只保存 binding、hash、usage、finish reason、错误分类和 lineage，不保存 credential 或原始正文。

统一层不应抹平：

- tool call / function call / content block / item 的结构差异；
- streaming event、断点续接、取消和后台任务语义；
- prompt cache、上下文缓存和 provider-specific system/developer 规则；
- credential header、签名、租户和区域选择；
- provider 错误类别、重试条件和计费单位。

## 实施优先级

### Phase 1

- 保持已通过的单一第三方 Chat 纯观察/只读工具 live 验收，以及 2026-12-28 Responses/Messages
  受限纯观察 live；真实写入及其它后端单独验收。
- 保持 Anthropic Messages 独立 adapter；当前 fake/injected bounded Markdown 覆盖不等于 live
  验收；已有受限纯观察 live，不覆盖原生工具、流式或 Markdown。
- 保持显式 endpoint protocol 分派；进一步补足逐能力声明和验证，不在运行时用 provider 名称或 URL 猜协议。
- 增补受限 `openai-responses`：无原生工具、非流式、无续接，复用已有 decision/action、只读与 Markdown controller 门禁；固定 effect 可用，自动 effect upgrade 仍仅限 Chat。
- 纯观察入口支持显式指定一至两个备用模型，共用总期限；受限 Markdown 断链草案可按授权切换备用模型修正一次。
  这些跨协议路径不是通用自动换模或原生工具会话迁移。暂不实现 Gemini 原生、Bedrock 或 Realtime。
  Responses/Messages live 验收分别记录，不以离线通过代替。

### Phase 2

1. 扩展已完成的受限 `openai-responses`：另立 SSE、原生工具调用、推理 item/continuation 合同及验收；不得将其视为当前已经支持。
2. Gemini 原生 adapter：独立 contents/parts、工具和安全设置映射。
3. Bedrock adapter：独立 credential/signing boundary 与模型族 schema。
4. Provider capability matrix：声明 `chat`, `responses`, `tool_call`, `stream`, `cache`, `resume`, `vision`, `audio` 等能力；路由只能选择声明并通过 fixture 验证的能力。
5. Realtime/语音协议和 A2A/MCP runtime：另立 Phase 2+ 设计，不塞入当前同步 model-call contract。

## 明确禁止

- 不把 OpenAI Responses API 的 item/tool/status 直接序列化成 `messages`。
- 不把 Anthropic、Gemini、Bedrock 的认证方式伪装成 OpenAI bearer header。
- 不因为一个中转平台声称“OpenAI 兼容”就自动允许工具、流式、缓存或 JSON schema。
- 不把 fake transport、localhost fixture 或 adapter 编译通过当成 live provider 验收。
- 不在 provider adapter 内读取、打印、持久化真实 credential；只传递 opaque `auth_ref`。
