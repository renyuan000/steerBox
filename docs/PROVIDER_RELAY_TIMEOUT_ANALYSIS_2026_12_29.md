# big-model 中转延迟、超时与质量度量分析（2026-12-29）

## 观测数据

本分析来自本轮 4 个隔离 live project 的 `model-calls.jsonl`、`model-calls.failures.jsonl` 和
`model_quality_assessed` 事件；均为 `relay` / `openai-compatible-chat` /
`deepseek-v4.1-flash-1017`，endpoint `https://big-model.smart-agi.com`。

成功调用延迟（11 次已完成调用）：3552、5357、5663、5795、5831、6032、6778、15373、15708、23145、
27981 ms。min 3.6s、median 6.0s、p90 23.1s、max 28.0s。最终成功 project 的 6 次调用为
5.4s–28.0s，全部 finish_reason=stop。

失败尝试：

| project 后缀 | 失败阶段/类别 | 从开始到失败 | 说明 |
| --- | --- | ---: | --- |
| 124923 | provider_invocation / timeout | 30.0s | 当时 source workflow 客户端超时还是旧 30s |
| 125650 | provider_invocation / transport | 32.0s | feedback1 调用；客户端已改为 120s |
| 125834 | provider_invocation / transport | 18.1s | proposal2 调用；客户端已改为 120s |

最终成功前在两次 model burst 之间等待 90s；随后 proposal2/feedback2 均成功。最终 project 的
6 次调用 latency 为 15.4s、6.0s、28.0s、15.7s、5.4s、6.8s。

端点小请求探测：`POST /v1/chat/completions` 返回 HTTP 200，约 2.3–2.4s；响应头显示
`server: cloudflare`，未见 `retry-after`/rate-limit 头。

## 结论

- 不是“一直很慢”：典型请求 3.5–6.8s，重任务 15–28s；但尾部接近 28s。
- 30s 失败明确发生在旧 **客户端** 30s timeout 上，不是已证的官方 server timeout。
- 后续 32s/18s 的 `transport` 失败发生在我们已把客户端 timeout 增至 120s 之后，不能简单归因于
  “官方 30s 超时”；可能是中转/上游连接重置、网关、限流或瞬时故障。当前 failure record 没有保存
  HTTP status/retry-after，无法进一步区分。
- 因此无法从客户端日志确认 third-party 官方超时；只能确认本客户端需要高于实测尾部的 timeout。
  90s burst 间隔与成功同现，提示可能受中转限流/并发影响，但样本量不足以证明。

## 现有质量度量机制

- 每个 `ModelCallRecord` 记录 provider/endpoint/model、latency_ms、input/output/reported/reasoning
  tokens、finish_reason、tool_call_count、verification_status、error_class、streaming，当前
  `estimated_cost` 为 null。
- 已新增只读 `steerbox model-call reliability <config.json> --by-task`：按 task/provider/endpoint/model
  汇总成功/失败调用、latency 样本/未测量数、nearest-rank p50/p90/p95/p99/max 和 failure stage/class
  计数；只读现有日志，不联网、不重试、不修改。样本数较小时 p99 仅作描述，不作为稳定分位或官方
  timeout。
- 另有只读 `steerbox model-call timeout <config.json> --by-task` 预览：仅当成功延迟样本 ≥30 时按
  `p95*1.5` 给出增加建议，绝不降低 profile 固定值，并报告 insufficient/sample/profile 原因；它不是
  运行时自适应，不自动应用或重试。

- `model_quality_assessed` 事件带 `QualityAssessment`（status/signal）和 `measurements`：
  model_call_id、latency、tokens、no_progress_steps、same_action_repetitions、truncation 等。
- `steerbox model-call usage <config> --by-task`：按 task/model 汇总成功/失败调用、tokens、cache、
  reasoning、可定价/未定价和估算成本（本轮 `priced_calls=0`、`estimated_usd=null`）。
- `steerbox model-call failures <config> --by-task`：按 task/provider/endpoint/model/stage/class
  聚合失败次数。
