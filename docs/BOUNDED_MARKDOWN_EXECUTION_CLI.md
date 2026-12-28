# 受限 Markdown 执行 CLI 合同

日期：2026-11-23；基线 `45d4e73`。本片目标是接线已有单动作 Markdown runner，
不是新增通用编码循环。用户批准本片实施不等于批准 live 请求或真实 workspace 写入验收。
本文记录实现合同；离线切片的定向75项、全量1284项及独立规格/质量审核已通过，
严格Clippy、实际lib/bin build、fmt/diff通过；提交及主树复验以本片外置收据为准。

## 命令与授权

```text
steerbox loop provider-markdown <config.json> <project_id> <goal_id>
  <loop_run_id> <task_run_id> <model_id> <objective> <observation>
  --workspace <absolute-path> --path <relative.md>...
  --authorize-markdown once [--authorize-source-sha256 <digest>]
  [--authorize-snapshot once]
  [--fallback-model <id>]
  [--repair-loop <parent_loop> --repair-task <parent_task> --authorize-repair once]
  [--authorize-feedback once | --authorize-draft-correction once [--draft-correction-model <id>]]
  [--stdin-commands once]
  [--credential-source env]
```

所有选项均为 flag/value 对；`--path` 可重复指定 1..256 个不同的现存普通 Markdown
相对路径。拒绝未知选项、重复单值选项、重复路径及缺失值；不接受 `--approved`、
`--max-iterations`、任意 shell 或内联凭据参数。完整解析参数应先于配置读取。

`--stdin-commands once` 是执行期可选 stdin→inbox 桥，预检拒绝该选项。它复用
`loop provider` 的启动首轮 poll、安全边界应用、失败时不污染同身份重试的语义；首轮 poll
返回的第一条预排队命令可在 Markdown 模型调用前生效，其余预排队命令由工作线程继续读取，
可能与首个发送竞争；调用期间到达的取消不能打断在途 HTTP。它不改变
`--authorize-markdown`、路径、checkpoint、验证或一次写入范围，也不新增自动重试。

`--authorize-markdown once` 为必需选项，只接受值 `once`。它表示可信调用者明确授权
本次命令在所列 workspace/path scope 内执行至多一次模型提出的 Markdown 编辑及
同文件验证。CLI 以 `HumanSteerableLoop`、`approved=true` 复用既有 runner；
不能由模型输出、配置中的任意文本或预检成功替代该显式宿主授权。

这里的 `once` 不是 `ApprovalStore` 的 `ApprovalScope::Once` 记录，不创建持久化审批，
没有可恢复的消费账本、跨进程去重或重新执行许可。失败不会自动退款、回滚或重试；
不确定现场必须人工核对，不能给同一任务换新 ID 后盲目重跑。

## 显式供应商失败 fallback（2026-12-28）

`loop provider-markdown` 现在接受一个显式 `--fallback-model <id>`。它只用于一次受控单文件
写入任务中的供应商调用失败切换，不是自动选路或持续重试：

- 主模型在**解析出 action/decision 之前**因可重试的 provider 调用错误（如 429、超时、传输/上游
  失败）结束时，才允许切换到指定的备用模型；只能切换一次，最多两次模型发送。备用模型
  失败后不进行第三次发送。
- 备用模型使用已冻结的独立 route/prompt/provider 绑定，共享同一 TaskRun 的 step、tool、
  model-call 与已报告 token 预算；创建带 `parent_attempt_id` 的 Fallback Attempt，保留主模型
  失败记录并写入 `model_route_fallback`。仍至多执行一次授权范围内的 Markdown 写入及同文件验证。
  两个调用共享 120 秒总期限；当前不提供 Markdown 专用的 `--total-timeout-ms`。
- 主模型已返回可解析响应/action、action 被拒绝、写入后验证失败、无 action 或请求人工输入，
  或已有 pending cancel/pause 时，都不会启动 fallback。已报告 token 预算下，主失败
  用量未知时不会发送备用请求；已知用量沿用现有 TaskRun token 账本，不能当作零成本。
