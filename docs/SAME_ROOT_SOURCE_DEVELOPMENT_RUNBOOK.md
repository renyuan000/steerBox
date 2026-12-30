# Same-TaskRun 源码开发操作手册（当前可用入口）

本手册描述当前已实现的受控单文件/源码集流程：

```text
初始化项目 -> 配置第三方中转 -> 真实模型 source proposal
-> operator review/apply -> 字节验证 -> tool-free model feedback
->（可选）feedback 继续模式 + 第二次 source proposal / apply / feedback
-> 独立只读 verify（分别支持单 cycle 与两 cycle）
```

它仍不是通用 Agent：不提供 Bash/任意文件写入、不会自动运行功能测试、不会自动批准写入。
每一步都要显式提供授权/审批。两 cycle 链必须从一个 `--retain-task twice` 的 root 开始，
并通过显式 feedback 继续模式与 proposal 继续模式推进；默认 feedback 仍会完成 root。真实模型调用会产生
费用，只有获得明确费用授权并设置 `reported_token_limit`/调用上限后才执行。

## 1. 准备

从干净提交构建/安装，或使用已验证的安装脚本：

```bash
cargo build --release --locked --offline
# 或执行离线安装验证（不调用真实模型）
bash scripts/verify_local_install.sh --committed
BIN="$PWD/target/release/steerbox"
```

准备独立工作区（不要放在 runtime/data_root 下），并设置运行目录：

```bash
export WORKSPACE=/absolute/path/to/isolated/workspace
export PROJECT=source-live-$(date -u +%Y%m%d-%H%M%S)
export RUNTIME=/temp/steerbox/$PROJECT
export CONFIG="$RUNTIME/config.json"
export MODEL=deepseek-v4.1-flash-1017
export PROVIDER=relay
```

`init` 会把 `project_ref`/`data_root` 固定为 `$PROJECT`/`$RUNTIME`；`--template` 只复制
`model_profiles` 和 `reported_token_limit`。模板示例（不要写密钥值）：

```json
{
  "schema_version": 1,
  "project_ref": "template-project",
  "data_root": "/temp/steerbox/template-project",
  "reported_token_limit": 8192,
  "model_profiles": [{
    "model_id": "deepseek-v4.1-flash-1017",
    "provider": "relay",
    "endpoint_protocol": "openai-compatible-chat",
    "endpoint": "https://your-relay.example",
    "auth_ref": "env:STEERBOX_TEST_API_KEY",
    "capabilities": ["text", "image"]
  }]
}
```

设置凭据（只从环境读取；不要把值写进命令输出、日志或仓库）：

```bash
export STEERBOX_TEST_API_KEY='...'
"$BIN" init "$PROJECT" --template /absolute/path/to/relay-template.json
"$BIN" config validate "$CONFIG"
"$BIN" config check-credential "$CONFIG" "$MODEL" --explain
```

`config check-credential` 只检查本地 `env:NAME` 是否存在，不验证余额或网络。

## 2. source proposal（保留 TaskRun）

选择唯一的源文件和其当前摘要（下面的摘要值来自合成示例，实际使用时替换为你的文件摘要）。
`--retain-task once` 让 proposal Attempt 结束时 root TaskRun 保持 Running，供后续 apply/feedback
使用；`--retain-task twice` 保留同一个 root 并预留两个完整 cycle 的固定预算（6 Attempts、
2*(limit+2) Steps、2*(limit+1) Model calls、2*(2*limit+1) Tool calls，其余上限按 cycle 翻倍）。
`once` 的授权摘要/预检形状保持原样；`twice` 在预检中额外给出 `task_handoff_cycles=2` 和扩大后的
`task_handoff_budget`。`--proposal-dir` 必须是绝对路径的 0700 空目录：

