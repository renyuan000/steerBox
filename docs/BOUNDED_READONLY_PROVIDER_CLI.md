# 受限只读 provider CLI

2026-11-08。接线目标是把已实现的 bounded provider loop 暴露为可运行命令，
不是重写循环，也不是完整通用编码 Agent。实现及验收状态以本轮验证记录为准。

## 命令与准备

```text
steerbox loop provider-readonly <config.json> <project_id> <goal_id>
  <loop_run_id> <task_run_id> <model_id> <objective> <observation>
  --workspace <absolute-path> --max-iterations <1..16>
  --path <relative.md>... [--credential-source env]
```

先用 `runtime init <project_ref>` 创建项目配置和 runtime 父目录，再在配置中添加
目标模型 profile，并用 `config validate <config.json>` 校验。初始化默认不含模型。
配置的 `data_root` 仍为 `/temp/steerbox/<project_ref>`；新命令不会为了通过预检而
自动创建缺失的 runtime 父目录。不要把 runtime 目录放进授权工作区。

例如，配置已完成且模型 ID 为 `review-model` 时：

```bash
steerbox loop provider-readonly /temp/steerbox/demo-project/config.json \
  demo-project goal-review review-loop-1 review-task-1 review-model \
  'Check authorized documentation links and Git metadata' \
  'Inspect README.md without editing files' \
  --workspace /absolute/path/to/repository --max-iterations 4 \
  --path README.md --credential-source env
```

这是使用格式示例，不是本项目已完成的真实 LLM 验收记录。显式启用 `env` 时，
profile 的 `auth_ref` 必须采用已有 resolver 支持的 `env:NAME` 引用形式；真实值
不写进命令参数、objective、observation 或模型上下文。省略凭据来源时默认拒绝
凭据解析，不隐式扫描环境或磁盘。生产 HTTP transport 只允许 HTTPS，无测试绕过。
当前命令不提供非环境变量凭据存储的新实现。

同一日志集合中的 `loop_run_id` / `task_run_id` 不可当成恢复句柄重复执行；
已使用身份会在模型发送前被拒绝。新任务使用新身份，不静默重跑旧任务。
Loop ID 不能与本次授权的步骤名重合。例如上限为 2 时，`step-1` 和
`step-1:loop:2` 均在离线预检时拒绝，`step-1:loop:3` 不在本次范围内。
正式运行在第一笔发送前就检查所有授权步骤的调用 ID，任一 ID 已被成功或失败账本
占用都会阻止启动，即使本次模型可能提前结束。

## 离线只读预检

把上述命令的 `provider-readonly` 换成 `preflight-readonly`，其余参数完全相同：

```bash
steerbox loop preflight-readonly /temp/steerbox/demo-project/config.json \
  demo-project goal-review review-loop-1 review-task-1 review-model \
  'Check authorized documentation links and Git metadata' \
  'Inspect README.md without editing files' \
  --workspace /absolute/path/to/repository --max-iterations 4 \
  --path README.md
```

通过时退出码为 0，stdout 固定为一行：

```text
preflight=passed scope=readonly credentials=not_checked transport=not_checked history=not_checked
```

参数错误或本地门禁不通过时退出非零，不输出通过摘要。该命令读取配置、文件系统
元数据和时钟，复用运行入口的模型/profile、workspace、授权路径、迭代及八条
store/lock/state 目的地检查；不打开 stores、不写文件、不预留运行身份，不执行
Git、工具或模型请求。同一身份可重复预检，不代表该身份可以重复运行。

| 已检查 | 尚未检查 |
|---|---|
| 模型绑定、文本能力、认证引用元数据 | 引用对应的真实凭据是否存在或有效 |
| workspace 和授权 Markdown 路径的元数据门禁 | 文件链接语义、Git 状态及实际工具结果 |
| runtime 目的地的父目录、类型、别名与工作区隔离 | 实际可写性、日志内容、历史身份冲突和恢复状态 |
| 本地配置与参数有效性 | HTTP client、TLS、网络可达性及真实 provider 接受情况 |

即使传入 `--credential-source env`，预检也不会解析环境变量或联网。
损坏的现存日志可以通过，因为 `history=not_checked`；运行命令仍会自行执行
历史门禁。预检只是当时的本地快照，不是执行许可，也不是竞态隔离保证；正式
`provider-readonly` 会重新检查自己的门禁。它不替代 live 验收。

