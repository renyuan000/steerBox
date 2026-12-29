# 2026-12-29 同根两 cycle 真实源码链验收

## 结论

在用户明确授权付费模型测试后，使用当前提交 `c763335` 的 release 二进制（SHA-256
`c794ef25974dd6f82c5acc5e5dd08501dcd826e264bdeb508a5e4396a4b87035`）完成了一次真实中转模型
两 cycle 源码链：

- provider：`relay`
- protocol：`openai-compatible-chat`
- model：`deepseek-v4.1-flash-1017`
- endpoint：`https://big-model.smart-agi.com`
- credential：仅通过环境变量 `STEERBOX_TEST_API_KEY` 提供，未写入证据或仓库
- project：`live-two-cycle-20261229-125951`
- workspace：`.steerbox/live-two-cycle-20261229-125951/workspace`
- runtime：`.steerbox/live-two-cycle-20261229-125951/temp/steerbox/live-two-cycle-20261229-125951`
- evidence：`.steerbox/live-two-cycle-20261229-125951/evidence`

## 实际链路

1. `preflight-source-proposal --retain-task twice`：两 cycle 固定预算，`task_handoff_cycles=2`。
2. proposal1：模型读取 `src/greeting.rs` 并提议 `Hello -> Hi`；写回 proposal 目录等待人工。
3. operator review/apply1：`src/greeting.rs` 变更并通过字节验证；root 保持 Running。
4. feedback1 `--continue-task once`：Attempt 3 `succeeded/not_run`，root 仍 Running。
5. proposal2 `--continue-task task-propose:attempt:3`：新 proposal loop，模型提议 `Hi -> Hey`，
   root 无第二个 `task_run_started`。
6. operator review/apply2：Attempt 5 / apply loop 5，字节验证通过。
7. feedback2（默认完成模式）：Attempt 6，root 写唯一 `task_run_succeeded`。
8. 独立只读 `verify-source-in-task-cycles`：`status=verified`、`root_task_status=succeeded`、
   `cycles_verified=2`。

最终工作区文件：

```rust
pub fn greeting() -> &'static str {
    "Hey"
}
```

最终状态计数：1 个 `task_run_started`、1 个 `task_run_succeeded`、6 Attempts、6 Loops。最终
project 的 model-calls 记录为 6 次成功调用、0 个 failure record；tokens：input 6263、output 1544、
reported total 7807、reasoning 783。`estimated_cost` 字段为 null，真实账单未验证。

证据文件：

- `evidence/verify-two-cycle.json`：两 cycle 独立验证结果
- `evidence/apply1.json`、`evidence/apply2.json`
- `evidence/feedback1-run.json`、`evidence/feedback2-run.json`
- `evidence/proposal1-run.json`、`evidence/proposal2-run.json`
- `evidence/review1.json`、`evidence/review2.json`
- `evidence/config.json`（无密钥）
- runtime `.steerbox{events.jsonl,model-calls.jsonl,model-calls.failures.jsonl,state.json,approvals.jsonl}`

## 失败尝试与费用边界

最终成功前有过三次独立 live 尝试，均为中转传输/超时失败，失败现场保留在独立目录：

| 目录 | 已完成模型调用 | 失败阶段 |
| --- | ---: | --- |
| `.steerbox/live-two-cycle-20261229-124923` | 0 | proposal1 timeout |
| `.steerbox/live-two-cycle-20261229-125650` | 2 | feedback1 transport |
| `.steerbox/live-two-cycle-20261229-125834` | 3 | proposal2 transport |

最终成功目录 `.steerbox/live-two-cycle-20261229-125951` 完成 6 次模型调用。合计已完成 11 次、
失败 3 次尝试；`reported_total_tokens`/成本只在最终成功目录中统计，真实账单和模型身份未验证。
这些失败没有自动重试收费调用；每次 live 运行均由用户“可以调用付费模型做测试”的明确授权覆盖。

## 边界

- 这是单文件、合成仓库、source-readback 和人工 review/apply 的真实模型两 cycle 验收；不是通用
  Agent、功能测试、Bash 执行或远程安装验收。
- `verify-source-in-task-cycles` 只验证该同根固定链，不证明模型身份、真实 provider 响应、账单、
  prompt_hash 的第二份 artifact 或人工 review 的质量。
- 未推送；未修改真实凭据文件；未把 `STEERBOX_TEST_API_KEY` 写入仓库或证据。
