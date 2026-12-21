# 纯观察 Provider CLI

日期：2026-11-30；实施基线 `8cbf27b`。承接已交付的纯观察恢复库入口，
本片不扩展工具/文件权限，不进行真实或付费模型调用。

## 合同与方案选择

保留 `loop provider` 默认单次调用；通过同一入口的显式选项启用一次恢复，
而不默认隐式重试或增设重复的 retry 子命令。三种方式中选择显式选项，
使额外调用授权清楚，普通调用行为和错误白名单保持不变。

```text
steerbox loop provider <config.json> <project_id> <goal_id> <loop_run_id> <task_run_id> <model_id> <objective> <observation> [--credential-source env] [--recover-once --total-timeout-ms <1..120000>]
steerbox loop preflight-provider <与 provider 相同的参数>
```

- `--recover-once` 与 `--total-timeout-ms` 必须同时提供；只接受十进制整数
  1..120000，选项顺序任意，不允许重复、缺值、未知选项或行内凭据。
- 选项全部验证后才加载配置。默认 credential source 仍未配置、fail-closed；
  只有显式 `--credential-source env` 才使用既有环境引用解析器。
- Chat/Responses/Messages 均按 `endpoint_protocol` 分派，不探测域名或自动改协议。
  本轮核查发现原普通纯观察 `run_with_resolver` 只构造 Chat transport，导致 Messages
  虽可 prepare，实际不接受；在同一路径修复为与恢复入口一致的协议分派。
- 一次恢复只调用 `ForegroundProviderRun::prepare_recovering`，最多两次模型调用，
  共享 controller、预算、Attempt 父链及总期限。不引入工具，不重放副作用，不跨后端切换。
- preflight 仅解析和 prepare，不解析凭据、不构造 HTTP transport、不打开或创建 store，
  不检查历史/可达性。固定输出明确标记这些未检查项，不回显 endpoint/auth/观察正文。
- 执行入口沿用 EventLog/ModelCallStore/StateStore；执行失败仍尝试持久化事件投影，
  但投影失败不能覆盖原执行错误。执行成功而投影失败时必须返回失败，不输出成功摘要。
- 既有历史身份门禁继续生效，重复 loop/task 不可用于重试或覆盖既有运行。
- 普通观察的 Loop ID 不能是 `step-1`；一次恢复另保留 `step-2`。这些名称冲突在
  preflight 即拒绝。恢复执行前还会检查两笔调用 ID 是否已被成功或失败账本占用。

2026-12-21 起，单次观察与显式一次恢复都把 TaskRun、Attempt 和实际扣账写入事件历史。
启用 Token 预算时，可恢复错误的首笔用量在等待重试前写入；未知用量或预算耗尽时不再发送。
第二次尝试保留已失败的父项，使用独立路由与提示包。进程意外中断后，历史可供诊断，
不能据此直接重发或把 `--recover-once` 当成跨进程恢复命令。

限制：preflight 不是运行历史验收、完整路径竞态防护或凭据可用性证明；
输入 objective/observation 仍是用户授权的数据，不能放入密钥或其它禁止外发内容。
本片不交付生产流式、后台 worker、自动续跑、真实写入验收或完整 Phase 1。

## 显式备用模型

`loop provider` 和 `loop preflight-provider` 支持按顺序指定一个或两个备用配置。

```text
--fallback-model <profile-id> [--fallback-model <profile-id>] [--total-timeout-ms <1..120000>]
```

- 使用配置中的逻辑模型 ID。主模型和备用模型必须各不相同，且有文本能力和凭据引用。
  每个模型使用自己的端点、协议、wire model 和凭据引用。选项与 `--recover-once` 互斥。
- 调用者指定备用模型即允许将同一目标与观察发送给对应端点。每次实际发送可能计费。
  只有可重试的限流、超时、传输和上游故障会触发切换。认证失败会停止。
- 一条链共用 TaskRun、Attempt 父链、调用次数和 token 预算。启用严格 reported-token 预算时，
  失败调用用量不明可以阻断下一次发送。共享发送时限默认 120000 ms，日志收尾可在时限之后结束。
- 预检检查主备绑定及 Loop ID。不能使用 `step-1` 或本次已选择的
  `step-1:fallback:1`、`step-1:fallback:2` 作为 Loop ID。预检不读历史；
  正式执行在首次发送前对选中链的调用 ID 检查成功和失败两本账。
