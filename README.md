# steerBox

[简体中文](#简体中文) | [English](#english) | [README_CN.md](./README_CN.md) | [README_EN.md](./README_EN.md)

[八项智能体能力对照与复审基线](./docs/AGENT_CORE_CAPABILITY_BASELINE.md) · [Phase 1 交付状态](./docs/PHASE_1_DELIVERY_STATUS.md)

## 本地安装与初始化

在仓库根目录执行。需要 Rust、Cargo 和对 `/temp/steerbox` 的写入权限。

```bash
cargo install --locked --path . --root "$HOME/.local"
"$HOME/.local/bin/steerbox" init my-first-project
"$HOME/.local/bin/steerbox" config validate /temp/steerbox/my-first-project/config.json
```

`setup` 和 `runtime init` 也可初始化项目，三者选一个即可。已有配置不会被覆盖。
使用 `steerbox --help` 或 `steerbox -h` 在 stderr 查看完整用法；普通运行失败不再附带整份手册。
项目数据目录所在的文件系统须支持硬链接。初始化先写完配置，再发布 `config.json`。
初始化只创建本地运行数据，不配置模型凭据。远程 Git 安装需先确认目标提交已推送且可访问。

异常重启后，先用 `steerbox recovery report /temp/steerbox/my-first-project/config.json`
只读核对任务、暂停、审批、委托和调用记录。返回 2 时查看 JSON 中的 `sources` 及未决项；
返回 0 也不授权重跑。不会发送模型请求、修复日志或唤醒子代理。
详见[崩溃恢复边界](./docs/CRASH_RECOVERY_BOUNDARIES.md)。

本地工具链可用且默认 Cargo registry 已缓存锁定依赖时，可运行 [`bash scripts/verify_local_install.sh`](./scripts/verify_local_install.sh)
离线安装临时调试版。脚本需要 `jq`，检查参数拒绝、合成中转模板初始化、防覆盖、Markdown 预检、
发送前取消和零调用对账，以及默认禁用凭据解析时的失败分类、任务用量与工作区不变性。
脚本还会在独立项目中验证本地 `dev markdown` 写入和链接检查。该命令不支持 `--dry-run`，
在 `auto` 或 `approved` 后追加参数会在加载配置前报错。不要用旧版命令附加该选项试写。
脚本退出时清理临时安装和测试项目，不替换日常使用的程序，也不验证真实凭据或供应商连通性。

运行 `bash scripts/verify_local_install.sh --committed` 可检查当前 HEAD 能否独立安装。
脚本使用 Git 和 tar 提取本地提交，校验归档提交 ID，从同一快照读取源码和示例模板。
输出的 `install_source=committed sha=...` 标明验收版本。该模式仍使用离线调试构建。

要验证本地发布包，运行 `bash scripts/verify_local_install.sh --release-package`，不与 `--committed` 同用。
此模式需要 GNU tar、sha256sum、install 和 cmp，从同一 HEAD 离线构建 Release 程序并打包中转模板。
脚本检查包内清单、文件类型和解包前后的摘要，再仅使用解包目录里的程序和模板执行上述检查。
成功时输出 `release_package=passed`、提交号和三项 SHA-256。临时包退出即清理，不发布，也不替换已安装版本。

两种提交快照模式还需缓存测试依赖并允许本机回环连接。测试进程用合成响应模拟三种协议间的六种切换，
安装程序独立复验 README、估价和[交付费用](./docs/PROVIDER_PROTOCOL_MATRIX.md#每份验收合格交付的模型成本)。
每种方向通过后输出一次 `installed_draft_delivery=passed`。该检查不连接真实中转，也不产生模型费用。

### 离线预览源码修改

在仓库根目录用[固定样例](./docs/AGENT_CORE_CAPABILITY_BASELINE.md#固定对照任务empty-sum-v1)试算一次单片段替换。
该例不需要初始化、模型或凭据。请先核实目标版本；下面仅对仓库内已知的合成样例直接计算原文摘要。

```bash
workspace="$PWD/docs/fixtures/empty-sum-v1"
before=$(sha256sum <"$workspace/src/totals.rs")
printf '%s\n' '{"expected":"let mut total = i64::from(values[0]);\n    for &value in &values[1..] {","replacement":"let mut total = 0_i64;\n    for &value in values {"}' |
    steerbox dev preview-source "$workspace" src/totals.rs "sha256:${before%% *}"
```

预期 `status=preview`、`start_line=2`、`written=false`、`tests_run=false`。前后摘要各自覆盖完整文件字节，
不含路径。命令不输出正文、不写文件、不运行测试、不授权后续写入。预览成功不代表代码正确。

仅支持 Unix 上绝对工作区内 `src/` 下已有的普通源文件（rs、py、go、js、ts、tsx、jsx、c、h、cpp、hpp、java）。
要求规范相对路径、无隐藏路径分量、无符号链接或硬链接，文件属于当前用户，无组写、其他人写或特殊权限。
原文与候选均为不超过 16 KiB 的 UTF-8 文本，不含 NUL，须通过本地脱敏检查。标准输入上限 64 KiB，
只接受包含 `expected`、`replacement` 两个字符串的单个 JSON 对象。原片段不能全为空白，须逐字节唯一匹配，
包括换行；重叠匹配、内容不变或结果全为空白均拒绝。正式写入仍需重新核实版本、审批和独立验证。

### 离线预检源码读取

在已初始化并配置模型的项目中，使用上面固定样例的工作区和原文摘要。指定模型配置中的供应商标识。

```bash
steerbox loop preflight-readonly "$config" "$project" goal-check loop-check task-check "$model" \
    'Inspect sum' 'Check empty input' --workspace "$workspace" --max-iterations 2 \
    --share-source-with "$provider" --source src/totals.rs "sha256:${before%% *}"
```

可重复列出最多 16 个不同的源码文件，不能混用 Markdown 的 `--path`。预检只检查本地配置、版本和路径，
不连接模型、不检查凭据或历史。`loop provider-readonly` 拒绝这组源码参数。
库调用方使用 `prepare_source_readonly` 并注入传输实现时，传输方可见工作区绝对路径、授权路径及摘要，
后续请求可含模型所选文件的正文。注入真实传输前须另行确认接收方、外发范围和费用。

需要生成补丁时，宿主可显式调用 `ForegroundProviderRun::prepare_source_proposal`，传入同一供应商标识和原文摘要，
限定 1 至 8 个 `src/` 下的文件，单文件最多 16 KiB，合计最多 32 KiB。成功提案至少需要两次模型请求：
可先对一个已授权文件按摘要做固定字符串搜索（最多 12 条、每条最多 512 字节），随后读取并验证同一文件，
再为上一次读取的文件提案；搜索不是必需步骤，也不能替代源码读取。搜索结果与读取正文会进入后续模型请求，
因此只可授权愿意外发给所选传输方的文件。`request_human` 不返回补丁。
宿主从 `outcome.source_proposal_decision()` 取得含源码的原始决策，私下交给下方 `review-source-set` 审查，
沿用请求前的完整清单。不要记录正文。此入口仅支持注入传输，提案不授予写入或测试权限。

### 授权生成源码提案

正式命令单独授权。仅使用自己核对过的配置，尤其是中转 HTTPS 地址、协议、模型别名、环境变量引用和费用。
首轮会发送任务、观察、工作区绝对路径、文件名和摘要；后续请求可发送已验证的源码正文。
不要使用未审查的仓库配置，也不要将预检输出自动转成授权。摘要绑定请求范围，不证明中转的上游身份。

先准备持久的私有目录 `$out`（绝对路径，当前用户所有，权限 0700，支持硬链接，在工作区和项目数据目录之外）。
下面是 Bash 示例，沿用上面的配置和样例。每次新任务使用独立的 loop 和 task 标识。

```bash
scope=("$config" "$project" goal-sum loop-sum-1 task-sum-1 "$model"
    'Propose a fix for empty input' 'Inspect sum' --workspace "$workspace" --max-iterations 2
    --share-source-with "$provider" --source src/totals.rs "sha256:${before%% *}"
    --proposal-dir "$out" --credential-source env)
steerbox loop preflight-source-proposal "${scope[@]}"
```

默认/`--retain-task once` 预检不联网、不解析凭据、不读取事件历史；显式加
`--require-verification-history once`（须配合 `--after-verification`）时，按合同核对同一配置
EventLog 中的 source verification provenance。`--retain-task twice` 为同一 root 预留两个 cycle 的
固定预算并在预检中暴露 `task_handoff_cycles=2`。`--continue-task <parent_attempt>` 会只读检查已有
root 的 EventLog/状态（不打开 stores 或创建 lock 文件），在预检中暴露 `task_continuation` 与
`continuation_history_checked=true`，且把该历史和目标纳入授权摘要。追加
`--check-credential once` 可在预检时只解析所选 profile 的 `env:NAME` 引用并确认环境变量可用，成功
输出 `credentials_checked=true`；它不构造 transport、不联网、不验证凭据值或余额，也不进入
`authorization_sha256`（现有 resolver 仍会拒绝空值或含控制字符的值），运行入口不接受该
选项。确认外发范围和费用后，单独将本次
`authorization_sha256` 赋给 `approval`。以下命令**会调用供应商，可能收费**，示例最多两次请求，
不切换模型、不自动重试：

```bash
steerbox loop provider-source-proposal "${scope[@]}" --authorize-proposal "$approval"
```

成功时 `status=proposed`，工作区未改，未运行测试。私有原始决策在 `$out/proposal.json`（0600），
核对 `decision_sha256` 后可作为下方审查命令的输入。配置、版本、目录或请求范围变化须重新预检。
若异常中断、出现 `.proposal.pending` 或交付未确认，保留两个文件的现场，先查 `recovery report` 和账单。
循环完成不代表私有提案已交付；报告不检查外部提案目录。不要更换标识重发或把暂存文件直接用于审批。

旧写入者停止后，用初始化时显示的事件日志路径 `$events` 和原标识进行离线核对：

~~~bash
steerbox recovery compare-proposal "$events" loop-sum-1 task-sum-1 "$out" "$approval"
~~~

末尾的原授权摘要可省略，此时 `scope_match=null`。退出码 0 只表示正式文件独存、循环完成、内容与暂存回执
一致且提供的摘要未发现错配；2 表示仍需复核，1 表示无法安全核对。命令不输出正文、不发布文件、不重发请求，
也不授予恢复或写入权限。参见[异常停机核对步骤](docs/CRASH_RECOVERY_BOUNDARIES.md#源码提案断点核对)。

### 离线审查源码提案

沿用上例的 `workspace` 和 `before`。将**未经重新序列化**的决策 JSON 作为标准输入，不能先经过会合并重复键的工具。
这里读取的是决策正文，不是供应商的 HTTP 响应外壳。格式示例见[合成提案](./tests/source_proposal_cli.rs)。

```bash
steerbox dev review-source "$workspace" src/totals.rs "sha256:${before%% *}" < response.json
```

只接受 `complete_loop`、非空摘要、一个 `propose_source_patch` 动作和 `preview_source` 验证器。
虚拟根必须是 `/workspace`，唯一允许路径、修改和验证目标都必须与命令行指定的路径一致。沿用上面的大小、文件与版本限制。
成功时返回 `status=proposed`、前后摘要、起始行、`written=false`、`tests_run=false` 和 **含源码正文的 `patch`**，请勿将输出写入公共日志。
命令不联系供应商，不能核实模型身份、生成是否截断或费用。提案不代表批准，更不代表修复成功。

若决策基于多个文件，可对同一份原始决策检查整组版本。下例仍用固定样例，允许提案从两个文件中选一个。

```bash
lib_before=$(sha256sum <"$workspace/src/lib.rs")
steerbox dev review-source-set "$workspace" \
    --source src/lib.rs "sha256:${lib_before%% *}" \
    --source src/totals.rs "sha256:${before%% *}" < response.json
```

列出 1 至 8 个不同路径，原文合计不超过 32 KiB。使用决策所依据的版本摘要。即使只改一个文件，
其余文件缺失或版本不符也会拒绝。成功结果另含选中的 `path`，仍只返回一个补丁。文件逐个核对，
没有锁定整个工作区。需要把这些版本一直绑定到写入时，使用下面的整组审批入口。

### 本地批准一次源码写入

仅限可信操作者在独占的 Unix 工作区使用。先备份原文件，或确认能从版本控制精确恢复。
不要在仓库的固定样例上直接写入。工作区和项目运行目录不能相互包含。使用上面的补丁格式，
先检查原文和实际替换文本，再核对预览返回的完整候选摘要。**不要把预览输出自动传给批准参数。**

以下命令中的 `config` 是已初始化项目的配置文件，`workspace` 是待修改项目的绝对路径，
`relative` 是授权的相对源码路径。`before` 和 `approved_after` 均为带 `sha256:` 前缀的完整小写摘要。

```bash
steerbox dev preview-source "$workspace" "$relative" "$before" < patch.json
# 人工检查补丁和摘要后，再单独执行：
steerbox dev apply-source "$config" fix-001 "$workspace" "$relative" "$before" --approve-once "$approved_after" < patch.json
```

运行键（例：`fix-001`）限 1 至 64 个英文字母、数字、下划线或短横线。每次委托使用新键，
对应 `goal-fix-001`、`loop-fix-001` 和 `task-fix-001`。写入前核对审批、待处理控制命令和文件版本。
成功返回 `written=true`、`bytes_verified=true`、`tests_run=false`。只确认写后字节与批准内容一致，
没有调用模型、编译或运行测试。命令行标志代表本地调用者的明确授权，不提供独立的人类身份认证。

从模型提案发布时，审核和应用必须使用同一个来源选择器。`loop_run_id`、`task_run_id`、`attempt_id`
须取自本次已完成运行的事件记录，不能猜测或借用其它运行值；授权值必须与调用
`provider-source-proposal --authorize-proposal` 时传入的值完全一致。沿用同一份未经重新序列化的决策 JSON、
完整文件版本清单、项目配置和新运行键：

```bash
proposal_source=(--proposal-source "$proposal_loop" "$proposal_task" "$proposal_attempt" "$out" "$approval")
steerbox dev review-source-set "$workspace" --bind-approval "$config" fix-002 "${proposal_source[@]}" \
    --source src/totals.rs "sha256:${before%% *}" < "$out/proposal.json"
# 人工检查提案后，将核准的 approval_sha256 传给下一条命令。
steerbox dev apply-source-set "$config" fix-002 "$workspace" --approve-once "$approved_set" "${proposal_source[@]}" \
    --source src/totals.rs "sha256:${before%% *}" < "$out/proposal.json"
```

审核与应用会重新核对提案事件、TaskRun、Attempt、完成事件、授权摘要及私有决策字节；审批摘要绑定该来源身份，
来源不符、审核后漂移或一次性审批重放会被拒绝。成功事件和回执仅保存来源元数据，不保存提案正文。
人工提供而非来源已验证模型提案的决策，须在审核与应用两处改用 `--unbound-manual`；结果会明确标记
`unbound_manual`，不声称模型来源。此校验依赖本地事件日志和私有文件，不能证明中转的真实上游模型身份；
事件日志 writer lock 只协调遵守同一锁协议的本地写入者，不防拥有文件写权限的进程绕过锁直接改写。

供应商整组响应可通过库 API `review_scoped_provider_response` 按明确协议验证生成终态、输入和输出用量，
再审查严格原始决策及调用者提供的整组文件版本。宿主必须保留发起模型请求时使用的原始版本清单，不能在收到响应后刷新摘要。
该 helper 只复核响应，不执行写入。批准摘要绑定项目、运行键、工作区、整组原文版本和唯一候选。写入前复核整组，写入后核对候选及其余成员的版本。
仍须保持工作区独占。逐个读取无法提供整组文件的原子快照。写后核对失败时，按命令提示核对现场和审计记录。

成功输出的 `verification_result` 与同一运行的 `source_bytes_verified` 事件对应。
用 `verification_event_id` 和 `verification_sequence` 定位该项目日志中的实际事件。跨运行时同名事件可能带有运行前缀。
`check_type=source_bytes`、`status=passed` 表示本次回读通过，`artifact_refs` 是批准后文件的完整字节摘要。
按 `verification_id` 和 `attempt_id` 核对这次检查；判断缺陷是否修复仍须独立执行功能测试。

检查点只记录文件和版本边界，不保存原文。改名发布不保证与其他写入者互斥。
出现 `check workspace`、审计不完整、进程中断或未收到结果时，文件可能已经改变。
先人工核对实际文件、审批及运行历史，不能更换运行键盲目重试。没有自动回滚或断点续写。

### 从源码验证结果继续提案

`apply-source`、`apply-source-set` 与 `verify-source` 的结果包含闭合的 `model_feedback` 元数据对象：
相对路径、前后摘要、`bytes_verified=true`、`tests_run=false`、验证事件/序号及 loop/task/attempt 标识，
不含源码正文。下一次源码提案使用新的 loop/task 标识和当前源码摘要，在同一 scope 上追加：

```bash
steerbox loop provider-source-proposal "${scope[@]}" \
    --after-verification "$apply_result" --authorize-proposal "$approval"
```

`--after-verification <apply-or-verify-result.json>` 只读取该 JSON 的 `model_feedback` 对象，校验 schema、
状态、摘要和标识的格式，并用 metadata-only observation 替换位置参数中的 `observation`。默认标识只做格式校验，
预检不读取事件历史，不证明标识真实或与验证事件对应；可加 `--require-verification-history once`（须与
`--after-verification` 同用）读取同一配置的 EventLog，把反馈绑定到匹配的
`source_bytes_verified` 及 authorized/started/file_change 链，并要求链中的 `workspace_root_hash`
等于当前预检工作区按 canonical/dev/inode 计算的 root，再将事实纳入授权摘要和 `history_checked`
输出。若回执带 `state_projection` 且不是 `updated`，该回执不能用作反馈。被写入的源码
路径必须在本次 `--source` 清单中，且 `after_sha256` 必须等于本次传入的当前源码摘要；反馈内容进入来源
预检的授权摘要，凭证、网络和费用授权仍须单独确认。该参数不自动批准、写入、构建或测试，也不继承原运行标识；
真正的模型提出、人工审查和写入仍由现有独立步骤完成（见[源码提案合同](docs/PHASE_1_CONTRACTS.md)）。
当前这是把验证结果返回下一次有界提案的输入通道，不是同一 TaskRun/Attempt 的自动闭环，完整反馈闭环仍待接线。

### 只读复验两 cycle 同根链

两 cycle（proposal1→apply1→held feedback3→proposal4→apply5→final feedback6）使用独立只读命令
`dev verify-source-in-task-cycles`：按 cycle1→cycle2 顺序传入最终源码 manifest 与两对
`--apply-result`/`--proposal-source`，验证两个 proposal source、两个审批摘要/记录、两条 apply 链、
held/final feedback、continuation claim、唯一 root 成功和最终当前字节；同样不写文件、不消费审批、
不调用模型。单 cycle 仍使用 `verify-source-in-task`。

### 只读复验已发布的源码

发布成功后，沿用原项目配置、运行键和同一个绝对工作区。复验不需要补丁、决策或再次批准。

```bash
# 单文件：按原运行键查找发布目标。
steerbox dev verify-source "$config" fix-001 "$workspace"

# 整组：沿用 fix-002 发布时的完整 --source 清单，包括目标文件的原始摘要。
steerbox dev verify-source "$config" fix-002 "$workspace" \
    --source src/lib.rs "$lib_before_sha256" \
    --source src/totals.rs "$totals_before_sha256"
```

`lib_before_sha256` 和 `totals_before_sha256` 是传给 `apply-source-set` 时保留的完整摘要，包含 `sha256:` 前缀。
复验按发布后的候选摘要检查目标，按原始摘要检查其余成员。不要用当前文件重新生成清单。
目标被改动、整组成员缺失或版本不符、工作区身份不符或发布证据不完整时应拒绝，不会恢复文件。

成功回执为 `status=verified`、`bytes_verified=true`、`tests_run=false`。`verification_event_id` 和
`verification_sequence` 应与原发布回执一致。复验只核对当前字节和原发布记录，不编译或运行功能测试。
文件改动后又恢复到相同字节也可能通过，不能据此判断最后写入者、模型贡献或期间是否发生过修改。
缺少结构化回读结果的旧记录无法复验。事件日志或审批锁正被占用时，命令会拒绝本次检查。

### 发布前复现固定样例

`empty-sum-v1` 有三种模式：无选项验证已发布候选，`--baseline` 在发布后用内置原版作对照，
`--reproduce` 在发布前复现工作区原版。选项只能紧跟子命令，不能混用或重复。
**同一项目、同一工作区的 `src/totals.rs` 一旦有发布授权记录，即禁止复现**，即使尚未写入、
换键或恢复原文也不例外。请在授权前完成只读查询；`inspect-empty-sum-pair` 不接受复现结果。

在已校准的 Linux 主机上，使用已初始化的项目和独占的绝对路径工作区，保留原版
`src/totals.rs`、`src/lib.rs` 和 `checks.rs`。用独立复现键 `<reproduction-key>` 代替发布键，
另选不同的验证键。构建和测试须分别预检、申请并经人工一次性批准；逐步执行，拒绝时用 `reject` 并停止。

```bash
repro=(--reproduce "$config" sum-original "$workspace")  # sum-original 为复现键
verify_key=repro-check-001  # 不与后续候选共用验证键
steerbox dev preflight-empty-sum "${repro[@]}"
# 核对上一步输出，取完整 build_intent_sha256
steerbox dev request-empty-sum-build "${repro[@]}" "$verify_key" "$build_intent_sha256"
steerbox dev decide-empty-sum-build "${repro[@]}" "$verify_key" "$build_intent_sha256" approve-once
steerbox dev build-empty-sum "${repro[@]}" "$verify_key" "$build_intent_sha256"
steerbox dev preflight-empty-sum-test "${repro[@]}" "$verify_key" "$build_intent_sha256"
# 核对上一步输出，取完整 test_intent_sha256
steerbox dev request-empty-sum-test "${repro[@]}" "$verify_key" "$test_intent_sha256"
steerbox dev decide-empty-sum-test "${repro[@]}" "$verify_key" "$test_intent_sha256" approve-once
steerbox dev test-empty-sum "${repro[@]}" "$verify_key" "$test_intent_sha256"
# 测试非零退出后单独查询，改用构建摘要
steerbox dev inspect-empty-sum "${repro[@]}" "$verify_key" "$build_intent_sha256"
```

原版预期为 `tested/failed`，内部测试退出 101，CLI 退出 1。仅凭非零退出不能认定复现。
只读查询退出 0 且返回 `defect_reproduced=true`、`test_exit=101` 才确认固定缺陷；
`status=incomplete` 表示未完成交付。证据不全时保留现场，不自动重跑。复现不证明模型依据失败修复，
也不证明修前、修后属于同一 TaskRun。

若需将原版失败关联到持久任务，先配置正数 `reported_token_limit`。以下两条 Linux 命令
分别插入上面的流程，不带 `--reproduce`，也不能在流程结束后一并补跑：

1. 取得构建摘要后、首次申请构建前，执行
   `steerbox dev begin-empty-sum-reproduction "$config" sum-original "$workspace" "$build_intent_sha256"`。
   这只登记 TaskRun 和初始 Attempt。已存在同一构建的申请或构建目录时拒绝补建。
2. 确认原版复现后、发布前，执行
   `steerbox dev record-empty-sum-failure "$config" sum-original "$workspace" "$verify_key" "$build_intent_sha256"`。
   再次只读查询应能看到 `failed_parent`，包含任务、尝试、失败事件序号及 `repair_authorized=false`。

若可信宿主已通过库接口领取修复尝试，同一查询会将父引用放在
`repair_reservation.failed_parent`，并显示子尝试、预留事件序号和纳美元金额。
该金额只代表本地预留。查询不核对中转账单，也不授权重发。若两个引用均缺失，
请保留现场并核对审批及事件历史，不能据此推断修复机会仍可使用。

这两条命令只追加事件，不批准或执行构建、测试、模型请求或修复。中断或报错时保留现场并
核对事件与回执，不自动补写或重新执行。详见[失败反馈合同](docs/P13_FAILURE_FEEDBACK_CONTRACT.md#pre-fix-parent-reference-v1)。

### 离线核对单次修复请求

在 Linux 上完成上面的父任务失败记录后，可先报价再领取唯一的修复尝试。
配置中须有与报价匹配的 HTTPS 文本模型，保持原任务的 `reported_token_limit` 不变。
以下是合成报价示例，费率以每 token 的纳美元整数表示，1 美元等于 10 亿纳美元。
使用时请按实际供应商报价和本地模型 ID 填写。文件须为不超过 4096 字节的普通文件，
须由当前用户拥有，不能有特殊权限位、组写或其他用户写权限，不能使用符号链接或多硬链接。
建议使用 `0600`。

```json
{
  "identity": {"provider_id":"synthetic","endpoint_id":"foreground:fixture","model_id":"fixture"},
  "price_revision":"test-v1",
  "max_input_tokens":4096, "max_output_tokens":1024,
  "input_nusd_per_token":2, "output_nusd_per_token":4,
  "cache_read_nusd_per_token":1, "cache_write_nusd_per_token":3,
  "max_cost_nusd":16384
}
```

将 `quote` 设为报价文件的绝对路径。示例至少需要 5120 token 的余额。
输入按三种输入费率中的最高值 3 预留，总预留为 4096 × 3 + 1024 × 4 = 16384 纳美元。
逐步执行，核对每一步的实际输出后再继续。

```bash
args=("$config" sum-original "$workspace" "$verify_key" "$build_intent_sha256")
steerbox dev quote-empty-sum-repair "${args[@]}" "$quote"
# 核对报价、配置及预留金额。将 preview.review_sha256 赋给 review_sha256
steerbox dev reserve-empty-sum-repair "${args[@]}" "$quote" "$review_sha256"
# 仅在 status=reserved 后，将 preview.claim_intent_sha256 赋给 claim_intent_sha256
steerbox dev preflight-empty-sum-repair "$config" sum-original "$workspace" "$verify_key" "$build_intent_sha256" "$claim_intent_sha256"
```

报价不会占用修复名额。确认预留会写入一次子尝试事件，不能重复领取。
如果结果不确定，先按上文回查原版历史。使用库接口 `empty_sum::reserve_repair`
的可信宿主可直接用返回值 `intent_sha256` 进行最后一步预检。

返回的 `input_hash` 对应适配器实际编码的请求体。`review_sha256` 还绑定供应商配置、
源文件摘要、失败诊断及预算。切换中转地址后即使请求正文相同，也须重新核对审核摘要。
预检仅在本机构造请求，不发送源码，不读取凭据值，不消费审批。输入 token 上界尚未证明，
因此 `input_bound_verified`、`disclosure_authorized` 和 `send_authorized` 均为 `false`。

### 单独决定是否允许披露源码

仅当上一步预检摘要和你审核的摘要相同时，才申请披露原版 `src/totals.rs` 和固定失败事实。
请先核对本地配置中的中转地址、协议、实际模型名和文件内容。代理后端最终如何处理请求，
本地摘要无法证明。以下命令只记录决定，均不联网。

```bash
steerbox dev request-empty-sum-disclosure "${args[@]}" "$review_sha256"
# 检查返回的审核摘要、文件摘要及过期时间。拒绝时把 approve-once 改为 reject
steerbox dev decide-empty-sum-disclosure "${args[@]}" "$review_sha256" approve-once
```

申请有效期为 15 分钟，仅允许一次。重复同一决定不会续期。通用审批、构建和测试审批均不能
替代这项决定。`approved` 只代表允许披露，不允许扣费、发布或执行测试。

Linux 可信宿主库入口 `empty_sum::start_repair_dispatch` 还要求单独取得
[一次费用确认](docs/P13_FAILURE_FEEDBACK_CONTRACT.md#trusted-dispatch-start)。
它会占用唯一调用次数并消费披露许可，当前只记录本地启动，不发送模型请求。
请勿用它做预检。中断或结果不明时，使用 `steerbox recovery report` 核对
`dispatch_pending`，不能根据历史审批再次发送。

### 单次修复请求（Linux，可能收费）

披露许可仍有效且可信操作员已单独批准本次费用后，按以下固定顺序提供参数。
沿用原版复现任务、工作区、验证键和构建摘要，选择自有的 0700 私有目录，与工作区及运行数据分离。

```text
steerbox dev request-empty-sum-repair <config.json> <reproduction-key> <absolute-workspace> <verification-key> <build-intent-sha256> --proposal-dir <absolute-private-directory> --credential-source env --authorize-fee-once <review-sha256> --model-call-id <exact-call-id> --confirmed-tariff-json <CallReservation-json> --local-limit-nusd <positive-integer> --accept-unverified-input once --accept-actual-invoice once
```

- `--authorize-fee-once` 填入本次人工核对的完整 `review_sha256`。`--model-call-id` 填入
  `call-p13-<构建意图摘要的64位小写十六进制值>-repair-step-1`，去掉摘要的 `sha256:` 前缀。
- 独立确认当前中转、模型、价格版本、各项费率和限额，将与预留一致的完整 `CallReservation`
  JSON 对象作为 `--confirmed-tariff-json` 的单个内联参数传入。禁止直接从报价文件、预留记录
  或预检输出自动填充费用决定。命令行标志只表达可信本地调用者的声明，不提供人类身份认证。
- `--local-limit-nusd` 是本次批准的本地上限，单位为纳美元，须为不低于预留额的正整数。
  必须分别用 `--accept-unverified-input once` 接受输入 token 上限尚未验证的风险，
  用 `--accept-actual-invoice once` 接受实际账单可能超过本地上限的风险。

该命令调用 [`empty_sum::request_repair_proposal`](src/loop_controller/empty_sum/testing/inspection/parent/preflight/invocation.rs)，
与本地启动共用唯一调用额度，**只能选一个入口**。请求最多发送一次，不自动重试。
命令失败、中断或库返回 `None` 时，仍可能已经发送并产生费用。**不要重试**，先用
`steerbox recovery report` 和 `steerbox model-call coverage` 核对事件与模型账本。

返回值中的 `local_charge_nusd` 是本地估算，`actual_cost` 仍为 `unknown`。
只有 `proposal_sha256` 非空时才有已确认的私有 `proposal.json`，内容是待审核的模型决策。
CLI 仅在交付私有提案时以 0 退出。有结算报告但未交付提案时仍会输出报告，以非零状态退出。
此入口不改工作区、不运行构建或测试。现有 CLI 的披露决定不会触发这次调用。
重启后，恢复报告仅在事件与模型账本相符时显示 `locally_settled` 和本地估算。
缺少可靠用量时保留至少整笔预留，`usage_uncertain` 为真。超额时保留完整估算，
`overrun` 为真。即使已有本地结算，也须人工复核，不能据此重发或发布源码。

### 只读核对已结算的修复提案

在原版工作区保持不变时，使用预检时的 `args`、审核摘要和私有目录绝对路径。

```bash
steerbox dev inspect-empty-sum-repair "${args[@]}" "$review_sha256" "$proposal_dir"
```

`status=matched` 表示当前私有文件与已结算调用的响应摘要相符，并且能在原版上计算出
单文件候选。核对 `before_sha256`、`after_sha256` 和 `proposal_sha256`。
命令只输出摘要、事件序号和本地估算，不返回源码，不调用模型。未结算、超额、
审批或账本不符、目录中仅有暂存文件时拒绝。匹配不证明当初的落盘过程，也不授权发布或测试。

### 单独审批修复提案的发布

先人工审阅私有目录中的 `proposal.json`，对照原版 `src/totals.rs` 检查拟议改动。
核对上一步报告中的 `publication_sha256`，它将本次任务、修复尝试、结算记录、提案和
修改前后的源码摘要绑定到[同一发布决定](docs/P13_FAILURE_FEEDBACK_CONTRACT.md#dedicated-repair-publication-decision-v1)。
将核对后的完整摘要赋给 `publication_sha256`，保留原来的 `review_sha256`。

两条命令沿用 `inspect-empty-sum-repair` 的七个参数，随后传入发布摘要。申请和决定时都会重新核验已结算的提案。

```bash
steerbox dev request-empty-sum-publication "${args[@]}" "$review_sha256" "$proposal_dir" "$publication_sha256"
# 核对申请后再决定。仅在同意发布一次时使用 approve-once，拒绝时改为 reject。
steerbox dev decide-empty-sum-publication "${args[@]}" "$review_sha256" "$proposal_dir" "$publication_sha256" approve-once
```

专用审批自申请起有效 15 分钟，重复相同决定不续期。两条命令只记录申请或决定，不消费许可、
不写源码、不调用模型，也不授权或执行构建和测试。实际发布仍须另行核验并消费这份许可。

### 发布已批准的修复

在 Linux 上确认工作区仍是复现时的原版，且发布审批仍有效。沿用上一步的全部选择参数和摘要，执行一次。

```bash
steerbox dev publish-empty-sum-repair "${args[@]}" "$review_sha256" "$proposal_dir" "$publication_sha256"
```

命令只允许更新 `src/totals.rs`。成功时返回 `bytes_verified:true`、`tests_run:false`、
修复尝试 ID 和验证事件引用。收到错误、中断或状态投影异常时，先查看工作区与
`recovery report`，并核对事件、审批和检查点。**不要重发**，即使未收到成功回执，文件也可能已改变。
该尝试仍在运行。请保留私有提案、原始复现回执及全部账本。

### 只读核对修后构建输入

发布成功后，沿用发布时的原始复现键、验证键、工作区、摘要和提案目录。

```bash
steerbox dev preflight-empty-sum-recheck "${args[@]}" "$review_sha256" "$proposal_dir" "$publication_sha256"
```

核对返回的 `build_intent`，特别是原任务、第二次尝试、修前失败事件、发布授权和
候选文件摘要。此时的 `build_intent_sha256` 只用于复核，尚未授权编译或测试。
若证据不一致，请查明变更来源。[普通构建流程](#固定样例构建审批)使用的发布键不适用于这次修复。

### 审批修后构建

使用新的验证键，不能复用复现键或原版验证键。将上一步人工核对过的完整
`build_intent_sha256` 赋给 `recheck_sha256`。发布许可不能代替构建许可。

```bash
recheck_args=("${args[@]}" "$review_sha256" "$proposal_dir" "$publication_sha256" check-after-001 "$recheck_sha256")
steerbox dev request-empty-sum-recheck-build "${recheck_args[@]}"
# 确认同意隔离编译一次后才执行。拒绝时将 approve-once 换成 reject。
steerbox dev decide-empty-sum-recheck-build "${recheck_args[@]}" approve-once
```

申请和决定时都重新核对已发布的候选。单次批准从申请时起 15 分钟内有效，
重复相同决定不续期。两个命令均不消费许可、不运行编译器、不授权测试。

### 运行一次修后构建

确认单次构建批准仍有效，候选文件与复核时一致，再运行一次以下命令。

```bash
steerbox dev build-empty-sum-recheck "${recheck_args[@]}"
```

启动记录先占用当前修复尝试的一步和一次工具调用，随后暂存输入并消费许可。
构建仅编译，不运行产物。中断或返回未确认时，停止重试，用
`steerbox recovery report "$config"` 查找 `repair_build`，并核对审批历史和
`.steerbox/build-<构建摘要的十六进制部分>/` 中的回执。仅有启动记录不能证明已经编译。
固定配方包含构建器源码摘要。请用同一版本完成一轮修复，版本变化时保留旧证据，
不要把旧摘要或批准移到新版本。

### 只读核对修后测试输入

构建成功后，用同一组参数核对原任务上的构建启动、单次批准消费、三份回执和两份程序。

```bash
steerbox dev preflight-empty-sum-recheck-test "${recheck_args[@]}"
```

输出 `ready_for_test_approval` 时，核对 `test_intent` 中的任务、尝试、发布摘要、
构建启动序号和程序摘要。保存完整的 `test_intent_sha256` 供独立审批。
预检不登记审批，也不执行程序。若构建不完整、产物有变化或测试已启动，请先核对现场。

### 审批修后测试

将已经核对的独立测试摘要赋给 `recheck_test_sha256`，继续使用原来的修后构建参数。

```bash
test_args=("${recheck_args[@]}" "$recheck_test_sha256")
steerbox dev request-empty-sum-recheck-test "${test_args[@]}"
# 确认只运行一次固定检查器和探针后才批准。拒绝时换成 reject。
steerbox dev decide-empty-sum-recheck-test "${test_args[@]}" approve-once
```

测试请求单独占用一个审批 ID，15 分钟内有效，重复决定不续期。
暂停期间仍可拒绝待审请求。上述操作不会运行产物或消费测试许可。

### 运行一次修后测试

沿用刚才审批的完整参数，执行一次固定检查器和五项探针。

```bash
steerbox dev test-empty-sum-recheck "${test_args[@]}"
```

测试启动记入原任务第二次尝试，增加一步和一次工具调用。每次启动检查器或探针前
都会检查暂停、取消、接管、拒绝和审批到期。已经启动的进程不会因此被强制终止。
若命令中断或结果不明，请核对 `recovery report`、审批记录和构建目录下的 `test/`，
不要重新执行。即使 `tested.json` 为 `passed`，任务仍需单独核验和收尾。
测试意图包含执行器源码摘要，升级后不能沿用旧版测试批准。

### 只读核对修前修后结果

```bash
steerbox dev inspect-empty-sum-recheck "${test_args[@]}"
```

该命令重新读取修前失败和修后测试的构建、测试回执，核对原任务、第二次尝试、
发布来源、审批及固定测试定义。返回 `repair_verified` 表示这组固定测试的证据一致；
`terminal_prefix` 只读报告已存在的固定终态事件前缀（`none`、`evidence_only`、
`evidence_and_attempt`、`closed`），非合法前缀组合或顺序/身份不一致时拒绝给出结论。`task_closed=false`
表示该只读命令没有执行收尾；`terminal_prefix=closed` 只表示三条终态事实已持久存在，不授予
重试或恢复权限。回执缺失或不一致时命令拒绝给出结论。
固定样例的离线联合验收已包含本检查与终态收尾；真实付费模型和跨主机恢复仍未验收，
见[验收记录](docs/PHASE_1_VALIDATION_PLAN.md)。

### 写入终态证据

只在核对结果一致且仍决定收尾时执行。命令会在事件、审批、模型账本和命令历史锁内
重新推导并追加三条连续的终态事件，同时更新可选的 `repair_verified` 投影；不会新增
审批、模型调用、构建或测试，也不会重置预算或改写父失败尝试。

```bash
steerbox dev close-empty-sum-recheck "${test_args[@]}"
```

输出 `status="closed"`、三个事件序号、`actual_cost="unknown"`（本地结算不是供应商
发票）和状态投影结果。待处理的暂停、取消、接管、拒绝、未知控制状态，或任一校验锁
忙时拒绝追加。已经存在部分终态前缀时拒绝自动补齐；再次调用会失败，应先人工核对
`recovery report` 和事件历史。参见[终态证据合同](docs/P13_FAILURE_FEEDBACK_CONTRACT.md#repair-terminal-evidence-and-taskrun-closure-v1)。

### 固定样例构建审批

适用于 `empty-sum-v1` 已发布的候选。`apply-source` 人工发布仅接受已校准的注释版或参考修复版；
带已验证模型来源的 `apply-source-set` 发布还允许其它候选字节，仍限定修改 `src/totals.rs`。
后者须保留原始完整清单 `src/lib.rs`、`src/totals.rs`，构建时还会核对本地固定的 `checks.rs`。
沿用发布键和工作区，
先检查预检返回的项目、发布事件、输入和配方，再使用其中的完整 `build_intent_sha256`。

```bash
steerbox dev preflight-empty-sum "$config" "$publication_key" "$workspace"
steerbox dev request-empty-sum-build "$config" "$publication_key" "$workspace" check-001 "$build_intent_sha256"
steerbox approval status "$config"
# 仅在人工确认后执行。拒绝时将 approve-once 改为 reject。
steerbox dev decide-empty-sum-build "$config" "$publication_key" "$workspace" check-001 "$build_intent_sha256" approve-once
```

验证键须与发布键不同，使用 1 至 64 个英文字母、数字、下划线或连字符。审批 ID 为
`verify-check-001:build:approval`，有效期 15 分钟。重复登记不续期。若命令失败，先查询
`approval status` 的 `effective_status` 并核对账本，尤其是写入或同步结果不确定时。
本入口仅记录决定，不消费批准、不编译，也不授权或执行测试。

在已校准的 Linux 主机上，可使用同一验证键和预检摘要编译这份固定样例：

```bash
steerbox dev build-empty-sum "$config" "$publication_key" "$workspace" check-001 "$build_intent_sha256"
```

运行目录与工作区须独占。人工发布使用 `empty-sum-v1:build:2` 意图，已验证模型来源的两份校准候选使用
`empty-sum-v1:build:3`；其它已验证模型候选使用 `empty-sum-v1:build:4`，并显式标记
`artifact_policy=local_build_receipt`。模型路径均绑定来源身份和源码清单摘要，旧摘要不能授权新构建。
构建按意图占用项目运行目录中的 `.steerbox/build-<摘要的64位十六进制部分>/`。
该目录保留三份样例输入、独立探针，以及 `planned.json`、`started.json` 和成功后的 `built.json`。
成功回执的 `artifacts` 包含两份程序相对于该目录的路径、大小和摘要。`tests_run=false` 表示尚未执行功能测试。
目录已存在或同一意图已有消费记录时，换验证键也不能重跑。若缺少完整成功记录或存在 `uncertain.json`，
保留目录与审批账本供人工对账，不要删除记录或自行启动产物。

每次构建最多编译一次测试程序和一次探针，任一失败即停止，不执行产物、不自动重试。
动态候选的产物摘要和大小来自可信本地构建器的实际回读；测试阶段重新核对发布来源、审批、三阶段记录及实际程序。
该模式依赖可信本地运行存储和工具链，不抵御同 UID 有权限者同时重写记录与产物。
隔离与资源限制沿用固定配方，限额作用于单个进程，不构成整个进程树的总配额。
编译失败目前保留不确定记录，不返回可供模型修正的编译诊断。

### 固定样例测试审批

仅在上述构建成功后，在同一台已校准的 Linux 主机上沿用验证键。第一条传入构建摘要。
核对返回的构建记录、产物和判定器引用后，后三条使用返回的完整 `test_intent_sha256`。

```bash
steerbox dev preflight-empty-sum-test "$config" "$publication_key" "$workspace" check-001 "$build_intent_sha256"
steerbox dev request-empty-sum-test "$config" "$publication_key" "$workspace" check-001 "$test_intent_sha256"
# 经人工核对后决定；拒绝时使用 reject 并停止。
steerbox dev decide-empty-sum-test "$config" "$publication_key" "$workspace" check-001 "$test_intent_sha256" approve-once
steerbox dev test-empty-sum "$config" "$publication_key" "$workspace" check-001 "$test_intent_sha256"
```

测试审批独立有效 15 分钟，仅限一次。测试目录位于构建目录的 `test/` 下。
成功时输出 `tested/passed`，退出 0。确认空输入缺陷时输出 `tested/failed`，内部测试退出 101，
CLI 退出 1。两者都写入 `tested.json`。只有退出码 1 而无完整结果时，不能认定复现了缺陷。
动态候选的测试意图也明确记录 `artifact_policy=local_build_receipt`，经独立批准后才运行。
五项固定数值探针仅覆盖该配方的有限用例，不能证明任意输入正确，也不代表通用软件开发任务验收。
中断后核对 `approval status` 和计划、启动、终态记录；缺失或有疑问时保留现场，不删除目录重跑。

### 只读查询固定样例结果

在原 Linux 工作区使用发布键、验证键和**构建**意图摘要。即使测试阶段曾返回失败，也可以查询。

```bash
steerbox dev inspect-empty-sum "$config" "$publication_key" "$workspace" check-001 "$build_intent_sha256"
```

退出 0 表示已核对到对应回执。请读取 JSON 的 `status` 判断结果。
`functional_tests_passed` 仅表示固定测试和五项探针记录支持通过，`incomplete` 的原因见
[`incomplete_reason` 对照表](docs/PHASE_1_VALIDATION_PLAN.md#受控源码发布与对账)。
`receipt_sha256` 对应终态回执原始字节。模型调用按 `proposal_task_run_id` 对账，人工发布时该字段为
`null`。`publication_task_run_id` 只标识发布运行。查询不会修改账单、消费审批或再次执行程序。

缺少终态、证据冲突、当前源码或配方发生变化等情况可能导致退出 1 且无 JSON。
请保留现场对账。不要据此自动重试。通用成本报表仍使用独立验收方提供的交付结论。

### 固定样例发布后原版对照复验

Linux 固定配方支持显式 `--baseline`，从仓库内置原版重建独立意图、审批、构建和测试回执；
随后 `inspect-empty-sum-pair` 只读核验该反事实原版与同一发布候选的回执、测试定义和运行顺序。
此对照发生在候选发布之后，不证明 Agent 在修复前执行过原版、观察到失败或基于失败反馈完成修复；
它不能替代真实自主开发验收。基线的构建和测试必须像候选一样分别预检、申请和消费一次性人工批准。

在独立项目和工作区中，用独立于发布键的 `sum-before` 作为基线验证键。对应命令为：

```bash
steerbox dev preflight-empty-sum --baseline "$config" "$publication_key" "$workspace"
steerbox dev request-empty-sum-build --baseline "$config" "$publication_key" "$workspace" sum-before "$baseline_build_intent_sha256"
steerbox dev decide-empty-sum-build --baseline "$config" "$publication_key" "$workspace" sum-before "$baseline_build_intent_sha256" approve-once
steerbox dev build-empty-sum --baseline "$config" "$publication_key" "$workspace" sum-before "$baseline_build_intent_sha256"
steerbox dev preflight-empty-sum-test --baseline "$config" "$publication_key" "$workspace" sum-before "$baseline_build_intent_sha256"
steerbox dev request-empty-sum-test --baseline "$config" "$publication_key" "$workspace" sum-before "$baseline_test_intent_sha256"
steerbox dev decide-empty-sum-test --baseline "$config" "$publication_key" "$workspace" sum-before "$baseline_test_intent_sha256" approve-once
steerbox dev test-empty-sum --baseline "$config" "$publication_key" "$workspace" sum-before "$baseline_test_intent_sha256"
steerbox dev inspect-empty-sum-pair "$config" "$publication_key" "$workspace" sum-before "$candidate_verification_key" "$candidate_build_intent_sha256"
```

每个摘要必须取自紧邻的只读预检输出，不得复用候选侧摘要。固定原版预期测试失败时，测试命令会以非零状态结束，
但完整 `tested.json` 仍须由 `inspect-empty-sum-pair` 重新核验；保留现场，不因非零退出自动重跑。
基线与候选需要不同验证键及隔离运行目录。该固定配方仅用于有限的数值对照，不证明通用代码质量。

### 首次配置与离线 Markdown 预检

不带模板初始化时，`model_profiles` 为空。此时 `config validate` 可以通过，`config profiles` 返回
`[]`，运行模型之前需要添加 profile。`config profiles` 只显示本地模型元数据，包括
模型 ID、上游模型名、协议、供应商、能力和是否配置了凭据引用。它省略 endpoint 和引用值，
也不解析凭据或探测服务。

在准备运行模型的同一环境里，用本地模型 ID 单独检查凭据。只对可信配置执行。

```sh
steerbox config check-credential "$config" relay-chat
steerbox config check-credential "$config" relay-chat --explain
```

参数有效且输出成功时，命令输出一行 JSON，例如 `{"credential":"ready","network_used":false}`。它不会联系中转站或写入运行历史。
`ready`（退出 0）只表示本地凭据可解析，不能证明远端接受、余额充足或模型可用。其余状态退出 1。
`missing` 表示缺少引用或当前进程未获得相应环境变量，`rejected` 表示引用或值被本地解析器拒绝，
`unavailable` 表示配置无法加载、找不到唯一的本地模型或解析器不可用。该命令只接受 `env:NAME` 引用；真实 provider 命令默认不解析凭据，须按命令说明显式传 `--credential-source env`。不要把密钥写进命令行或日志。

可选的 `--explain` 必须放在本地模型 ID 之后。省略模型 ID 直接传此选项会报参数错误，不输出凭据状态。
该选项仅在 `missing` 时增加 `reason`，不显示变量名、引用或值，退出码不变。
`reference_missing` 表示需为所选 profile 配置凭据引用；`environment_missing` 表示需让启动
steerBox 的进程继承该引用对应的环境变量。配置后在同一运行环境重新检查。

[合成 Chat 中转配置](./examples/relay-profile.json) 可直接用 `config validate` 检查。
其中的 `relay.example.invalid`、模型名和 `env:` 引用均为演练占位值。已有项目可以单独
导入一个模型。接入真实服务时请先准备可信模板，核对中转地址、上游模型名和凭据引用。
下面的演练会把占位模型加入指定项目，请使用测试项目。

```bash
config=/temp/steerbox/my-first-project/config.json
"$HOME/.local/bin/steerbox" config import-profile "$config" --template examples/relay-profile.json --model relay-chat
"$HOME/.local/bin/steerbox" config profiles "$config"
```

首次导入输出 `profile=imported`。同 ID 同配置返回 `profile=unchanged`，冲突则拒绝覆盖。
导入保留项目身份、数据目录、预算和已有模型。模板的预算不会随模型导入。
导入时不解析凭据或联网。命令使用同目录下的 `config.json.lock` 协调多个导入进程，
请避免同时用编辑器改写配置。若报告发布后目录同步失败，先检查现有配置。

通过 `config token-limit` 查询或调整新任务的模型用量上限。首次设置时用
`--expect unset`，之后用查询到的旧数值。写入时会在配置锁内检查旧值，若有变化则拒绝覆盖。

```bash
"$HOME/.local/bin/steerbox" config token-limit "$config"
"$HOME/.local/bin/steerbox" config token-limit "$config" --expect unset --set 4096
```

`0` 表示阻止受此预算控制的模型发送。`unset` 表示尚未配置上限。
已报告的输入和输出 Token 在调用后结算，达到上限后阻止下一次调用。
单次调用可能超过剩余额度，实际费用仍需按供应商账单核对。写前跨模型修正共享同一任务预算。

新项目可用 `setup` 或 `init` 的 `--template` 选项。模板通过校验后，初始化会沿用
`model_profiles` 和可选的 `reported_token_limit`，按新项目名生成 `project_ref` 与
`data_root`。如果目标已有 `config.json`，初始化会拒绝覆盖，演练随即停止。

在仓库根目录运行以下 Bash 命令。演练使用随机项目名、独立工作区和新配置文件。示例 README
是合成的空文件，可公开。需要时可用 `STEERBOX_BIN` 指定已构建的本地二进制绝对路径。

```bash
(
  set -eu
  steerbox_bin="${STEERBOX_BIN:-$HOME/.local/bin/steerbox}"
  "$steerbox_bin" config validate examples/relay-profile.json
  workspace="$(mktemp -d /tmp/steerbox-relay-preview-XXXXXXXX)"
  project="${workspace##*/}"
  "$steerbox_bin" setup "$project" --template examples/relay-profile.json
  config="/temp/steerbox/$project/config.json"
  touch "$workspace/README.md"
  "$steerbox_bin" config validate "$config"
  "$steerbox_bin" config profiles "$config"
  "$steerbox_bin" loop preflight-markdown "$config" "$project" goal-preview \
    loop-preview task-preview relay-chat "Add a heading to the demo README" \
    "The synthetic README.md is empty." --workspace "$workspace" --path README.md
)
```

预检通过时会标记 `credentials=not_checked transport=not_checked history=not_checked`。
默认请求只含目标、调用者提供的 `observation`、授权路径等信息。示例的 observation 只描述合成文件。
编辑非空文件时，可在确认内容允许发给所选中转商和上游模型后，使用
[`--authorize-source-sha256` 单次授权](./docs/BOUNDED_MARKDOWN_EXECUTION_CLI.md#单文件原文授权)。
请勿将实际文件正文或秘密填入命令行、shell 历史或模型输入。实际执行所需的
`auth_ref` 和授权参数见[受限 Markdown 执行合同](./docs/BOUNDED_MARKDOWN_EXECUTION_CLI.md)。

只需在一个已有文件末尾增加内容时，见[单文件追加示例](./docs/BOUNDED_MARKDOWN_EXECUTION_CLI.md#单文件追加)。
实际执行时同时指定 `--authorize-markdown once --append-only once`，模型只提供新片段，
宿主在本地拼接，不发送原文。模型请求可能计费，不能把这两个选项加到离线预检中。
执行期间须保证只有一个写入者；写后整文件链接验证失败不会回滚。

### 查询失败工具的 recipe candidate

对已经持久化的只读工具失败，可在控制器退出后离线查询低置信度待审 recipe candidate：

```bash
steerbox execution recipe-candidate "$config" goal-1 task-1 loop-1 run-1 "$failure_event_id"
```

项目标识取自配置的 `project_ref`；goal、task、loop、task_run 和失败事件必须属于该项目。输出是
metadata-only JSON，不包含工具参数、输出或错误正文；命令不写事件、状态或配置，也不注册、执行、
晋升或授权 recipe。旧记录缺少 task 身份、失败事件不存在或 scope 不一致时固定拒绝。查询沿用
`/temp/steerbox/<project>` 的 runtime `data_root` 约定。

## English

Practice Harness Engineering through four professional agent directions in a safe, steered environment: software development, continuous operations, security assessment and vulnerability research, and security operations.

### Positioning

`steerBox` is currently a `learning-first` Harness Engineering project.

Its core question is not simply whether an agent can do work, but how to combine the following into a durable harness:

- long-running execution
- constraint control
- feedback loops
- human-steerable operation and optional takeover
- auditable behavior
- traceable decision and execution flows

### Current Phase 1 Runtime Slice

The new `loop provider-readonly` command connects the bounded multi-step runner
to Chat, Responses or Anthropic Messages HTTP transports with explicit workspace and
Markdown-path authorization. It validates all audit/state destinations before
opening stores, shares task-local budgets, and prints the actual stop reason.
See [CLI usage and boundaries](./docs/BOUNDED_READONLY_PROVIDER_CLI.md).
A single third-party Chat provider has passed live observation and read-only tool-loop
validation; other providers, live writes, generic editing/Bash and background recovery
remain unverified or unfinished. This is not a complete coding agent. See the
[protocol matrix](./docs/PROVIDER_PROTOCOL_MATRIX.md) for multi-backend configuration and limits.

`loop provider` remains single-call by default. Explicitly adding
`--recover-once --total-timeout-ms <1..120000>` permits at most one audited observation-only
retry/repair, sharing the run's budget and deadline across Chat, Responses or Messages.
For ordered cross-model failover, use `--fallback-model <profile-id>` once or twice.
Each listed endpoint may receive the same objective and observation and incur charges.
`loop preflight-provider` accepts the same arguments but only prepares offline: no credential
resolution, network calls, history checks or runtime store creation.
See the [observation CLI contract](./docs/PROVIDER_OBSERVATION_CLI.md); this does not enable tool/write recovery.

`loop preflight-markdown` checks the existing bounded Markdown runner's model binding,
authorized files and runtime destinations offline. Runtime must already exist and
must not overlap the workspace; this command does not resolve credentials, read
runtime history, call providers or edit files. See the [preflight contract](./docs/BOUNDED_MARKDOWN_PREFLIGHT_CLI.md).
It is not a Markdown execution command or live-provider acceptance.

`loop provider-markdown` is the separate, bounded execution entry: explicitly pass
`--authorize-markdown once`, a workspace and existing Markdown paths to permit at most
one model-proposed edit with same-file link verification. It is not a general coding
loop, Bash executor or recoverable background worker. A bounded Chat-protocol
append-only Markdown edit with link verification passed live validation on the current
baseline; broader live-write acceptance remains pending. An explicit
`--fallback-model <id>` now permits one fallback after a retryable provider failure
before any parsed action or decision, sharing the TaskRun budget and at most one write;
it excludes feedback, draft correction and repair, and source disclosure, when present,
covers the explicitly selected fallback provider. See the
[execution CLI contract](./docs/BOUNDED_MARKDOWN_EXECUTION_CLI.md) and
[delivery status](./docs/PHASE_1_DELIVERY_STATUS.md).

`tool search <query>` searches registered tool IDs, names and descriptions locally.
Discovery does not grant execution permission: calls still pass the goal and PolicyGate.
This is not remote MCP discovery or model-driven lazy tool loading.

The repository currently contains a verified Rust domain and local runtime slice, including EventLog/StateStore, trace/checkpoint metadata, a read-only board fixture, and an approved Markdown edit-and-verify development slice. A verification failure is persisted and returns a non-zero exit code. The bounded `loop provider` CLI rejects credential resolution by default; explicitly passing `--credential-source env` enables profile `auth_ref` values in `env:NAME` form. Limited Chat live validation and one bounded append-only Markdown live task have passed; general/autonomous coding acceptance remains pending. The reproducible commands are:

```bash
cargo test
cargo run -- runtime init demo-project
cargo run -- config validate /temp/steerbox/demo-project/config.json
cargo run -- event list /temp/steerbox/demo-project/config.json
cargo run -- event append /temp/steerbox/demo-project/config.json note_added note note-1 event-1 corr-1 '{"summary":"fixture"}'
cargo run -- loop readonly /temp/steerbox/demo-project/config.json demo-project goal-1 loop-1 task-run-1 step-1 'inspect repository' 'repository inspected'
cargo run -- loop fixture /temp/steerbox/demo-project/config.json demo-project goal-1 loop-2 task-run-2 local-fixture complete_loop 'repository inspected' 'fixture complete'
```

Use fresh loop and task-run IDs for each `loop readonly` invocation, even after an interrupted start.
Use a step ID distinct from the loop ID. The example records one attempt and one charged step.
Its `not_run` verification status means the observation did not verify the task. Replaying the
history does not authorize resuming it.

Runtime data is written below `/temp/steerbox/<project_ref>/.steerbox/`. The current CLI initializes and validates configuration, appends and reads events, runs fixed observation or secret-free fixture-model loops, and provides constrained read-only tools. The Markdown development slice records checkpoint/side-effect/verification/trace references and writes `runs/<loop_run_id>/summary.json`. `UserCommandInbox` persists auditable commands; the controller applies `pause`/`resume`/`cancel` and [human takeover](docs/BOUNDED_READONLY_PROVIDER_CLI.md#人工接管) at safe boundaries. Ordinary resume cannot clear a takeover. `command listen` is a real OS-stdin bridge that validates and submits `UserCommand` JSONL into the same inbox; it is a separate process. Both the foreground observation CLI and the bounded Markdown CLI can additionally use `--stdin-commands once` to read commands in their own process; `command listen` remains available for any inbox consumer, and a resident background worker remains unfinished. The library includes rule-based routing, an opt-in resolved-provider bridge with separate success/failure call audits, routed fixture/model-adapter fallback with child Attempts and shared budgets, scoped memory-candidate retrieval with metadata-only audit events, and an explicit trusted-host published-wiki retrieval entry with a host-only PolicyGate step (not default wiki-first). Cross-protocol observation fallback and explicit single-fallback Markdown provider-failure routing have offline synthetic coverage. Non-environment credential stores, full live-provider and live fallback acceptance, a general model-driven editing loop, generic file writes/Bash, a background control plane, explicit handback and complete recovery remain unfinished.

The explicit `ForegroundProviderRun::prepare_upgrade()` library entry also requires profile `automatic_upgrade=true` and a trusted caller-supplied quality evaluator. It permits at most two calls and one adjacent effect upgrade, sharing task-local count and reported-token budgets. The existing one-shot path, CLI, Markdown and Anthropic do not automatically upgrade. See [the foreground upgrade contract](./docs/FOREGROUND_EFFECT_UPGRADE_CONTRACT.md); this is not live-provider acceptance or complete task recovery.

Execution strategy selection is also opt-in through `start_with_strategy()` / `select_strategy()`: it audits explicit features and policy decisions, caps allocation at existing authorization, preserves consumed counters and repeat history, and fails closed when approval is required. Legacy `start()` and the fixture CLI are unchanged. Verification frequency and collaborative/specialized strategies remain requirement metadata, not automatic verification or multi-agent execution. See [README_CN.md](./README_CN.md) for tests and exact boundaries.

### Four Professional Directions

#### 1. Software Development Agents

- long-running automated software development
- code management
- test execution
- refactoring
- development workflow control
- continuous feedback and correction

#### 2. Continuous Operations Agents

- service health, availability, performance, capacity, and cost
- deployment and change observation
- incident diagnosis, recovery orchestration, and recovery verification
- hybrid-cloud resource governance

#### 3. Security Assessment and Vulnerability Research Agents

- authorized security review and attack-surface analysis
- vulnerability research and controlled PoC simulation
- authorized penetration testing and attack-path validation
- remediation verification with evidence

#### 4. Security Operations Agents

- continuously ingest and correlate logs, alerts, assets, and threat intelligence
- investigate vulnerabilities, backdoors, malware, and APT-related signals
- orchestrate controlled validation and risk-based response
- allow users to inspect, approve, pause, resume, or take over long-running investigations

### Core Principles

- `safe`
- `steered`
- `auditable`
- `traceable`
- `human-steerable`
- `long-running`
- `feedback-driven`

### Documents

- [Harness Principles](./docs/HARNESS_PRINCIPLES.md)
- [Harness Sources](./docs/HARNESS_SOURCES.md)
- [Architecture Direction](./docs/ARCHITECTURE_DIRECTION.md)
- [Architecture Questions](./docs/ARCHITECTURE_QUESTIONS.md)
- [Documentation Map](./docs/DOCUMENTATION_MAP.md)
- [Tracks and Supporting Capabilities](./docs/TRACKS_AND_CAPABILITIES.md)
- [Goal and Loop Engineering Discussion](./docs/GOAL_AND_LOOP_ENGINEERING_DISCUSSION.md)
- [Goal Alignment Checkpoints](./docs/GOAL_ALIGNMENT_CHECKS.md)
- [AI Agent Efficiency Engineering](./docs/AI_AGENT_EFFICIENCY_ENGINEERING.md)
- [Plugin and Extension Architecture Discussion](./docs/PLUGIN_AND_EXTENSION_ARCHITECTURE_DISCUSSION.md)
- [Model Prompt and Checkpoint Policy](./docs/MODEL_PROMPT_AND_CHECKPOINT_POLICY.md)
- [Prompt, Checkpoint, and DriftGuard Templates](./docs/PROMPT_CHECKPOINT_TEMPLATES.md)
- [Checkpoint Policy Algorithm](./docs/CHECKPOINT_POLICY_ALGORITHM.md)
- [Side Effect Ledger Discussion](./docs/SIDE_EFFECT_LEDGER_DISCUSSION.md)
- [Drift Guard Discussion](./docs/DRIFT_GUARD_DISCUSSION.md)
- [Reference Frameworks and Observability Notes](./docs/REFERENCE_FRAMEWORKS_AND_OBSERVABILITY.md)
- [Agent Evolution Reading List and Notes](./docs/AGENT_EVOLUTION_READING_LIST.md)
- [Agent Evolution Innovation Synthesis](./docs/AGENT_EVOLUTION_INNOVATION_SYNTHESIS.md)
- [Storage and Recovery Discussion](./docs/STORAGE_AND_RECOVERY_DISCUSSION.md)

## 简体中文

在一个安全、可控、可引导的环境中，通过软件开发、持续运维、安全评估与漏洞研究、安全运营四个专业方向，练习 Harness Engineering。

### 项目定位

`steerBox` 当前首先是一个 `learning-first` 的 Harness Engineering 学习项目。

它关注的核心问题不是“让 agent 会不会做事”，而是如何把下面这些能力稳定组合成一个可持续运行的 harness：

- 长时执行
- 约束控制
- 反馈闭环
- 支持人在环、无人值守、被动观察、主动审批与人工接管
- 行为可审计
- 决策与执行流程可追踪

### 四个专业方向

#### 1. 软件开发智能体

- 长时间自动化开发
- 代码管理
- 测试执行
- 重构
- 开发工作流控制
- 持续反馈与持续修正

#### 2. 持续运维智能体

- 服务健康、可用性、性能、容量和成本治理
- 部署和变更观察
- 故障定位、恢复编排和恢复后验证
- 混合云资源治理

#### 3. 安全评估与漏洞研究智能体

- 授权安全审查与攻击面分析
- 漏洞研究与受控 PoC 模拟验证
- 授权渗透测试与攻击路径验证
- 有证据的修复复测

#### 4. 安全运营智能体

- 持续接入并关联日志、告警、资产和威胁情报
- 调查漏洞、后门、病毒和 APT 相关线索
- 编排受控验证和分级处置
- 允许用户随时查询、审批、暂停、恢复或接管长期调查

### 核心原则

- `safe`
- `steered`
- `auditable`
- `traceable`
- `human-steerable`
- `long-running`
- `feedback-driven`

### 文档

- [Harness Principles](./docs/HARNESS_PRINCIPLES.md)
- [Harness Sources](./docs/HARNESS_SOURCES.md)
- [Architecture Direction](./docs/ARCHITECTURE_DIRECTION.md)
- [Architecture Questions](./docs/ARCHITECTURE_QUESTIONS.md)
- [Documentation Map](./docs/DOCUMENTATION_MAP.md)
- [Agent R&D Roadmap](./docs/AGENT_RND_ROADMAP.md)
- [Continuous Operations Agent Design](./docs/CONTINUOUS_OPERATIONS_AGENT_DESIGN.md)
- [Security Assessment Agent Design](./docs/SECURITY_ASSESSMENT_AGENT_DESIGN.md)
- [Security Operations Agent Design](./docs/SECURITY_OPERATIONS_AGENT_DESIGN.md)
- [Shared Harness Security Model](./docs/SECURITY_MODEL_DISCUSSION.md)
- [Agent Security Research 2024-2026](./docs/AGENT_SECURITY_RESEARCH_2024_2026.md)
- [Tracks and Supporting Capabilities](./docs/TRACKS_AND_CAPABILITIES.md)
- [Goal and Loop Engineering Discussion](./docs/GOAL_AND_LOOP_ENGINEERING_DISCUSSION.md)
- [Goal Alignment Checkpoints](./docs/GOAL_ALIGNMENT_CHECKS.md)
- [AI Agent Efficiency Engineering](./docs/AI_AGENT_EFFICIENCY_ENGINEERING.md)
- [Plugin and Extension Architecture Discussion](./docs/PLUGIN_AND_EXTENSION_ARCHITECTURE_DISCUSSION.md)
- [Model Prompt and Checkpoint Policy](./docs/MODEL_PROMPT_AND_CHECKPOINT_POLICY.md)
- [Prompt, Checkpoint, and DriftGuard Templates](./docs/PROMPT_CHECKPOINT_TEMPLATES.md)
- [Checkpoint Policy Algorithm](./docs/CHECKPOINT_POLICY_ALGORITHM.md)
- [Side Effect Ledger Discussion](./docs/SIDE_EFFECT_LEDGER_DISCUSSION.md)
- [Drift Guard Discussion](./docs/DRIFT_GUARD_DISCUSSION.md)
- [Reference Frameworks and Observability Notes](./docs/REFERENCE_FRAMEWORKS_AND_OBSERVABILITY.md)
- [Agent Evolution Reading List and Notes](./docs/AGENT_EVOLUTION_READING_LIST.md)
- [Agent Evolution Innovation Synthesis](./docs/AGENT_EVOLUTION_INNOVATION_SYNTHESIS.md)
- [Storage and Recovery Discussion](./docs/STORAGE_AND_RECOVERY_DISCUSSION.md)