## 授权与停止语义

- 仅允许 `git_status` 和显式授权 Markdown 文件的 `markdown_link_check`，包括
  verifier；没有通用文件读取、写入或 Bash。路径列表为 1..256 个现存相对文件。
- Git 可能发现祖先仓库；其状态元数据不受工作区子树或 Markdown 清单隔离。
  可信调用者应传入预期仓库根目录。此授权不包括任意文件正文。
- workspace、路径及运行目录均预检。包括 `commands.jsonl` 在内的八条存储和锁路径加 `state.json` 必须
  互不别名、位于工作区外，不接受目录、软链接和 Unix 硬链接冲突。
  全部检查先于打开 stores，状态投影写入前再次检查。
- 迭代上限、模型/工具次数和已配置 reported-token 预算由同一 TaskRun 共享；
  不支持自动重试、fallback、升档或重置预算。
- 可从事件重建同一 Attempt 的模型与工具扣账、可选 Token 结算及证据。
  动作和验证分别扣账，取消时尚未扣账的工具不计入模型回执。
  出现扣账但没有工具结果时，不能推断工具已执行成功，也不能据此自动重发。
- 摘要区分 decision、stop_reason、iterations 和实际 loop_status。human/no-action
  是同步调用已返回的停止结果；即使继承状态为 Running，也不表示存在后台 worker。
- 执行失败后尝试保存已有事件的状态投影；投影也失败时保留原执行错误。预检
  不通过不打开 stores、不写投影。投影不是完整 TaskRun/Attempt 跨进程恢复。

当前路径身份保护依赖 Unix；不宣称 Windows/macOS 已完成实测，也不宣称可抵御
恶意同用户进程并发替换文件的 OS 级隔离。

## 查询与取消

运行上面的只读示例时，可在另一个终端使用同一配置和运行 ID。

```bash
config=/temp/steerbox/demo-project/config.json
steerbox execution show "$config" review-loop-1
steerbox command cancel "$config" review-loop-1 cancel-1 local-user
steerbox command show "$config" cancel-1
steerbox execution show "$config" review-loop-1
```

`command cancel` 从事件历史取得项目、目标和 TaskRun 身份。未知运行和终态上的新命令会被拒绝。
重试时保持命令 ID、运行和操作者一致，可查询同一命令的最新结果。相同 ID 换操作者会被拒绝。
启动前还没有运行记录，此时可用 `command submit` 指定完整目标身份，示例见
[CLI 测试](../tests/provider_readonly_cli.rs)。

`pending` 仅表示已排队。只读循环在安全边界处理命令，不能中断正在等待的 HTTP 请求。
生效后可分别看到命令 `applied` 和执行 `cancelled`，被取消的运行以非零状态退出。
历史快照无法证明有进程在消费命令。若提交时运行恰好结束、同步入口已经返回，或入口未接入收件箱，
命令可能一直处于 `pending`。此时核对执行事件，不要用新 ID 重复提交。

### 通过 stdin 投递命令

`steerbox command listen <config.json>` 从当前进程的真实 stdin 读取逐行 `UserCommand` JSON，
经现有非阻塞完整行轮询器校验后提交到持久化 inbox；每接受一条命令，向 stdout 输出一行
metadata-only 命令摘要（不含 payload）。EOF 时正常退出，坏 JSON/非法命令或额外参数时失败。
它不把 stdin 嵌入 provider 进程，也不直接应用命令；provider 仍按安全边界从 inbox 拉取。
每行必须以换行结束，EOF 时的残缺行会被拒绝。示例见 [CLI 测试](../tests/command_listen_cli.rs)。Linux 下该入口使用独立文件描述读取 stdin；无法通过 procfs 安全重开 stdin 时直接失败，
不会退回修改调用方终端的共享 `O_NONBLOCK` 标志。`from_fd` 在 drop 时恢复原标志，调用方不应为
同一打开文件描述并发创建多个 reader。
常驻后台 Agent 仍未接线。

### 前台 provider 进程内 stdin