```bash
export PROPOSAL_DIR=/absolute/private/proposal-dir   # 0700，空目录
mkdir -p "$PROPOSAL_DIR"
chmod 700 "$PROPOSAL_DIR"
export GOAL=goal-source
export LOOP=loop-propose
export TASK=task-propose
export OBJECTIVE='In src/greeting.rs, replace "Hello" with "Hi" and propose the exact one-line patch. Inspect the file first; do not modify anything else.'
export OBSERVATION='Isolated synthetic workspace. Only src/greeting.rs is authorized.'
export BEFORE=sha256:9d20e6860ffbf7dbe0ebe5c615ca0de97b211b9a896d0af5c87dc8e5f42ecc9a

"$BIN" loop preflight-source-proposal "$CONFIG" "$PROJECT" "$GOAL" "$LOOP" "$TASK" "$MODEL" \
  "$OBJECTIVE" "$OBSERVATION" --workspace "$WORKSPACE" --max-iterations 3 \
  --share-source-with "$PROVIDER" --source src/greeting.rs "$BEFORE" \
  --proposal-dir "$PROPOSAL_DIR" --retain-task once --credential-source env \
  > proposal-preflight.json

export PROPOSAL_AUTH=$(jq -r .authorization_sha256 proposal-preflight.json)

"$BIN" loop provider-source-proposal "$CONFIG" "$PROJECT" "$GOAL" "$LOOP" "$TASK" "$MODEL" \
  "$OBJECTIVE" "$OBSERVATION" --workspace "$WORKSPACE" --max-iterations 3 \
  --share-source-with "$PROVIDER" --source src/greeting.rs "$BEFORE" \
  --proposal-dir "$PROPOSAL_DIR" --retain-task once --credential-source env \
  --authorize-proposal "$PROPOSAL_AUTH" > proposal-run.json
```

成功时输出 `status=proposed`、`task_handoff=true`、`task_run_status=running`、
`attempt_status=waiting_human`；私有决策写入 `$PROPOSAL_DIR/proposal.json`。该步会真实收费，
不要自动重试；失败后先检查 `model-calls.failures.jsonl`、事件和工作区。

## 3. 人工 review / 一次性 apply

`parent` 是 proposal Attempt（通常 `$LOOP:attempt:1`）。review 是只读的，会返回
`approval_sha256`；检查 proposal 内容后，再显式批准一次：

```bash
export PARENT="$LOOP:attempt:1"

"$BIN" dev review-source-set-in-task "$CONFIG" "$TASK" "$PARENT" "$WORKSPACE" \
  --proposal-source "$LOOP" "$TASK" "$PARENT" "$PROPOSAL_DIR" "$PROPOSAL_AUTH" \
  --source src/greeting.rs "$BEFORE" < "$PROPOSAL_DIR/proposal.json" > review.json

export APPROVAL=$(jq -r .approval_sha256 review.json)

"$BIN" dev apply-source-set-in-task "$CONFIG" "$TASK" "$PARENT" "$WORKSPACE" \
  --approve-once "$APPROVAL" \
  --proposal-source "$LOOP" "$TASK" "$PARENT" "$PROPOSAL_DIR" "$PROPOSAL_AUTH" \
  --source src/greeting.rs "$BEFORE" < "$PROPOSAL_DIR/proposal.json" > apply.json
```

apply 是唯一写入步骤。成功回执包含 `written=true`、`bytes_verified=true`、
`verification_result`、`model_feedback`、`state_projection=updated`。当前实现创建 apply 子 Attempt
（`$TASK:attempt:2`）和 apply Loop（`$TASK-source-apply-2`），root TaskRun 仍保持 Running。
不要在 apply 失败后盲目重复提交审批；先检查回执和事件前缀。

## 4. tool-free feedback（完成 root TaskRun）

feedback 只接受上一步的闭合 apply 回执；不读取源码正文，不提供工具，只允许一次
`complete_loop` 无 action。它属于同一 root TaskRun 的第三个 Attempt。

```bash
export FEEDBACK_OBJECTIVE='Assess the verified greeting change and complete the task with no further action.'
export FEEDBACK_OBSERVATION='The verified source change is complete; no further action is needed. Return complete_loop with no action.'

"$BIN" loop preflight-source-feedback "$CONFIG" "$TASK" "$PWD/apply.json" "$MODEL" \
  "$FEEDBACK_OBJECTIVE" "$FEEDBACK_OBSERVATION" --workspace "$WORKSPACE" \
  --share-source-with "$PROVIDER" --credential-source env > feedback-preflight.json

export FEEDBACK_AUTH=$(jq -r .authorization_sha256 feedback-preflight.json)

"$BIN" loop provider-source-feedback "$CONFIG" "$TASK" "$PWD/apply.json" "$MODEL" \
  "$FEEDBACK_OBJECTIVE" "$FEEDBACK_OBSERVATION" --workspace "$WORKSPACE" \
  --share-source-with "$PROVIDER" --credential-source env \
  --authorize-feedback "$FEEDBACK_AUTH" > feedback-run.json
```

成功时 root TaskRun 写入 `task_run_succeeded`，feedback Attempt 为
`succeeded`/`verification=not_run`；apply 的验证证据仍在累计 evidence 中。feedback 本身不运行
功能测试，不伪造 verification passed。失败或 action/provider/cancel 不会写任务成功，也不会自动重试。

### 4.1 只继续 feedback，不完成 root（用于第二 cycle）