- `--fallback-model` 不能与 `--authorize-feedback once`、`--authorize-draft-correction
  [--draft-correction-model]`、`--check-draft-model` 或 `--repair-*` 组合；重复、空、同于主模型
  的备用 ID 拒绝。普通单文件编辑与 `--append-only once` 均支持这一显式 fallback；快照、
  stdin 命令和现有工作区/审批检查仍按原合同执行，不扩大写入范围。
- 原文授权边界：若同时给出 `--authorize-source-sha256`，该授权覆盖本次显式选择的**主模型和
  fallback 模型**，因为授权原文可能发送给备用端点。启用 `--fallback-model` 前必须核对两份
  配置的供应商、端点、协议、上游模型和正文发送范围；只读/不含原文的任务不因该开关获得额外
  正文披露。预检可追加 `--fallback-model <id>`，成功输出 `fallback_model=checked`，仍不读取
  凭据、不联网、不加载原文、不创建运行文件。
- 该实现仅通过合成/本机 fixture 验证；真实跨供应商 live、实际账单和业务级效果仍未验收。
  没有新增事件类型；沿用失败记录、`model_route_fallback` 和既有预算/Attempt 审计。

## 单文件追加

这是与上方全文替换互斥的另一种写入方式。
当新内容不依赖原文时，使用 `--append-only once`。仅限 `loop provider-markdown`，必须同时给出
`--authorize-markdown once` 和唯一一个 `--path`。不能与原文授权、快照、反馈、草案修正
（含 `--draft-correction-model`）或写后修复参数组合。重复指定或值不是 `once` 均拒绝。

**离线预检**。以下示例假定项目已初始化、模型已配置、工作区中已有 `README.md`。
将示例项目、模型和绝对路径换成实际值，为每次新执行分配未使用的 loop 和 task ID。
预检不接受追加或执行授权参数，只检查通用准备条件，不验证追加专属限制，也不调用模型。

```bash
config=/temp/steerbox/docs-demo/config.json
workspace=/tmp/docs-demo-workspace
steerbox loop preflight-markdown "$config" docs-demo goal-notes \
  loop-notes-01 task-notes-01 relay-chat "Append a release notes heading" \
  "Use a level-two heading without links." --workspace "$workspace" --path README.md
```

**实际执行，可能计费并写入文件**。只有获得调用和写入许可、确认可信 HTTPS 服务及环境凭据引用后，
才在同一 shell 中执行下例。README 中的合成中转地址不能用于真实调用。

```bash
steerbox loop provider-markdown "$config" docs-demo goal-notes \
  loop-notes-01 task-notes-01 relay-chat "Append a release notes heading" \
  "Use a level-two heading without links." --workspace "$workspace" --path README.md \
  --authorize-markdown once --append-only once --credential-source env
```

1. 宿主在本地读取已有文件（允许空文件），按原始字节计算 SHA-256，发送前和响应后复核。
   原文须为 UTF-8，最多 16 KiB，沿用下节的文件权限、单链接和脱敏检查。调用者无需提供摘要。
2. 请求不含 `context_package.markdown_source`。模型和中转服务仍能看到目标、`observation`、
   工作区和授权路径等信息。不要在这些字段中夹带正文或秘密。宿主使用固定动作 ID 和摘要，
   常规审计保留路径、哈希和验证结果等元数据，不把原文或新增片段作为审计正文。
3. 模型必须返回 `complete_loop` 和同路径验证，`edit_markdown` 的 `parameters` 只能有
   `path`、`append`。片段须为非空白 UTF-8 字符串，最多 16 KiB，不含 NUL。拒绝模型提供
   `expected`、`replacement` 或其他额外参数。原文和片段的大小分别计算。
4. 宿主保留原文字节和片段空白。仅当原文非空且不以 LF 结尾、片段也不以 LF 或 CRLF 开头时，
   在两者之间补一个 LF。宿主用原文作 `expected`、拼接后的全文作 `replacement`，走既有写入流程。
   **必须保证单写者**：这是校验后整文件写入，不是原子并发追加。发现版本变化会停止，
   但最后一次检查与写入之间仍可能发生竞争，已发出的请求也可能计费。
5. 至多一次模型调用、一次编辑。写后 `markdown_link_check` 检查同一文件的全部本地链接，
   原有断链也会导致验证失败。失败返回非零，已写入的片段不会自动回滚或重试；先核对现场和历史，
   不要直接重跑，以免重复追加。