- 在可切换失败后、备用尝试创建前生效的暂停或取消会阻止切换。历史保留失败调用的
  证据；每次实际切换都有独立的路由和提示包，重开状态可查看直接父尝试。
  当前跨协议切换通过离线合成测试，真实中转链路和跨进程预算恢复尚待验收。

## 取消纯观察任务

2026-12-14 起，普通单次调用和显式一次恢复都检查事件目录内的
`commands.jsonl`。运行中可从另一个终端提交和查询取消请求。

```text
steerbox command cancel <config.json> <loop_run_id> <command_id> <actor_ref>
steerbox command show <config.json> <command_id>
steerbox execution show <config.json> <loop_run_id>
```

启动前已有的取消命令可阻止首次发送。开启一次恢复后，在重试安全边界前排入的
取消命令可阻止下一次发送。正在执行的 HTTP 调用会继续等待返回。若没有下一个
安全边界，命令可能保持 `pending`。用 `applied` 和执行状态 `cancelled` 确认取消生效。
合成传输测试覆盖 Chat、Responses 和 Messages，见
[取消回归](../tests/provider_response_recovery.rs)。

## 实施与验证计划

1. 新增 `tests/provider_observation_cli.rs`：用独立 `/temp/steerbox/` 合成 runtime，
   真实 binary 验证三协议单次/恢复 preflight、顺序/重复/数值边界、无凭据读取或文件创建。
   先运行并记录新命令尚未实现的失败，再接线。
2. 新增 `src/provider_cli.rs`：集中解析、prepare、离线 preflight、执行及投影；
   `src/main.rs` 只分派并更新 help。用与现有 CLI 相同的私有注入 seam 做 binary 单元测试，
   验证默认一次、故障后成功两次、明确失败一次、三协议和审计/终态，不增加生产 bypass。
3. 修改 `src/provider_runner.rs` 单次 resolver 协议分派；使用合成 resolver 验证 Messages
   不再因 transport 不匹配而停止，失败仍不泄漏凭据；不改变显式 transport API。
4. 专项：`cargo test --locked --offline --jobs 1 --target-dir <外置目录> --test provider_observation_cli`，
   及 `--bin steerbox provider_cli::tests`、既有恢复/CLI/绑定测试。
5. 最终：全量 `cargo test --locked --offline --jobs 1 --target-dir <外置目录> -- --test-threads=1`，
   严格 all-targets Clippy、实际 lib/bin build、fmt/diff；审核实际 diff，更新协议/交付状态后精确提交。

源码由 Git/diff 提供精确回滚；不复制整份项目，不写入全局治理或记忆文件，
不暂存已有的其它文档修改或 Claude 审核报告。最终结果在验证后追加，不以计划代替证据。

## 验收结果（2026-11-30）

- 真实 RED：新 CLI 集成测试首轮 1 通过 / 3 失败，新 preflight 命令不存在、恢复选项未接受；
  调整枚举顺序后独立复现普通 Messages 使用错误 transport，在认证解析前即协议不匹配。
- GREEN：真实 binary 集成 4 项通过；覆盖三协议普通/恢复预检、严格参数边界、无凭据解析/
  无运行文件创建、默认 fail-closed 且认证失败仅记一条记录。补强认证 class 和缺模型断言后再次通过。
- CLI 私有合成执行测试 6 项通过，覆盖三协议健康单次、显式故障恢复、明确拒绝和连续故障停止、
  request_human/continue 不误报完成、重复历史身份零发送及投影错误优先级。
- 最终全量 98 个 harness / 1,404 项通过，0 失败、0 忽略；严格 all-targets Clippy、
  实际 lib/bin build、`cargo fmt --all -- --check` 和 `git diff --check` 通过。
- 独立只读质量审核无 Critical/Important 阻断；主代理核对生产/测试实际差异并执行验证，
  不是仅以代理报告作通过依据。无新增依赖，没有 provider 身份或协议的自动猜测。

复现时显式使用项目外 target：
`/temp/codex/steerbox-validation/foreground-upgrade-20261102/master-target`。
最终全量命令：`cargo test --locked --offline --jobs 1 --target-dir <该目录> -- --test-threads=1`。
本轮日志：`/temp/codex/steerbox-validation/observation-cli-20261130/` 下
`full-test.log`、`clippy.log`、`build.log`。测试合成 runtime 由 tempfile 自动清理；
没有读取真实凭据、没有真实或付费模型调用，也没有新增项目内编译产物。
这不补充任何真实 Responses/Messages、live mutation 或生产性能验收结论。