`loop provider` 新增可选 `--stdin-commands once`：在同一个前台进程内启动 stdin 到 inbox 的
桥。启动时先同步轮询一次，因此首轮 poll 返回的第一条预排队命令会在首个模型发送前提交；
其余预排队命令由工作线程继续读取，可能与首个发送竞争。调用期间到达的命令由桥线程读取并
提交，由 controller 在调用后的安全边界应用；它不打断在途 HTTP 请求。非法 JSON
行被拒绝并继续；读取 I/O 失败、超长行或 EOF 残缺行会标记桥失败，若该 loop 已写入
`loop_started` 则尝试提交 `Cancel`，否则不留下可能污染同身份重试的取消命令。桥因失败导致
本次调用返回错误，但已经处于在途的模型调用仍可能完成；它不自行重试模型或重置预算。
首轮 poll 之后、`loop_started` 写入之前的窄窗口内发生读取失败时不会提交取消；若 provider
随后仍启动该 loop，已安排的调用可能完成，最终由 bridge failure 返回错误。
`preflight-provider` 拒绝该执行选项。`loop provider-markdown` 也支持同一
`--stdin-commands once`，其 Markdown 授权、路径、checkpoint、验证与一次写入范围不变；
启动/安全边界/失败语义复用同一桥。常驻后台 worker 尚未实现。

## 人工接管

要暂停自动工作并由人接手，请在另一个终端对仍在运行的示例执行以下命令，替代上面的取消操作：

~~~bash
steerbox command takeover "$config" review-loop-1 takeover-1 local-user
steerbox command show "$config" takeover-1
steerbox execution show "$config" review-loop-1
~~~

提交只表示排队。控制器在安全边界处理后，核对命令为 `applied`，执行为 `paused` 且
`manual_takeover=true`。普通暂停也可转入接管；同一命令 ID 和相同意图可查原收据。
新 ID 的重复接管和普通恢复不能解除人工暂停。接管不授予操作权限，也不抢占在途请求。
若控制器仍在消费收件箱，可明确取消；前台进程已退出时，提交命令不会重启它。

## 拒绝待审批动作

在另一个终端，对已知的待审批请求提交拒绝，再用同一命令 ID 核对回执：

~~~bash
steerbox command reject-action "$config" "$loop_id" "$approval_request_id" reject-1 local-user
steerbox command show "$config" reject-1
~~~

只有仍在处理收件箱且绑定了对应审批账本的控制器才能应用拒绝。`pending` 只表示入队；
`applied` 表示指定审批已拒绝，不会暂停无关工作，也不会解除现有暂停。`rejected` 表示
**命令本身被拒绝**，不能当作动作已阻止。版本冲突返回 `conflict`，副作用不确定时
`waiting_human` 要求先人工核对。`command show` 不显示请求载荷。

如运行报告审计失败，请同时核查审批账本和事件链。拒绝快照写入后，命令可能仍为 `pending`；
收件箱已记 `applied` 时，最终 `user_command_applied` 事件也可能尚未写入。两种情况下
都不要自动重放命令或重新执行写入。
`steerbox recovery report` 对已应用的拒绝命令保守提示人工复核（退出码 2），即使事件完整
也不例外。用命令的 `approval_ref` 对照审批记录的 `request_ref`；这是脱敏引用，不是执行授权。

目标必须是处理时仍有效的本项目、本 Loop、本 TaskRun 的待审批请求。未挂审批账本的
只读入口不能代为拒绝。单次源码发布在登记审批后、消费授权前检查队列，不会等待人工输入；
提前到达但目标不是当前待审请求、或在授权已经消费后才到达的命令都不能保证阻止写入；源码发布
会保留精确匹配其预定审批 ID 的预排队拒绝，并在登记审批后处理。要停止整个运行请使用
`command cancel` 并检查执行状态。固定配方的构建与测试须沿用各自的专用决策命令。

## 验证及性能边界

自动化验证使用合成配置与注入式 provider 响应，不读取真实账号。
独立规格审核、质量安全审核及主代理验证记录见 `PHASE_1_VALIDATION_PLAN.md`。
CPU/内存已按 release CLI 启动、实际只读循环合成执行和同步 provider 等待分别
实测，见 [资源基线](CLI_RESOURCE_BASELINE_2026_11_08.md)。本命令不是常驻服务，
不能将退出后的零占用描述为后台空闲性能。

真实 provider 验收、网络 token streaming、调用期间控制/取消、后台调度、
通用写入/Bash、完整恢复及其余 Phase 1 验收仍是独立工作。