在预检和执行命令上同时追加 `--continue-task once`。预检输出始终暴露 `continue_task`，且
`continue_task=true` 会进入授权摘要。该模式把 Attempt 3 收尾为
`succeeded`/`verification=not_run`、feedback Loop 标记 Completed，但 root TaskRun 保持 Running，
不写 `task_run_succeeded`。默认（不带该 flag）仍完成 root；不要混用默认执行和继续授权摘要。

```bash
"$BIN" loop preflight-source-feedback "$CONFIG" "$TASK" "$PWD/apply.json" "$MODEL" \
  "$FEEDBACK_OBJECTIVE" "$FEEDBACK_OBSERVATION" --workspace "$WORKSPACE" \
  --share-source-with "$PROVIDER" --credential-source env --continue-task once \
  > feedback-continue-preflight.json
export FEEDBACK_CONTINUE_AUTH=$(jq -r .authorization_sha256 feedback-continue-preflight.json)
"$BIN" loop provider-source-feedback "$CONFIG" "$TASK" "$PWD/apply.json" "$MODEL" \
  "$FEEDBACK_OBJECTIVE" "$FEEDBACK_OBSERVATION" --workspace "$WORKSPACE" \
  --share-source-with "$PROVIDER" --credential-source env --continue-task once \
  --authorize-feedback "$FEEDBACK_CONTINUE_AUTH" > feedback-continue-run.json
```

### 4.2 第二 cycle source proposal 继续

feedback 继续模式之后，root 仍为 Running、当前 Attempt 3 已 Succeeded/not_run。第二 proposal 必须
显式传入 `--continue-task <parent_attempt>`（这里是 `$TASK:attempt:3`），并使用新的 Loop ID 和
新的 0700 空 proposal 目录；不能与 `--retain-task` 同时使用。它不会追加第二个
`task_run_started`，而是创建 Attempt 4 及新 proposal Loop，校验同一 project/goal/task 原点和剩余
budget，成功时仍把 Attempt 4 保持 `waiting_human`。continuation 预检只读事件/状态历史，不打开
stores/locks，并在输出中给出 `continuation_history_checked=true`；预检暴露 `task_continuation` 对象
（root/parent/proposal Attempt/loop/workspace_ref/budget），并写入授权摘要。feedback 的
`--continue-task once` 只允许两 cycle root 的首 cycle，且反馈后剩余 attempts/steps/model/tool 预算
必须足以容纳下一完整 cycle。当前提供的 source 摘要必须是第二 cycle 开始前工作区的当前字节摘要。

```bash
export LOOP2=loop-propose-2
export PROPOSAL_DIR2=/absolute/private/proposal-dir2
# 预检与执行均追加： --continue-task "$TASK:attempt:3"
# 预检输出包含 task_continuation，且授权摘要绑定 parent/Attempt 4/loop/budget。
# 随后按第 2/3 节对新 proposal 做 review/apply；apply 将创建 Attempt 5 / Loop
# "$TASK-source-apply-5"；审批占用只按新目标 loop/request 判断，cycle 1 已 Consumed 审批可共存，
# 但新 loop/request 的复用、重复或未知审批拒绝；不按 root/tool 拒绝其他历史审批。
```

第二 cycle 的 apply 被批准后，按第 4 节默认 feedback（不加 `--continue-task`）完成 root：feedback
为 Attempt 6 / Loop `$TASK-source-feedback-6`，最终恰好一个 `task_run_started`、一个
`task_run_succeeded`、6 个 Attempt 和 6 个 Loop。cycle 1 的 feedback 继续模式若未执行，第二 cycle
proposal 会被拒绝；`once` 预算或非 Running root 也无法继续。

## 5. 独立只读复验

apply 回执可由同一个 root TaskRun 的独立 verifier 复核。`--source` 为当前工作区摘要（apply 后应为
`after_sha256`）；对有源码集的流程传入全部当前源文件摘要。它不写状态、不消费审批、不调用模型。
单 cycle root 使用 `verify-source-in-task`；两 cycle root（Attempt 5/6、Loop 5/6）不能由该单 cycle
命令验证（会 fail-closed 拒绝），应使用独立的 `verify-source-in-task-cycles`。下面的单 cycle 示例保持
原行为。

```bash
export AFTER=$(jq -r .after_sha256 apply.json)
"$BIN" dev verify-source-in-task "$CONFIG" "$TASK" "$WORKSPACE" \
  --apply-result "$PWD/apply.json" \
  --proposal-source "$LOOP" "$TASK" "$PARENT" "$PROPOSAL_DIR" "$PROPOSAL_AUTH" \
  --source src/greeting.rs "$AFTER" > verify-in-task.json

"$BIN" status "$CONFIG"
```

