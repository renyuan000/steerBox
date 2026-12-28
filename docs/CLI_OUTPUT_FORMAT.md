# Phase 1 CLI 输出格式合同

对应 [P12.2](PHASE_1_TODO.md#p122-紧凑交互与结构化进度边界) 和 [V18 / V26](PHASE_1_VALIDATION_PLAN.md)。
**状态：进度布局已接入 CLI。** 2026-12-21 在伪终端运行合成 `loop readonly`，
`COLUMNS=40` 时只显示核心，`COLUMNS=160` 时显示耗时、步数预算和安全摘要，两次均保留完整结果并退出 0。
不可信进度标识和自由文本现在可能变为 `[REDACTED]`，不承诺与旧版逐字节相同。

## 适用范围

默认前台运行以一条短行回答“正在做什么、进展如何”。结束时另给一条命令结果。
[设计](PHASE_1_DESIGN.md#L324)和[交互约束](AGENT_REFERENCE_ARCHITECTURE_REVIEW_2026_10_20.md#L60)
要求 CLI、TUI、Web 只渲染共享的 `ProgressEvent` 和执行投影，不从文本猜测状态。
长参数、原始 JSON、trace 和历史不进入默认进度。查看历史用 `execution list <config>`，
按运行展开用 `execution show <config> <loop_run_id>`；只读聚合状态快照用
`status <config> [--loop <loop_run_id>]`（见 [RUNTIME_STATUS.md](RUNTIME_STATUS.md)），
见 [命令入口](../src/main.rs#L361)。
详情查询仍受原有权限和脱敏限制。本文不新增查询、TUI、Web 或后台 worker。

只读供应商运行收到无法映射或不符合决策约束的响应时，若本次启动、失败事件和失败账本
唯一匹配且投影成功，错误行显示 `read-only response rejected; audit_seq=N`。
用同一配置执行 `steerbox execution show <config.json> <loop_run_id>`，
在 `events` 中核对 `sequence_no=N`、`event_type=model_call_failed`；N 不是数组下标。
历史不连续、证据不全或冲突、审计或投影同时失败时保留原错误，不借用旧序号。
这不是策略拒绝、传输错误或 Markdown 写入的通用引用，也不表示允许重新发送。

控制器用本次追加返回的序号指向工具策略（`policy_decision`）、目标漂移
（`goal_alignment_checked`）、受限路由（`human_intervention_required`）或升档阻断
（`model_adaptation_stopped`）。未写事件的前置检查不提供序号；快照恢复不能引用放行决定。

受控 Markdown 动作越界、验证目标错误或模型未返回完整获准原文时，CLI 可显示
`Markdown action rejected; audit_seq=N`，对应 `model_call_failed`。打印前核对运行、
Attempt、调用、步骤、路由、提示包、质量与失败事件顺序，以及唯一的模型失败回执。
只读和 Markdown 响应拒绝都要求模型成功和失败账本无残缺尾行；证据冲突或投影失败时省略引用。
模型已返回合法动作后才发生的策略阻断核对策略或目标事件，不假设模型调用失败。
复合拒绝错误只展示固定分类，不输出内部诊断文本或序号。
`audit_seq` 只用于查询事件，不授权重试、恢复、写入或绕过审批。

先按命令区分**进度行、固定结果、显式详情**，再按 stdout 选择布局。
下列 80 列分界、120 列上限和降级顺序是本合同的验收选择，不是已有终端探测结果。

## 三种布局

| stdout | 选择规则 | 默认进度行 | 固定结果和详情 |
|---|---|---|---|
| 窄屏 TTY | 有效宽度 W 为 1 到 79 列 | 只显示主体、公开标识、状态及可选计数；按下述顺序缩减 | 原合同完整输出，不插入硬换行 |
| 宽屏 TTY | W 至少 80 列 | 同一核心，按顺序补充有依据的字段；上限为 W 与 120 中较小者 | 不扩列、不补齐、不改变键序 |
| 非交互 stdout | 管道、文件或捕获器，不论 stdin、stderr 是否为 TTY | 按事件顺序追加完整的兼容文本行；不按宽度裁剪、重排或回写 | 保留原命令文本或 JSON；不加入提示、进度装饰或新包裹层 |

只以 stdout 判断。TTY 每条记录读取一次 `COLUMNS`，缺失、非法或为 0 时采用 40 列窄屏。
尚未读取系统窗口尺寸，不能保证在环境不变时跟随窗口缩放。
非交互优先于任何宽度提示，忽略 `COLUMNS`。同一组已脱敏事件与结果在不同重定向宽度下必须逐字节相同。
不承诺任意物理屏幕都能容纳固定结果：例如下文的只读结果占 81 列，40 列终端可自然折行，
但程序仍只输出一个 LF。不能截掉停止原因、凭据未检查声明、授权限制或 JSON 字段来满足宽度。

### 进度行

核心为 `<subject> <public-id> <status>`，有合法计数时追加 ` [current/total]`。
主体为 `loop step tool model action` 之一；状态为 `started progress completed failed paused resumed cancelled` 之一。
两数为非负十进制整数，来自同一事件的 u32 对，要求 current 不超过 total。无计数不补零，
不把字符数当 token、进度分母当预算、扣账当成功。非法计数须在布局前拒绝，不输出半条记录。

- 窄屏：超宽先删整个计数，再删标识及其分隔符，最后只留状态。连状态也放不下时，
  保留完整状态并允许终端软折行；不把 `failed` 截成无法辨认的片段。不得另起一行补字段。
- 宽屏：在核心及可选计数后依次尝试 `elapsed_ms=N`、`steps=used/max`、`next=label`、`ref=alias`、
  ` - 安全摘要`。仅取同次执行已验证的非负毫秒数、TaskRun 步数预算、明确下一步、可查询公开引用和受控短语。
  缺失即跳过，不推算，不填空列。遇到首个放不下的可用字段，停止追加；核心本身超限按窄屏规则缩减。
- 非交互：核心及可选计数后仅在有安全摘要时追加 ` - 安全摘要`，保持现有 reporter 顺序。
  不自动改成 JSONL，也不把已有 stdout 生命周期移到 stderr。消费者要区分进度前缀与最后的命令结果。
- 行宽只算可见终端列，不算 LF。ASCII 可打印字符 1 列，宽字符如“验”2 列，组合标记不另计；
  按完整字素和完整字段取舍，不按 UTF-8 字节切片。进度字段之间一个 ASCII 空格，不缩进、不补齐、不留尾空格。
  禁止 TAB、CR、ANSI/光标控制、空行、转圈重绘和按字段竖排。宽屏没有更多事实时不制造内容。

**同一事件的合成验收向量，不是现有 CLI 实测。** 输入为 tool、tool-1、progress、1/2、摘要 visible；
额外投影只有耗时 120 ms、步数 1/4、下一步 verify、公开引用 r7。各行末尾均有一个 LF。

| 条件 | 期望 stdout 单行 |
|---|---|
| TTY 16 | `tool progress` |
| TTY 24 | `tool tool-1 progress` |
| TTY 40、79 或宽度未知 | `tool tool-1 progress [1/2]` |
| TTY 80 | `tool tool-1 progress [1/2] elapsed_ms=120 steps=1/4 next=verify ref=r7 - visible` |
| TTY 160 | 与 80 列结果逐字节相同，不补到 160 列 |
| 管道，任意宽度 | `tool tool-1 progress [1/2] - visible` |

### 时序与安全

启用时每个可见事件按原序写完整 UTF-8 行和一个 LF，随即 flush，下一事件不能成为上一行可见的前提。
N 个可见事件恰有 N 行，不合并、不重复、不回放历史；禁用时为零行。写入或 flush 失败必须向调用方报错，
不能伪造成功或因显示失败重做动作。流中只显示允许的生命周期和计数，不逐字输出模型正文。
`completed` 只描述该主体，不能替代运行结果、投影成功或进程退出码。

控制器在 `model_action_started` 落盘后、首个工具前发出 `action action-1 started`。
`action-1` 是当前串行动作的显示别名，不是审计 ID；Markdown 专用输出仍用 `bounded-markdown`。
动作不附模型摘要、参数或正文。开始通知成功后至多报告一次 completed、failed、paused 或 cancelled；
两个工具都完成也可能验证不通过。终态刷新失败不重发、不重做，也不改写已经通过的验证。

所有模式先限制可显示内容，再排版。只允许公开标识、枚举、受控短语和结构化计数；不可信标识或摘要
用 `[REDACTED]` 代替或按更严格的命令合同移除。禁止回显 API key、endpoint、auth_ref、凭据响应、
原始模型输入输出、推理、工具参数与未授权正文；换行和控制序列不得注入新记录。警告和短错误归 stderr，
普通错误不附整份帮助，显式 `--help` 另计。安全拒绝应给固定原因及已有安全审计引用，不编造引用，
不因排版新增低风险审批提示。既有 [Markdown 约束](BOUNDED_MARKDOWN_EXECUTION_CLI.md#L217) 优先：
仅 `<subject> bounded-markdown <status>`，任何布局都不恢复 ID、计数、摘要或附加字段。

## 命令结果边界

结果按各入口原序输出，不统一成一种成功模板。下表为源码中的字段顺序，值以实际返回对象为准。

| 入口 | stdout 进度之后的结果 / 独立输出 |
|---|---|
| [loop readonly](../src/main.rs#L794) | `loop=… status=… step=… step_status=…` |
| [loop fixture](../src/main.rs#L880)、[loop provider](../src/provider_cli.rs#L327) | `decision=… loop_status=…` |
| [loop provider-readonly](../src/provider_readonly_cli.rs#L214) | `decision=… stop_reason=… iterations=… loop_status=…` |
| [loop provider-markdown](../src/provider_markdown_cli.rs#L396) | `decision=… loop_status=… scope=markdown` |
| [loop preflight-readonly](BOUNDED_READONLY_PROVIDER_CLI.md#L57) | 独立固定通过行；失败无通过行，不输出运行进度 |
| [tool recipe](../src/main.rs#L224)、execution list/show、status | 一个完整 JSON 值，允许 pretty 多行；不得混入人读标题或生命周期 |

[只读停止语义](BOUNDED_READONLY_PROVIDER_CLI.md#L94)：同步返回不等于完成。
`RequestHuman` 或 `ContinueObservationWithoutAction` 可伴随 `loop_status=Running`，不得显示为已完成、
已暂停或仍有后台进程。执行或必要投影失败时可保留先前进度，但不得追加成功摘要；错误分类与退出码按命令保留。
[main](../src/main.rs#L49) 与 [README](../README.md#L18) 的普通错误路径不再附完整 usage；
[旧 Markdown 文档](BOUNDED_MARKDOWN_EXECUTION_CLI.md#L228) 的相关说法不作当前通用保证。

`tool list/search` 属于显式能力查询，见[展示合同](TOOL_CAPABILITY_DISPLAY.md#L34)。
短表不拉伸到屏宽；窄屏放不下时目标为每项一行，优先工具名、状态和风险，使用场景留给详情。
保留“不授予调用权限”的说明，区分 configured、enabled、running、invoked。资源未测不报数字。
这类查询和显式帮助不计入默认进度的行数上限。

## 证据与缺口

**实现与验证：**

- [ProgressEvent 与 StreamReporter](../src/stream_reporter.rs#L53) 只有主体、标识、状态、摘要和可选计数。
  [report_with_details](../src/stream_reporter.rs#L540) 检查计数、写行、flush；[测试](../tests/stream_reporter.rs#L146)
  包含 `step step-1 progress [1/3] - step running` 和 `action action-1 failed - verification failed`，
  并检查非法计数及逐事件刷新。控制器另传同一事件的 `ProgressDetails`；原有 sink 可以只接收事件。
  `elapsed_ms` 是自本次接入进度接收器以来的单调时钟毫秒数，不是跨重启总耗时或模型延迟。
  `steps` 是该时刻已消耗步数和上限，不代表费用或完成率。
- [本地运行](../src/main.rs#L718) 和 [只读 provider](../src/provider_readonly_cli.rs#L183) 使用 stdout reporter；
  [模型差异告警](../src/provider_cli.rs#L56) 另走 stderr。[Markdown 适配器](../src/provider_markdown_cli.rs#L280)
  收紧了元数据。[fixture 断言](../tests/runtime_cli.rs#L1044) 区分完成、继续和人工介入。
  [合成只读测试](../src/provider_readonly_cli.rs#L942) 的结果行是：
  `decision=CompleteLoop stop_reason=CompleteLoop iterations=2 loop_status=Completed`。
- [布局测试](../tests/cli_output_format.rs)覆盖宽度边界、整字段取舍、注入投影、脱敏及刷新；
  [子进程测试](../tests/cli_stdout_contract.rs)对比 40/160 两种非交互输出，含生命周期、结果、查询和错误。
  自定义结构化 sink 保留原始身份，文本 reporter 限制可见字段。下一步和公开引用不自动填充。
  `loop readonly` 最终结果与进度行使用相同的公开标识规则；自定义运行和步骤 ID 显示为
  `[REDACTED]`，不改变审计身份。工具表仍按内容宽度排版。

**本地合成 CLI 实测**（已有 `target/debug/steerbox`，非 TTY；未重建，未证明二进制与 HEAD 一致）。
在仓库根目录分别以 40 和 160 替换下列 40，独立捕获 stdout、stderr 和退出码。无需项目配置、运行目录或请求。

```sh
env -i LC_ALL=C COLUMNS=40 ./target/debug/steerbox tool search git_status
env -i LC_ALL=C COLUMNS=40 ./target/debug/steerbox tool recipe shell-safe-quoting
env -i LC_ALL=C COLUMNS=40 ./target/debug/steerbox loop preflight-readonly
```

| 样本 | 两种 COLUMNS 的观察 |
|---|---|
| search | exit 0；stdout 首行 111 个字符，随后空行及 PolicyGate 提示。是查询样本，不是进度行 |
| recipe | exit 0；两份输出相同，63 行、末尾 LF，可整体解析为 JSON，`execution_authorized=false` |
| 缺参预检 | exit 1；stdout 为空，stderr 恰为 `steerbox: invalid provider-readonly arguments` 加 LF |

**后续验收，不是本次实测**：用同一组合成事件和冻结投影，分别注入列宽、在真实 PTY 和管道捕获。
先逐项比对上表的布局向量，再检查：

1. 宽度 0、1、16、24、40、79、80、120、160 和运行中 160→40；覆盖刚好放下与少一列、中文和组合字符。
   验证无半截字段、无填充、无额外 LF，缺失值不冒充零。非 TTY 改变宽度提示和 stderr 连接方式仍得到相同 stdout。
2. 覆盖五类主体和七种状态、禁用、非法计数、写入和 flush 失败；用可观察 writer 在下一事件前断言行及刷新次数。
   对 ID、摘要和诊断注入合成哨兵、CR/LF、ESC，检查两个通道均无泄露或伪造事件。
3. 比对完成、人工介入、继续、拒绝及投影失败的结果行、退出码与执行投影；验证 JSON 可独立解析，
   固定结果没有被截断，进度不代替最终结果。仅改变 `COLUMNS` 不能证明真实 TTY 通过。
