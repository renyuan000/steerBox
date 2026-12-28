# 只读统一状态快照（`steerbox status`）

日期：2026-12-28。实现入口：`src/runtime_status.rs`；CLI：`steerbox status`。

## 命令与输出

```text
steerbox status <config.json> [--loop <loop_run_id>]
```

严格只接受一个不以 `-` 开头的配置路径，以及可选的单个 `--loop`；
loop id 必须非空且不以 `-` 开头。缺失、未知、重复或多余参数拒绝，错误文本为
`expected steerbox status <config.json> [--loop <loop_run_id>]`。配置仍须通过
`RuntimeConfig::load`；不解析模型凭据，不联网。

成功时 stdout 只有一个 pretty JSON 对象，不混入进度行；错误走 stderr，前缀为
`steerbox: `，退出 1。参数解析之外的错误也使用这样的 stderr 路径。

顶层 schema：

| 字段 | 含义 |
|---|---|
| `schema_version` | 固定为 `1` |
| `project_id` | 当前配置的 `project_ref` |
| `captured_at` | 读取开始时由本地 wall clock 采样的 UTC 时间 |
| `captured_through_sequence` | 已读事件中所有存在的（非 `null`）`sequence_no` 的最大值；无则为 `null` |
| `loops` | 当前项目可投影的 loop 状态，按 `loop_run_id` 升序 |
| `commands` | 活动命令元数据，按 `(requested_at 字符串, command_id)` 升序 |
| `approvals` | 有效审批元数据，按 `(created_at, request_id)` 升序 |

`loops` 元素：

- `loop_run_id`、`goal_id`、`task_run_id`、`status`、`started_at`、`finished_at`、
  `event_count` 来自 detached `ExecutionQuery`；
- `task` 可选，来自 `StateStore::task_run`：`task_run_id`、`task_id`、`status`、
  `current_attempt_id`、`current_attempt_status`、`attempts_count`、
  `goal_revisions_used`、`object_version`、`heartbeat_at`、`started_at`、`finished_at`；
- `plan` 可选，来自严格只读 `plan_revision_projection`：`plan_id`、`plan_revision`、
  `goal_revision`、`stage`、`object_version`、`terminal_sequence`、
  `verification_sequence`。

`task`/`plan` 缺失时省略该键；其他可选字段输出 `null`；枚举使用 snake_case。
`commands` 元素固定为 `command_id`、`command_kind`、`status`、`loop_run_id`、
`task_run_id`、`requested_at`、`updated_at`。`approvals` 元素固定为 `request_id`、
`task_run_id`、`tool_id`、`status`、`scope`、`created_at`、`expires_at`、`resolved_at`。

## 来源语义

- **events 与 loop 身份**：通过 `EventLog::read_existing` 读取完整事件历史，不用会创建
  缺失日志的打开路径。空事件文件合法：`loops` 为空且 `captured_through_sequence` 为 `null`，
  commands/approvals 仍按各自账本读取并受项目及过滤条件约束，整体输出不一定为空；缺失事件
  日志或父目录明确报错。每个 loop 的
  `ExecutionQuery` 投影必须带有等于 `config.project_ref` 的 `project_id`，否则固定报
  `loop project identity is missing or mismatched`，不显示原值，也不输出外项目 loop。
- **plan**：对每个可投影 loop 调用严格 `plan_revision_projection`；非法计划历史明确报错，
  不伪装成“无计划”。事件日志中不属于任何可投影 loop 的孤立 plan 事件不在本查询的校验范围。
- **commands**：从 `UserCommandInbox::read_all()`（不创建文件）读取，按 `command_id`
  取文件顺序的最新一条；只保留 `project_id == config.project_ref`、匹配可选 `--loop` 且状态为
  `Pending`/`Classified`/`WaitingHuman` 的记录。`Applied`、`Rejected`、`Conflict`、`Expired`、
  `Superseded` 不输出；不输出 `actor_ref`、`payload`、`goal_id`、`correlation_id` 或
  `expected_object_version`。
- **approvals**：`ApprovalStore::inspect` 读取每个 request 的最新记录；只保留项目匹配、且在有
  `--loop` 时 `task_run_id` 等于选中 loop 的 `task_run_id` 的有效记录。有效状态严格为：
  - Pending：`resolved_at` 为 `None`，且 `created_at <= captured_at < expires_at`；
  - Approved：`resolved_at` 为 `Some`，且 `created_at <= resolved_at <= captured_at < expires_at`。
  - 过期边界为排他；Rejected、Consumed、Expired、未来创建、未来批准、缺 `resolved_at` 的
    Approved 记录均不输出（store 层非法历史会直接报错）。不输出 `summary`、`capability`、
    `data_class` 或 `session_id`。

## `--loop` 与快照语义

`--loop` 是完整过滤器：先读取并校验完整事件日志、重建 StateStore/ExecutionQuery 并投影所有
可投影 loop 的 plan；然后命中目标 loop 才把 `loops` 保留为该 loop，commands 按 loop id、
approvals 按该 loop 的 task_run_id 过滤。因此未被选中 loop 的项目身份不符或非法 plan 仍会导致
失败。未知 loop 返回固定 `unknown loop_run_id` 错误。

本查询是各 store 顺序读取的 detached、非原子快照：`captured_at` 是读取开始时的时间，不同来源
可能来自不同时间点。commands 读取会持有既有命令账本的 advisory 锁并可能阻塞，approvals 读取
不持锁。它不证明任何进程存活、心跳实时或后台 worker 正在运行；`Running` 状态或缺失 heartbeat
都不构成存活判断。

## 只读与安全边界

- 不创建、不修改、不修复事件日志、StateStore、命令账本、审批账本、state 或 lock sidecar；
  不追加事件、不消费或使审批过期、不更新命令状态，不授权取消、恢复、工具调用或审批。
- commands/approvals 文件或父目录缺失返回空数组且不创建；损坏的事件、commands、approvals
  或非法 plan 明确报错，不修复。
- 成功输出不含 command `payload`/`actor_ref`、approval `summary`/`capability`、路径、凭据或
  正文。`RuntimeStatusError` 的 Display 只使用固定分类文本，不显示原始账本诊断、路径或 payload；
  `source()` 仍保留底层错误并可能含原始诊断，API 调用方不得把 source 链输出到不可信界面。
- 审批有效期只按本地 wall-clock `captured_at` 判断，不校验 `approval_clock` 持久 anchor/
  namespace。状态结果仅是 advisory metadata，不替代 PolicyGate、审批校验、取消/恢复授权或
  新的动作校验。

## 验证

`cargo test --test runtime_status -- --test-threads=1`（在可写 `/temp` 的隔离 mount namespace
和 `TMPDIR=/temp` 下）：15 passed；`cargo test --lib runtime_status`：1 passed；同一隔离环境中
`cargo test --lib -- --test-threads=1` 为 479 passed / 1 ignored。覆盖项目隔离、`--loop`
三段过滤、空/缺失事件日志、损坏来源与 marker 脱敏、有效审批时间边界、多 loop 排序、无写入、
无 payload/summary/actor 泄漏、CLI 解析和非法参数拒绝。`cargo fmt --check` 与
`cargo clippy --lib --bins -- -D warnings` 通过。该切片不替代常驻控制循环、真实 live 状态或
常驻 worker。
