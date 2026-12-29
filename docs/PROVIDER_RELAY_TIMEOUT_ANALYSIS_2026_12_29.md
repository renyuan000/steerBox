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
   但应做成可配置的 profile/CLI 值，而不是固定常量。通用 provider 的
   `--total-timeout-ms` 与 source workflow timeout 需要口径一致。
3. 不自动重试收费调用；由宿主按 failure class/Retry-After 明确重试和预算；保留每次失败前缀。
4. 增加 provider 可靠性报告：p50/p90/p95/p99 latency、timeout/transport/429/5xx 比率、输入/输出
   tokens、finish_reason、按 endpoint/model 分组；保存 HTTP status/request-id（不保存密钥/原文）。
5. 在正式 live 链前做一次廉价/无付费健康探测；重任务之间给 burst 间隔或并发上限，避免被中转限流。
6. 真实账单/价格仍由外部 billing 文件核对；本项目的 `estimated_cost=null` 不能当作费用证明。

本分析不改变 Phase 1 验收结论；它只把本轮观测、已存在度量与待协调边界固定下来。

## 自适应超时策略建议（下一实现边界）

可以在不自动重试收费调用的前提下学习供应商延迟特征，但不能把所有失败都当成延迟样本：

- 统计键：`provider_id + endpoint_id + model_id`（必要时再加 protocol/agent_role；不要用 prompt/task 内容做身份）。
- 成功响应才进入延迟样本；timeout/transport/429/5xx 单独计数，不能把被客户端截断的耗时当作正常延迟，否则会形成“超时越严重、timeout 越大”的错误反馈环。
- 使用滚动窗口（例如最近 64 次成功调用）的 p50/p90/p95/p99，样本不足（例如 <8）时使用固定配置值；超时值
  `clamp(max(配置 floor, p99 × safety_factor), floor, cap)`，建议 floor 30s、cap 300s、safety_factor 1.5。
- 只在窗口完成或连续 N 次成功样本后更新；设置迟滞/冷却，避免 jitter；降低值不得低于配置 floor，升高不得
  掩盖持续失败；高失败率/429 单独告警，不自动抬高 timeout。
- 当前 `ModelCallStore` 是项目内数据；跨项目供应商学习需要独立的全局延迟/可靠性 metadata store（只存
  provider/endpoint/model、延迟分位、计数、失败类别，不存 prompt、项目内容或凭据），不能让一个项目的
  log 静默成为另一个项目的授权或数据来源。
- 解析出的 timeout 应在调用前记录为可审计运行边界（至少进入 trace/quality metadata；不得伪造为供应商
  官方 timeout），且仍由宿主显式设置/覆盖。
