# Same-TaskRun 源码开发操作手册（当前可用入口）

本手册描述当前已实现的受控单文件/源码集流程：

```text
初始化项目 -> 配置第三方中转 -> 真实模型 source proposal
-> operator review/apply -> 字节验证 -> tool-free model feedback
-> 独立只读 verify
```

它仍不是通用 Agent：不提供 Bash/任意文件写入、不会自动运行功能测试、不会自动批准写入、
不会在同一 TaskRun 内发起第二次源码提案。每一步都要显式提供授权/审批。真实模型调用会产生费用，
只有获得明确费用授权并设置 `reported_token_limit`/调用上限后才执行。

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
使用；`--proposal-dir` 必须是绝对路径的 0700 空目录：

```bash
mkdir -p "$PROPOSAL_DIR"
chmod 700 "$PROPOSAL_DIR"
```

```bash
export PROPOSAL_DIR=/absolute/private/proposal-dir   # 0700，空目录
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

## 5. 独立只读复验

apply 回执可由同一个 root TaskRun 的独立 verifier 复核。`--source` 为当前工作区摘要（apply 后应为
`after_sha256`）；对有源码集的流程传入全部当前源文件摘要。它不写状态、不消费审批、不调用模型。

```bash
export AFTER=$(jq -r .after_sha256 apply.json)
"$BIN" dev verify-source-in-task "$CONFIG" "$TASK" "$WORKSPACE" \
  --apply-result "$PWD/apply.json" \
  --proposal-source "$LOOP" "$TASK" "$PARENT" "$PROPOSAL_DIR" "$PROPOSAL_AUTH" \
  --source src/greeting.rs "$AFTER" > verify-in-task.json

"$BIN" status "$CONFIG"
```

## 6. 费用、安全和证据边界

- 真实中转必须使用明确授权；设置 `reported_token_limit`，默认不要启用 fallback、retry 或额外模型调用。
- 每个 apply 只能使用一次性审批；`review-source-set-in-task` 和 `verify-source-in-task` 不应消费审批。
- 不要将 `STEERBOX_TEST_API_KEY` 写入命令、日志、仓库或证据文件；只在环境中提供。
- 当前源码反馈是 metadata-only，不替代对当前字节的人工/工具复核；`verify-source-in-task` 在
  root 已 feedback 完成时同时复核 apply 链、当前字节及 feedback 的 claim/model-call/evidence 事件边界；
  它不重放真实 provider 响应、不重新计算 prompt_hash，也不证明真实模型身份/计费。
- 当前不支持同一 root TaskRun 的第二次 source proposal、生产续跑、通用 Bash/文件工具、功能测试执行、
  嵌套审批或自动恢复；这些工作仍需新的显式授权和后续实现。
- 已知 live 证据：[LIVE_SAME_ROOT_SOURCE_FEEDBACK_2026_12_28.md](LIVE_SAME_ROOT_SOURCE_FEEDBACK_2026_12_28.md)。