两 cycle 链使用独立的只读入口，传入最终当前源码 manifest 与按 cycle1→cycle2 顺序的两对闭合
apply receipt/proposal selector（源文件摘要为 cycle2 应用后的最终值）：

```bash
"$BIN" dev verify-source-in-task-cycles "$CONFIG" "$TASK" "$WORKSPACE" \
  --source src/greeting.rs "$AFTER" \
  --apply-result "$PWD/cycle1/apply.json" \
  --proposal-source "$LOOP" "$TASK" "$LOOP:attempt:1" "$PROPOSAL_DIR" "$PROPOSAL_AUTH" \
  --apply-result "$PWD/cycle2/apply.json" \
  --proposal-source "$LOOP2" "$TASK" "$TASK:attempt:4" "$PROPOSAL_DIR2" "$PROPOSAL_AUTH2" \
  > verify-two-cycle.json
```

该命令同样只读锁定事件/审批并比较 metadata，不消费审批、不写状态、不调用模型；它验证两个 cycle
的 proposal source、approval digest/记录、apply 链、held feedback Attempt 3、continuation Attempt 4、
final feedback Attempt 6、root 唯一成功与最终当前字节，并按阶段白名单、根身份/Aggregate 绑定和
feedback 事件基数拒绝 proposal/apply/feedback loop 与 root 作用域中的额外写入/验证/失败/未知事件。
它还核对 proposal 生命周期基数、模型调用和工具调用计数、续跑前预算快照，以及最终 task evidence 对
第二轮 feedback 模型完成事件的引用。可选 usage 缺失不视为零；proposal policy 事件已按 tool_call_requested 做 step/tool、aggregate、allow 与顺序的基数/配对校验；动态 evidence 事件仍不是逐条完整配对证明。两个 cycle 必须使用同一源码集合；目标文件可不同。
当前 feedback 路径不产生 `task_run_evidence`，因此该事件在 feedback 阶段被拒绝；`task_run_succeeded`
允许 0 或 1 次（仅最终 root）。

## 6. 费用、安全和证据边界

- 真实中转必须使用明确授权；设置 `reported_token_limit`，默认不要启用 fallback、retry 或额外模型调用。
- 每个 apply 只能使用一次性审批；`review-source-set-in-task` 和 `verify-source-in-task` 不应消费审批。
- 不要将 `STEERBOX_TEST_API_KEY` 写入命令、日志、仓库或证据文件；只在环境中提供。
- source-proposal/source-feedback 的 provider 调用使用 profile 的 `timeout_ms`；未配置时回退 120s。普通 provider 路径未配置时仍回退 30s；`--total-timeout-ms` 是共享总预算，不能与单次 client timeout 混用。超时不会自动重试，失败后必须检查 model-call failures/事件前缀。
- 本轮 big-model 延迟/失败观测与质量度量边界见 [PROVIDER_RELAY_TIMEOUT_ANALYSIS_2026_12_29.md](PROVIDER_RELAY_TIMEOUT_ANALYSIS_2026_12_29.md)。
- 查询第三方延迟/失败特征：`steerbox model-call reliability <config.json> --by-task`；预览只读超时建议：`steerbox model-call timeout <config.json> --by-task`（不联网、不自动调整运行超时）。
- 当前源码反馈是 metadata-only，不替代对当前字节的人工/工具复核；`verify-source-in-task` 在
  root 已 feedback 完成时同时复核 apply 链、当前字节及 feedback 的 claim/model-call/evidence 事件边界；
  它不重放真实 provider 响应、不重新计算 prompt_hash，也不证明真实模型身份/计费。
- 两 cycle 仅支持显式的 feedback 继续模式 + proposal 继续模式；默认 feedback 仍完成 root。当前不支持
  生产自动续跑、通用 Bash/文件工具、功能测试执行、嵌套审批或自动恢复；这些工作仍需新的显式授权和后续实现。
  单 cycle 与两 cycle root 分别由 `verify-source-in-task` 与 `verify-source-in-task-cycles` 只读验证；
  两 cycle 命令不验证超过两个 cycle 的链。
- 已知 live 证据：[LIVE_SAME_ROOT_SOURCE_FEEDBACK_2026_12_28.md](LIVE_SAME_ROOT_SOURCE_FEEDBACK_2026_12_28.md)。
- 已知 live 两 cycle 证据：[LIVE_SAME_ROOT_TWO_CYCLE_SOURCE_2026_12_29.md](LIVE_SAME_ROOT_TWO_CYCLE_SOURCE_2026_12_29.md)。