模型也可以返回无动作的 `request_human`。此时一笔有效模型响应保留用量和决策，
不执行工具、不重试，编辑任务以失败收尾；CLI 非零退出并报告 `cause=incomplete_decision`。
这不是人工批准或自动续跑许可。附带动作的人工请求仍按非法响应拒绝。

追加模式的合成 runner 和三协议回环测试不代表付费服务验收；本文既有验收数字不涵盖本次新增契约。2026-12-28 在提交 `3bc6723` 的 Chat 协议 append-only 受控任务取得真实写入与链接验证证据，详见[验证计划](PHASE_1_VALIDATION_PLAN.md#2026-12-28-受控-markdown-追加真实闭环chat限定范围)；这不代表其它协议、通用源码任务或完整恢复验收。

## 单文件原文授权

默认仅授权编辑。需要让所选模型看到原文时，先检查配置的中转地址、上游模型和文件内容，
确认整个文件均允许外发。对已经审核的版本运行 `sha256sum README.md`，把结果中
64 位小写十六进制摘要作为 `--authorize-source-sha256` 的值。这里使用文件原始字节，
保留换行和编码细节。不要用包含相对路径的检查点哈希。原文作为用户消息中的
`context_package.markdown_source.content` 发送给当前模型，第三方中转服务也会收到正文。

该选项只用于本次 `provider-markdown`，需要同时给出 `--authorize-markdown once` 和
唯一一个 `--path`。预检拒绝原文授权参数。当前仅允许 Unix 下属于当前有效用户的单链接普通文件，
拒绝特殊权限位、组或其他用户可写、非 UTF-8、超过 16 KiB、脱敏失败或脱敏后变化的内容。
渲染后的各消息内容合计上限为 64 KiB。模式匹配无法识别所有敏感信息，调用者仍须检查原文。

准备、模型调用前和响应返回后均核对原文摘要，模型提供的 `expected` 也须匹配。
发现变化时停止执行，已发送的请求仍可能计费。上述检查无法阻止其他进程并发写入。
此模式使用宿主生成的固定动作标识和摘要，避免模型在这两个审计字段中回显原文。

## 配置、凭据与运行前检查

- Loop ID 不可使用 `step-1`。启用写后反馈、写前草稿修正或用 `--check-draft-model`
  预检草案备用模型时，也不可使用 `step-2`。显式 provider-failure fallback 使用
  `step-1:fallback:1`，不受该 `step-2` 限制；普通单步仍允许 `step-2`。
  这些是本次运行的步骤名称冲突检查，不读取历史账本。
- Markdown 预检和执行都要求所选 profile 配置 `auth_ref`，包括 OpenAI-compatible
  Chat。缺少引用会在准备请求时被拒绝。预检只检查本地绑定。执行默认拒绝解析凭据，
  显式传入 `--credential-source env` 才会在 HTTPS transport 边界解析 `env:NAME`。
  真实凭据应通过获准的环境注入方式提供，勿写入配置、命令行、shell 历史、模型输入或审计。
- 不带模板初始化时，`model_profiles` 为空。新项目可用 `setup <project_ref> --template examples/relay-profile.json`
  导入合成模型配置，项目身份和数据目录由新项目名决定。已有配置不会被覆盖。
  `config profiles` 仅显示本地模型元数据和凭据引用是否配置，省略 endpoint 和引用值，
  不验证凭据可用性。见[合成配置](../examples/relay-profile.json)及
  [首次配置和预检命令](../README.md#首次配置与离线-markdown-预检)。已有项目只合并单个
  profile，保留原配置的项目身份、路径及其他 profile。
- 默认模型请求包含 `objective`、调用者提供的 `observation` 和工作区、授权路径等元数据，
  不会自动读入目标文件原文。`--path` 用于限定操作范围。非追加模式下模型返回的 `expected`
  仍须精确匹配实际原文。演练只使用可公开的合成 README 内容。勿将实际文件正文或秘密
  粘贴到参数、shell 历史或 `observation`。
- 复用 `prepare_markdown`、`validate_runtime_paths` 和双协议 runner，支持既有
  OpenAI-compatible/Anthropic 分派，不降低 HTTPS、重定向或重试限制。
- workspace 必须绝对；授权目标沿用 scope、普通文件、single-link 和 no-symlink
  门禁。runtime `.steerbox` 及必要父目录须已存在，不为运行自动初始化。
- 打开 stores 前检查 events、commands、model 成功/失败及两锁、tool 及其锁、checkpoint、
  trace、side-effect 和 state 共十二条目的地。canonical runtime 与 workspace 不相等，
  双向不嵌套；可使用 `data_root/workspace` 与 `data_root/.steerbox` 兄弟布局。
- 实际运行必须重查门禁，不能把另一次 `preflight-markdown` 的通过结果当执行许可。
  library 的共址兼容不变；双向目录隔离是 CLI 的额外要求，不是原子 OS sandbox。

执行沿用 runner 的历史身份 guard：检查 EventLog 和成功/失败模型记录，拒绝重复
loop/task/next-call 身份及不可用历史；不只检查已完成记录。该阶段会读历史，
store 打开或锁查询可能产生运行文件，故实际 run 不承诺零磁盘写入。
预检中的 `history=not_checked` 不适用于实际执行；历史 guard 也不是恢复入口。
完整身份规则及并发限制见 `PROVIDER_RUN_IDENTITY_GUARD_CONTRACT.md`。

## 动作、验证与结果

运行期间可用 `steerbox command cancel <config.json> <loop_run_id> <command_id> <actor_ref>`
请求取消。控制器在模型调用和 Markdown 编辑前处理收件箱。测试分别验证启动前取消使
模型发送次数为零，以及模型返回时排队的取消保留模型审计、原文件和零写入检查点。
已开始的编辑不会被异步中断。通过 `command show` 和 `execution show` 复查生效情况。

也可以[请求人工接管](BOUNDED_READONLY_PROVIDER_CLI.md#人工接管)。在编辑前生效时，
已报告的模型用量仍结算，编辑不执行。若工作区副作用不确定，则等待人工核查，不能按成功接管处理。

本命令默认至多调用一次模型，接受至多一次授权范围内的 `edit_markdown`，并要求同文件
`markdown_link_check`。请求中的 `tool_summary.action_schema` 描述完整动作结构、各模式的参数
和同路径验证要求。成功必须到达 `CompleteLoop`/`Completed`；`RequestHuman`、
无动作或其它未完成结果不算成功，返回执行失败分类，不输出成功摘要。
不能把模型自报完成当成产物验证。

需要修正断链时，在单个 `--path`、`--authorize-markdown once` 和
`--authorize-source-sha256 <digest>` 的基础上加 `--authorize-draft-correction once`。
它与 `--authorize-feedback once` 互斥。首稿通过写前检查时只调用一次。
仅当写前检查发现本地断链，才允许再次发送已授权原文，可能额外计费。默认仍使用同一模型。
准备使用备用模型时，可先在单路径 `loop preflight-markdown` 命令后追加
`--check-draft-model relay-backup`。成功输出包含 `draft_model=checked`。
预检检查主备模型 ID 不同、已配置 `reported_token_limit` 及备用路由能否构建。
预检不加载授权原文、不检查凭据或网络，也不授权执行。实际执行仍须核验原文摘要。

指定 `--authorize-draft-correction once --draft-correction-model relay-backup` 时，
须配置不同的本地模型 ID 和 `reported_token_limit`。此选项授权备用中转商接收同一原文，
请先核对两个端点。首稿通过不调用备用模型；断链才创建直接关联首轮的 Retry Attempt。
两次传输共享 120 秒期限。网络错误、认证失败或写入后的失败不会触发该切换。
授权事件的 `alternate_authorized=true`（旧记录为 `switched_model=true`）仅表示允许切换。
用 `markdown_draft_attempt_switched` 核对子 Attempt，再用调用记录核对用量；授权和切换事件均不是计费凭据。
两次请求共用 TaskRun 和已配置的已报告 token 预算。修正提示包含断链数量和事件序号。
设置 `reported_token_limit` 后，首稿缺少输入或输出用量时不发送第二次请求。
可解析的部分用量保留已知值；Responses 若提供了用量对象却缺少其中一个计数，
会在解析阶段失败，不能将缺失值当作零。此限制不代表首个请求没有计费。
新授权事件记录第二步路由 ID、供应商、本地模型和逻辑端点标识，不记录端点 URL。
结果查询会核对这些标识；没有该字段的旧授权仍按同模型规则核验。
对两轮修正，查询还核对两次开始事件的预算上限。若配置了上限，首稿用量必须完整、相加不溢出且严格低于上限。
同模型沿用原 Attempt，切换后第二轮编辑、验证和完成归属子 Attempt。旧式同模型记录可整链缺少 Attempt，
但不能混用身份或填写空白值。预算或身份不符、变更路径与检查点冲突时，已结束的运行也不能据此判为成功。
两稿都断链时不写文件。整个过程最多写一次，写后仍须验证实际文件。
写后失败不会自动重写或回滚。草案修正不产生总结用的 `feedback_status`。

另加 `--authorize-feedback once` 可在编辑经本地验证后，请同一个模型总结验证结果。
第二次请求可能额外计费，两步共用 TaskRun 的调用次数和已启用的已报告 token 预算。
宿主只传入是否实际修改、验证状态、内容哈希是否匹配、断链数。原目标、原观察、
路径、原文和替换内容均不进入总结请求。总结不授予工具权限，只接受无动作的完成决定。
验证失败、取消或已报告用量达到上限会阻止总结请求。总结失败后保留已发生的修改，
不自动重写或回滚。使用 `execution summary` 复查 `verification_status` 和
`feedback_status`。总结状态为 `pending`、`completed`、`failed`、`skipped` 或
`unconfirmed`，未启用反馈的旧单步记录省略该字段。
沿用 PolicyGate、checkpoint、trace、side-effect 和模型/工具审计，不能绕过预算或授权。

controller 的 expected/replacement 与 checkpoint hash 上限为 2 MiB；Markdown tool
verifier 完整读取至多 2 MiB 并严格拒绝无效 UTF-8，不验证 16 KiB 展示前缀后报成功。
`read_file` 的 16 KiB 展示截断和独立 snapshot 的 1 MiB 限额不变。
对已用 `--authorize-source-sha256` 授权的单文件，加 `--authorize-snapshot once` 可在写前
保存一份原文。快照存放在事件日志同级的私有 `markdown-snapshots/` 目录，包含完整原文。
捕获失败或原文已换版时，执行会在写入前停止。启用快照时，替换内容也须在 1 MiB
恢复读取上限内。操作结束后快照保留。恢复需要独立授权和恢复入口。
限制及 hash 域见 `BOUNDED_MARKDOWN_RUNTIME_GATES.md`。

运行结束后，CLI 在写 StateStore 派生投影前重新检查目的地和 runtime/workspace 隔离；
单步替换、追加和写后反馈可从事件重建 TaskRun、Attempt、模型与工具扣账及已启用的 Token 结算。
首轮已验证但额度不足以发送反馈时，文件保留、任务失败，不再请求模型。暂停不清零已用额度。
写前草稿纠正也记录上述历史。首稿拒绝计一次验证失败，同模型继续原尝试，换模型则另开
直接关联父项的 Retry 尝试。第二轮发送前暂停或取消不会重复结算首轮用量。
纠稿后写入并验证通过才清零连续失败计数。查询发现新历史缺少轮间证据或用量错配时，
不能认证交付。写后跨运行修正会另建任务，详见下文。重建记录不恢复授权，也不会自动续跑。
若执行与投影都失败，仍返回 `EXECUTION_FAILED` 分类。取消、执行与收尾同时失败、
执行与投影同时失败时，错误后附安全分类 `cause`、`close_failed` 和 `projection_failed`。
原始执行错误与收尾错误可在 runner 的 `MarkdownRunAndCloseFailed` 中分别检查。
执行成功而投影失败返回固定 `PROJECTION_FAILED` 分类，不能输出成功摘要。
编辑后验证、审计或投影失败不证明 workspace 未变；需检查现场，不自动重做。

错误输出按参数、配置、scope/runtime、执行或投影阶段固定分类，不回显底层错误正文、
凭据、endpoint、auth_ref 或调用者输入。执行/投影错误的静态正文分别为：

```text
provider-markdown execution failed; audit or workspace may have changed; no automatic rollback
provider-markdown state projection failed; audit or workspace may have changed; no automatic rollback
```

`MetadataProgress` 将 subject ID 替换为固定 `bounded-markdown`，移除原始 subject ID、
summary 和 progress 计数，只保留封闭 subject/status 枚举，经 reporter 输出为
`<subject> bounded-markdown <status>`。这是 lifecycle 反馈，不是 token streaming，
阶段 completed 也不等于整个执行已成功。

执行与投影均成功时 exit0，生命周期输出之后的结果摘要固定为一行：

```text
decision=CompleteLoop loop_status=Completed scope=markdown
```

失败 exit1，可能已经输出 lifecycle 行，但不输出成功摘要；main 在固定分类错误之后
附静态 usage。精确输出及退出码的实测状态由本片结果登记，不将本段源码合同当作测试通过。

## 追加验收记录（2026-12-13）

新增 `src/provider_markdown_http_tests.rs`，在测试专用 loopback HTTP 服务器上通过真实
`HttpProviderTransport` / `HttpAnthropicTransport` 运行三种显式协议。测试实际经过 CLI 私有
`run_with`、路径门禁、协议适配器、controller、workspace 编辑、Markdown 同文件验证、
EventLog/ModelCall/Checkpoint/SideEffect 审计和 State 投影；使用合成 bearer/x-api-key，
凭据不进入请求 body 或审计。覆盖中文带空格 workspace、成功编辑、重复身份零重放、
生成截断、声明长度大于正文的 HTTP 中断、验证失败后保留已发生编辑且不报成功。
本片仍不是独立进程 CLI、TLS、真实供应商、真实凭据或 live mutation 验收；loopback
明文 HTTP 仅由测试专用 transport builder 显式开启，生产 HTTPS 校验未放宽。

## 写后单次修正

适用于原运行单次调用已写入、链接验证失败，且当前仍有断链的情况。先运行
`execution diagnose-markdown` 确认原工作区、路径、内容和剩余预算。核实原写入结果后，
以相同项目和目标、新的 Loop 与 TaskRun ID 调用 `loop provider-markdown`，追加：

```text
--repair-loop <原Loop> --repair-task <原TaskRun> --authorize-repair once
--authorize-markdown once --authorize-source-sha256 <当前失败文件的SHA256>
```

只允许一个文件，不能同时请求草案修正或反馈。当前文件将发给所选模型，可能产生费用。
修正命令的模型参数可以指定另一份已配置的本地模型 ID。切换中转商前，核对新配置的
端点、协议、上游模型和正文发送范围，再对当前文件重新授权。切换不会重置原预算。
这是新 TaskRun 的显式选择，不是原写任务的自动重试。用 `model-call coverage` 与
`model-call usage` 的 `--by-task` 输出分别核对父子任务，评估总成本时要计入两者。
原运行和当前配置都须有 reported token 上限，取较小值，继承原用量。额度未知或耗尽不发送；
单次响应仍可能超过剩余值。原运行保留失败状态，用新运行 ID 查询结果及复验产物。

例如父调用已用 5 Token，原上限 10，修正时配置上限 7，则发送前只剩 2。
若子调用又用 5，子任务累计账本显示 10，本次新增为 5；不能把父任务的 5 与累计的 10 再相加。
子任务从独立的 Initial Attempt 开始。即使子 Loop 已完成，若记录的任务尚未收尾、
领取和父历史不一致、输入输出明细错配或子步骤失败，查询也不会认证交付。

同一运行目录内，修正先独占创建子 Loop、子 TaskRun 和父 Loop 对应的
`markdown-repair-*.claim`，再启动子运行并记录 `markdown_repair_claimed`。
领取后取消、失败或崩溃不自动释放，不支持链式修正。部分领取可能占用新 ID；
应核对事件、调用和工作区，不要删除领取文件重试。备份恢复须保留完整运行目录。
即使进程在启动事件前退出，普通供应商运行也会拒绝复用已领取的子 Loop 或
TaskRun ID。只有确认是独立的新任务时才使用新身份，换 ID 不解除父任务的修正限制。
供应商执行入口以及 `loop readonly`、`loop fixture`、`dev markdown` 都会在启动前检查领取标记。
同一事件日志上的普通供应商运行和修正互斥，竞争时返回 `runtime writer busy`。
不同日志或外部程序仍能并发修改工作区，应避免同时写入同一目标。

## 查询执行结果

```sh
steerbox execution summary <config.json> <loop_run_id> <task_run_id>
```

使用本次运行的两个 ID 查询历史证据。查询成功时读取 JSON 的 `status` 字段判断任务结果。
`success` 表示历史记录支持成功结论，`partial` 表示证据不足，`failed` 和 `cancelled`
分别表示失败和取消。身份不匹配、无法确定运行类型或日志不可读时，命令可能以非零状态退出。
查询不访问工作区，也不会重发模型请求。当前文件内容是否仍匹配需另行核对。
有任务生命周期记录时，Loop 完成但 TaskRun 尚未成功收尾的历史不能认证产物；
缺末尾收据或尝试身份、模型与工具扣账、已启用的逐笔用量不符时返回 `partial`。
写后断链的修正还要求父任务与尝试均已失败收尾，
且该次调用、工具、验证失败和 Token 结算与账本一致。无生命周期的旧日志仍按原证据判断。
单次写入的成功证据要求按顺序记录一对检查点，写前的 `expected_after_hash` 必须与写后观察值一致。
旧记录缺少预期哈希、两者冲突或检查点重复时，原本成功的运行只报告 `partial`。查询不会改写旧日志。

汇总中的 `refs.event_sequences` 列出本次执行的事件序号，可回查运行开始、步骤、
策略、文件变更和验证事件。`model_rows` 和 `failure_rows` 按 TaskRun 分别索引模型调用
及失败日志。`tool_rows`、`trace_rows`、`checkpoint_rows` 和 `side_effect_rows`
分别索引工具、跟踪、检查点与副作用日志。每份 JSONL 从第一条非空记录开始编号为 1，
先编号再筛选，空行不计入。引用用于定位当前日志中的记录，文件重排后需要重新查询。
失败和证据不足的执行也能有引用，判断结果仍需检查 `status`。
写后验证失败时，如果失败记录能关联同一步骤已完成的链接检查，
`verification_sequence` 指向该检查。此引用用于诊断，历史结果仍为 `failed`。

单步写入后发现本地断链时，若模型失败终态、策略、工具、检查点和副作用记录能相互核对，
摘要还会给出 `failure`。以下示例表示**当时已记录内容变化，随后检查发现两处断链**：

```json
{
  "stage": "post_write_verification",
  "reason": "missing_local_links",
  "missing_local_links": 2,
  "write_recorded": true,
  "next_step": "diagnose_markdown"
}
```

这是 `failure` 字段的值，不含文件名、链接或正文。证据缺失、相互冲突或写入前后哈希相同时省略该字段；
省略不代表未发生写入。后续补齐链接或另行修正不改变原记录。要核对当前文件，使用下方的
[`execution diagnose-markdown`](#诊断写后失败)。提示本身不授权重试、恢复或再次写入。

非计划执行的成功汇总可另含 `verified_artifact`，仅在写入、变更、检查请求、检查完成和
验证结论与模型调用起止事件属于同一非空 attempt，调用 ID 明确，变更路径匹配写后检查点，且结论显式引用
该检查时提供。它只含五个数字：`verification_sequence` 和 `outcome_sequence` 分别定位
检查完成与验证结论事件；`tool_started_row`、`tool_completed_row` 定位检查工具的两条记录；
`artifact_checkpoint_row` 定位写后检查点。行号沿用上述先编号再筛选规则。缺少明确关联时
省略整个字段，旧历史的成功判定不变。引用不包含路径或正文，不证明当前文件仍然有效。

## 复验当前产物

```sh
steerbox execution verify-markdown <config.json> <loop_run_id> <task_run_id> <absolute-workspace> <relative-path>
```

使用执行时的两个 ID 和同一个相对路径。命令先核对历史成功记录、验证序号、文件变更
事件和检查点，再对指定工作区里的文件计算哈希。哈希匹配后，用同一份内容检查当前
本地链接。命令不发送模型请求、不写文件，也不将复验结果追加到历史。

退出码 `0` 表示 `verified=true`。退出码 `2` 表示已输出 JSON 但未通过，
可查看 `artifact_status` 区分证据不足、路径不符、文件不可用、内容变化和断链。
未执行的检查返回 `null`。参数、配置或历史读取错误时退出码为 `1`。
`verification_sequence` 指向原验证事件。检查点未绑定原工作区根目录身份，
复验仅证明本次读取的内容和检查时的链接状态，不能授权恢复或再次写入。

### 诊断写后失败

```sh
steerbox execution diagnose-markdown <config.json> <loop_run_id> <task_run_id> <absolute-workspace> <relative-path>
```

此命令核对写前意图、失败检查点、已完成的写入和恢复事件，然后检查指定工作区的当前文件。
内容仍匹配检查点时，退出码 `0` 表示已完成链接检查。
查看 `artifact_status` 和 `missing_local_links` 判断当前链接是否通过。
新版本在 Markdown 编辑开始事件中记录预检工作区的根目录指纹（规范路径、设备号和 inode 的摘要）。
失败诊断的 `workspace_root_matches` 为 `true` 表示当前目录身份匹配，`false` 表示不同，
旧记录或无法比对时省略。指纹存在但格式损坏时按证据不足处理（退出码 `2`）。
副本即使内容相同也可能不匹配。目录比对结果本身不改变只读诊断退出码，
不证明目录在两次检查之间未被替换，也不授予后续修正权限。

新版本在已解析的模型调用启动事件中记录当时的 `reported_token_limit`。
原工作区和文件内容匹配、单次编辑写后验证失败且调用证据完整时，
`remaining_reported_tokens` 为历史与当前上限的较小值减去该次输入和输出用量，最低为零。
例如原上限 10、已用 5，当前上限改为 20 仍剩 5，改为 4 则剩 0。
零表示已耗尽；缺少任一上限、缺用量、记录重复或涉及多次调用时省略，不能按零消耗处理。
这只是该次失败运行的只读核算，不是跨运行的余额预留，也不允许据此直接重发。

可识别失败写入时，诊断还检查父 Loop 的领取路径。若 `repair_slot_occupied=true`，
即使日志只见子运行启动而没有领取事件，也省略剩余预算并拒绝重发。占用不证明已发送、
仍在运行或已结束，须另查子运行、调用与产物。值为 false 仅表示检查时未见该路径，
并不授权修正；并发竞争仍以独占创建为准。

内容漂移、路径不符、文件不可用或证据不足时返回 `2`。
参数、配置或读取历史失败时返回 `1`。输出保留 `history_status=failed` 和
`verified=false`。命令只读，恢复授权和实际恢复需要另行处理。

## 验证与未交付边界

本片验收须使用合成配置、注入式响应及临时授权 workspace，核对参数/授权先拒绝、
双协议、十一目的地与双向隔离、历史身份、默认凭据拒绝、真实编辑/同文件验证、
执行错误优先和投影失败不报成功。既有纯预检的零写入合同仍独立成立。
定向75项、全量1284项、严格Clippy/build/fmt/diff及独立规格/质量审核通过；
完整命令与提交/合入复验见`/temp/codex/steerbox-validation/markdown-execution-cli-20261123/RECEIPT.md`。
未执行真实配置/凭据或live LLM验收。进程测试只覆盖其实际
执行的参数、路径/隔离和默认凭据拒绝；双协议成功编辑、历史 guard、非完成结果、
投影单独/双重失败及进度字段清除另由注入式 CLI 单元测试覆盖，不能称作进程成功或 live 证据。

不交付任意文件/Bash、多步写入、自动重试、自动选路/自动升档、后台 worker、
调用期间 status/cancel 或完整恢复；显式一次 provider-failure fallback 已由本节顶部
“显式供应商失败 fallback”覆盖，不等同于自动 fallback 或 live 验收。`execution` 历史查询、inbox Resume 和状态投影
不等于跨进程续跑；身份 guard 不保证原子认领或 exactly-once。
本片实际代码链已独立复审；真实环境的写链审查及获准live E2E仍是放行门禁，
本片不代表完整Phase 1完成。