- `QualityObservation`/`QualitySignal` 已有 ProviderTimeout/ProviderUnavailable/
  LatencyBudgetExceeded 等路由信号；当前是 metadata-only 质量评估，不是供应商 SLO，也没有自动
  paid retry 或 percentile 汇总命令。

## 建议与中转站协调项

1. 向中转站确认：网关/上游模型 timeout、最大请求时长、streaming/非 streaming 超时、并发/限流、
   429/5xx 与 Retry-After、异常断连的日志与 request-id。
2. 客户端单次 timeout 设为大于中转/上游最大超时并留余量；当前 source workflow 已用 120s，
   现已支持可选的 per-profile `timeout_ms`（1..=300000ms），source workflow 未配置时回退 120s，
   普通 provider 路径未配置时回退 30s；`--total-timeout-ms` 仍是单独的共享总预算。
3. 不自动重试收费调用；由宿主按 failure class/Retry-After 明确重试和预算；保留每次失败前缀。
4. 增加 provider 可靠性报告：p50/p90/p95/p99 latency、timeout/transport/429/5xx 比率、输入/输出
   tokens、finish_reason、按 endpoint/model 分组；保存 HTTP status/request-id（不保存密钥/原文）。
5. 在正式 live 链前做一次廉价/无付费健康探测；重任务之间给 burst 间隔或并发上限，避免被中转限流。
6. 真实账单/价格仍由外部 billing 文件核对；本项目的 `estimated_cost=null` 不能当作费用证明。

本分析不改变 Phase 1 验收结论；它只把本轮观测、已存在度量与待协调边界固定下来。

## 自适应超时策略建议（规范边界）

规范性 Phase 1 边界见 [ADAPTIVE_MODEL_ROUTING_AND_QUALITY_POLICY_2026_10_20.md](ADAPTIVE_MODEL_ROUTING_AND_QUALITY_POLICY_2026_10_20.md) 和
[PHASE_1_CONTRACTS.md](PHASE_1_CONTRACTS.md) 的 provider client-deadline 章节；本文只是观测与论证，不单独构成合同例外。

- Phase 1 默认：固定 per-profile `timeout_ms` + 待实现的只读可靠性报告；自适应 resolver 默认关闭，
  只有显式 opt-in 且通过审核后才可启用。当前 source workflow 的单次请求 floor 不应低于已知成功尾部
  （本轮为 28s，当前配置 120s），不能以 30s 作为默认 floor。
- `client_timeout_ms` 是单次请求 deadline；`--total-timeout-ms` 是 fallback/recovery 的总预算，两者
  必须分开配置、分开审计，不能从成功延迟分位推导总 deadline。
- 统计键：`provider_id + endpoint_id + model_id + protocol + streaming`（必要时粗粒度 `agent_role`），
  不使用 prompt/task 内容或 project/task/task_run/loop/attempt 身份。
- 只有成功完成且未被客户端 deadline 截断的调用进入延迟样本；timeout/transport/429/5xx 只记失败或
  右删失计数，不作为正常延迟，也不能因失败率自动抬高 timeout；样本不足时回退固定配置。
- 小样本不能伪装为稳定 p99：本轮 11 次成功调用仅适合描述性观测；建议 p95 至少 n≥30、p99 至少 n≥200。
  自适应默认不做仅由成功分位触发的降低；降低需要多窗口稳定、无 timeout/transport、冷却和显式门槛。
- 全局 metadata store 只能使用字段 allowlist 投影（provider/endpoint/model/protocol/streaming、成功
  延迟分位、计数、失败类别、HTTP status、客户端 deadline、删失标记），不得复制完整
  ModelCallRecord/FailureRecord；不得保存 prompt、项目/任务内容、project/task/task_run/loop/attempt
  标识、auth_ref/凭据、完整 endpoint、认证头、原始 request-id 或原始日志。
- 解析出的 timeout 必须在准备/预检阶段冻结，进入授权摘要/审计 metadata（timeout_source、值、policy
  version、样本数、分位、删失和回退原因），运行中不随统计变化；显式配置/CLI 覆盖优先；不得自动重试
  收费调用，也不得改变 model/provider/endpoint/auth/route/effect 选择。
