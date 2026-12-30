# Phase 1 交付状态与剩余验收包

## 2026-12-30 持久 inbox 严格只读检查（P1-P4/P5 前置）

`UserCommandInbox::inspect_history` 已合入：只读现有 inbox 文件，按首行 Pending/严格恢复一致性转移规则检查
可见历史，拒绝缺失、未封口、重复/冲突命令身份、超总量（8 MiB）或超行（沿用 1 MiB 默认），并在锁不可用或
元数据变化时返回 `Unavailable`。它不写文件、不消费命令、不授予派发/恢复权限；仍返回完整 host-only payload。
现有 `update_status` 写入端宽松，可能产生严格检查拒绝的历史，已在 API/设计中明确。Codex 原补丁经审核修正了
行超限错误类型并补充文档；测试 `user_command_inbox` 37 passed，严格 Clippy/rustfmt/diff check 通过；未跑全量
套件、未调用模型。

## 2026-12-30 provider timeout 只读推荐预览（P1-P4）

新增 `steerbox model-call timeout <config.json> --by-task`：以可靠性报告的 p95 和匹配 profile 的
`timeout_ms` 给出只读推荐。只有成功延迟样本达到 30 个才给出增加建议，候选为 `p95*1.5`，上限
`MAX_TIMEOUT_MS`，绝不自动降低固定值；profile 未配置固定 timeout、样本不足或建议不增加时返回
None 与原因。它不改变运行 timeout、不自动重试、不改变路由；自适应 resolver 的运行时接入、
全局 metadata store 和 HTTP status 采集仍未实现。最终 live 项目现只有 6 个样本且 profile 未配置
`timeout_ms`，命令返回 `fixed_timeout_not_configured`。测试：bin 209 passed（隔离 `/temp`），
严格 Clippy/rustfmt/diff check 通过；未跑全量套件。

## 2026-12-30 provider 可靠性只读报告（P1-P4）

新增 `steerbox model-call reliability <config.json> --by-task`：只读现有 model-call 日志，按
task/provider/endpoint/model 汇总 successful/failed calls、latency 样本与未测量数、nearest-rank
p50/p90/p95/p99/max，以及 failure stage/class 计数。拒绝重复 model_call_id、私密/不安全标识；
不联网、不调用模型、不重试、不改写日志。使用最终两 cycle live 项目验证输出：6 次成功、0 失败、
p50=6778ms、p90/p95/p99/max=27981ms；样本数仅 6，不能当作稳定 p99 估计。per-profile 固定 timeout
已由 `a1e1a96` 实现；自适应 resolver/全局 metadata store/HTTP status 采集仍未实现。测试：bin 208
passed（隔离 `/temp`）、严格 Clippy/rustfmt/diff check 通过；未重跑全量套件。

## 2026-12-30 per-profile provider timeout 配置（P1-P4）

`ModelProfileConfig` 新增可选 `timeout_ms`（1..=300000ms），在配置加载时校验并应用到 OpenAI/Anthropic 适配器：普通/路由/恢复路径默认 30s，source proposal/feedback 未配置时默认 120s；显式请求 deadline 仍可覆盖。它只配置单次请求 client deadline，不改变 `--total-timeout-ms` 共享总预算、路由、授权或自动重试。尚无 provider 可靠性分位报告、HTTP status 采集和自适应 resolver；Provider timeout/quality 任务只完成固定配置切片。测试：config_provider_binding 16、source_patch_apply_cli 91、source_proposal_preflight_cli 15、lib 486/1 ignored、bin 206，严格 Clippy/rustfmt/diff check 通过。

## 2026-12-29 v2 记忆显式失效入口（P6）

`revoke_project_memory` / `expire_project_memory` 现按当前 active 版本工作：v2 写入
`{memory_id}:v{version}:memory_revoked` / `memory_expired`，payload `{memory_id, object_version}`，
causation 指向该版本激活事件；v1 事件 ID/payload 保持不变。失效后默认检索隐藏，历史 v2 重建仍可回放；
重复失效与非当前版本边界 fail-closed。新增 v2 revoke/expire 正反例与 v1 回归；未实现自动来源发现、
compared/baseline effect、跨项目共享或后台进化。测试：`memory_store` 71 passed、lib 486 passed/1 ignored、
bin 206 passed，严格 Clippy/rustfmt/diff check 通过（lib 计数含工作树中预先存在的未提交 approval_clock 测试）。
从 `db13e4d` 创建的干净 worktree 全量串行：141 个目标全部 `ok`，lib 482 passed/1 ignored、bin 206。

## 2026-12-29 Wiki-first 判定入口（P6 窄切片）

新增 `retrieve_wiki_first`，通过既有 scope、PolicyGate 和来源复核后，仅对当前有效页面返回 Wiki；未命中或失效返回需要独立授权的 memory fallback 提示，错误不转换为 fallback。未接入默认运行流程，也未自动读取 memory、发布或消费审批。可信风险判定、低风险自动发布及发布 policy/approval 闭环仍未实现；安全设计见 [WIKI_DEFAULT_SAFETY_DESIGN.md](WIKI_DEFAULT_SAFETY_DESIGN.md)。

## 2026-12-29 常驻控制宿主限定切片

新增独立内存状态机与注入式命令源，建模 worker 身份、边界轮询、在途 pause/cancel、失败和累计用量；补充 `SourcePoll::PartialFailure` 边界，同一次读取中已解码的取消与随后读取失败都保留，且不把损坏尾部后未读命令声称为已接收；设计见 [RESIDENT_CONTROL_SLICE_DESIGN.md](RESIDENT_CONTROL_SLICE_DESIGN.md)。它尚未接入持久 inbox、controller、OS 信号、CLI 或 status，进程重启对账与实际后台 worker 均未实现。现有 streaming 仍非网络增量 streaming；不能以此切片声称 live 控制面或 P1-P4 完整验收。


## 2026-12-29 同根两 cycle 真实模型验收（P1-P4）

在用户明确授权付费模型测试后，以提交 `c763335` 的 release 二进制（SHA-256 `c794ef25974dd6f82c5acc5e5dd08501dcd826e264bdeb508a5e4396a4b87035`）完成真实中转 `relay` / `deepseek-v4.1-flash-1017` 两 cycle 源码链：project `live-two-cycle-20261229-125951`，workspace `.steerbox/live-two-cycle-20261229-125951/workspace`，最终 `src/greeting.rs` 为 `Hey`。链为 proposal1（Hello→Hi）→ review/apply1 → feedback1 continue（Attempt 3）→ proposal2 continue（Hello→Hi 之后 Hi→Hey）→ review/apply2 → feedback2 final；最终 1 个 `task_run_started`、1 个 `task_run_succeeded`、6 Attempts、6 Loops，独立 `verify-source-in-task-cycles` 输出 `status=verified`、`root_task_status=succeeded`、`cycles_verified=2`。最终成功项目 model calls 6 次、0 failure，input 6263 / output 1544 / reported 7807 tokens；此前三次独立 live 尝试因 relay timeout/transport 失败，现场保留（0/2/3 次已完成调用）。未自动重试收费调用，未验证真实模型身份/账单。详见 [LIVE_SAME_ROOT_TWO_CYCLE_SOURCE_2026_12_29.md](LIVE_SAME_ROOT_TWO_CYCLE_SOURCE_2026_12_29.md)。

## 2026-12-29 memory version HEAD 干净全量测试（P1-P4/P6）

从 `d1b14af` 创建的干净 worktree 中以隔离 tmpfs `/temp` 运行
`cargo test --locked --offline --tests --quiet --no-fail-fast -- --test-threads=1`：退出码 0，141 个
测试目标全部 `ok`；lib 482 passed/1 ignored、bin 206 passed、memory_store 69 passed。该结果覆盖
v1→v2 memory version 切片及其既有测试回归，不包含真实付费模型、远程安装或两 cycle live。
之前 top memory version section 的 lib 486 包含工作树中预先存在的未提交 `src/approval_clock.rs`
4 个测试；干净提交为 482。

## 2026-12-29 项目记忆 v1→v2 版本链首个切片（P6）

实现同 `(project_id, memory_id)` 的显式 v2 版本：`ProjectMemoryVersionPromotion`、
`prepare_project_promotion_version`、`promote_project_candidate_version`、
`activate_project_memory_version`、`reconstruct_project_memory_version`。v2 使用独立 candidate、
review、policy、一次性审批与 publication；审批 capability 绑定 memory_id/object_version/父版本号/
父 publication/activation 引用/candidate 指纹/review 序号/validation digest。v1 事件 ID/schema 与重建
路径保持兼容；v2 事件使用 `{memory_id}:v{version}:memory_promotion_requested`、
`{memory_id}:v{version}:memory_promoted`、`{memory_id}:v{version}:memory_activated`。单条 v2
`memory_activated` 事件同时表达新版本 active 与父版本 superseded，payload 固定父/新 publication、
activation、版本、content digest、candidate fingerprint 和 lifecycle 字段。重建递归验证父链和精确
父引用；缺失、跳号、回退、分叉、同版本异内容、错误父版本、跨项目、复用审批和来源撤销均
fail-closed。默认检索/采用通过 `active_record` 选择最高 active 版本；v1 历史重建、旧 v1 adoption
replay 和旧 v1 effect 历史校验保持可用。父 activation 的 canonical 事件类型/全部 payload 被重新
校验且必须早于子 policy/intent 边界；父 publication 也按 memory_promoted 类型、project/aggregate/
payload 字段和父 candidate/review/policy 链重建校验，promote 在消费子审批前完整重建父 approval 链；
父来源撤销早于子 publication/在 promotion/activation 操作前观察到时阻断，晚于子 publication 不
重写历史；父显式失效同样按子 publication/activation 边界处理，当前 active 检索还按子 activation
序列检查父来源撤销；历史 v2+ 重建对目标来源使用 publication 边界。`memory_store` 69 passed、lib 486 passed/1 ignored（工作树包含预先存在的未提交 `src/approval_clock.rs` 4 个测试；干净提交 482 passed/1 ignored）、bin 206 passed；严格 Clippy、rustfmt、
diff check 通过；无付费模型调用。当前限制：v2 显式
revoke/expire API 未交付（active_record 仍检查 freshness/expires_at/环境/来源撤销）；完整测试集中于
v1→v2，递归 v3+ 规则已实现但未单独验收；分叉/同版本异内容、v2 新 adoption/effect 未单独验收；
父 freshness/expiry/环境变化不阻断独立验证的新版本；父失效/来源边界检查已补，自动来源发现、compared effect、跨项目共享、
后台再验证、完整 P6 registry/promotion 仍未完成。

## 2026-12-29 Wiki 发布显式一次审批（P6 窄切片）

新增 `project_wiki_publish_capability(publication) -> Result<String, WikiError>`：对通过
`WikiPage::validate` 的完整 publication 计算确定性 `wiki-publish-v1:sha256:<hex>`，绑定 canonical
page/revision/packs 与 source/evidence 内容。新增 host-only
`publish_project_wiki_revision(publication, approval_path, approval_request_id, store, log, as_of)`：
复用拒绝路径校验 exact generated Draft/Pending v1 publication（candidate/generated event 唯一匹配、
causation/顺序/时间及重建 Draft 全字段一致）并拒绝早于生成时间的 `as_of`；只读
`ApprovalStore::inspect`，要求请求 ID 唯一记录满足 project 匹配、`tool_id=publish_project_wiki_revision`、
capability 匹配、`status=Consumed`、`scope=Once` 且 `created_at <= resolved_at <= as_of < expires_at`，
不再次消费审批。构造 Published/Passed/Published v1 快照（保留 revision 内容/created_at，
`page.updated_at=as_of`）并通过 `WikiPage::validate`。任何 store append 前，以该 published 快照和
`as_of` preflight sealed EventLog 与现有 `wiki_revision_published` audit：拒绝冲突/重复 audit、
event-id 碰撞、unsealed/unsnapshot 日志、changed publication，以及现有 published audit 的
`sequence_no` 不严格晚于 generated event sequence；空 store + 冲突 audit 或 unsealed log 不得改变
store 字节。随后 store 当前缺失则 append、等于快照则跳过、不同则拒绝；最后调用既有
`record_project_wiki_revision_published` 写/重放审计。store append 与 audit 非原子；partial retry 必须
使用完全相同的 `as_of`，store-only/audit-only 在任一方向改变均于 store 变更前拒绝；匹配同一 as_of
的 audit-only 可 append store 后 replay audit，store 已写/audit 失败可安全重试跳过 append。不建立低风险
自动发布、默认 wiki-first、多 EvidencePack/策略驱动生成、发布策略门禁（若有）、发布 candidate
工作流或政策/授权授予。

验证（`unshare -m` 挂载 tmpfs `/temp` 运行）：`wiki_contracts` 62 passed；lib 486 passed/
1 ignored（工作树包含预先存在的未提交 `src/approval_clock.rs` 4 个测试；干净提交为 482 passed/1 ignored）；bin 206 passed；changed targets 严格 Clippy、rustfmt 通过；未调用付费模型。测试覆盖
positive approval+store+audit、store-only/audit-only 同 as_of partial replay、空 store+冲突 audit/
unsealed log 保持 store 不变、store-only/audit-only 改 as_of 双方向拒绝、缺失/错 project/tool/
capability/scope/status/过期/未来 resolved 审批、篡改 draft/candidate、早 as_of、store 冲突、audit
冲突、审批不再次消费、published-before-generated 顺序拒绝、无自动/授权/default wiki-first 副作用和
无正文泄露。发布策略门禁（若有）、
低风险自动发布、默认 wiki-first、多 EvidencePack/策略驱动生成、完整 published/rejected 生命周期和
发布 candidate 工作流仍开放。

## 2026-12-29 最终 HEAD 的发布包回归（P1-P4）

对提交 `f8cb06a625ca4a8237e05d9581a76fd7ff08f6b5` 再次执行
`scripts/verify_local_install.sh --release-package --authorize-build once --authorize-tests once`：退出码 0，
`release_package=passed`、`local_install=passed`、`credentials_disabled=failed recorded_failures=1
workspace=unchanged`；package_sha256=`b0739ac5a01941ed68500be55d91533de7416a5e2873ff4b6af7d3124cb06b76`，
binary_sha256=`840f64a97fdd60a3552027a18fba067a772f2b08700e693a173da3c064ae5eba`，template_sha256=
`35b6cc14a826e32ebe01cc7e2533ba1974ae6aea8db59cdfa82b298797851ea9`，published=false。该回归覆盖
release package 成员/SHA 校验、安装版初始化/预检/禁用凭据、三协议 loopback 写入/取消/验证/失败保留和
route approval；不包含远程安装、真实付费模型或两 cycle live。

## 2026-12-29 干净提交全量测试串行回归（P1-P4）

在从 `db54b10` 创建的干净 worktree（仅追加 `tests/recovery_inspect_cli.rs` 的 state fixture 修正）中，
以隔离 tmpfs `/temp` 运行 `cargo test --locked --offline --tests --quiet --no-fail-fast -- --test-threads=1`：
退出码 0，141 个测试目标全部 `ok`，其中 lib 482 passed/1 ignored、bin 206 passed。`recovery_inspect_cli`
的 `matching_state` 缺少当前 `LoopState` 已序列化的 `project_id` 字段，导致干净 HEAD 下该测试失败；
仅修正测试 fixture。注意：更早记录中的 lib 484/486 包含当时工作树里未提交的 `src/approval_clock.rs`
所增加的 4 个测试，不属于当前提交；相关切片自身目标测试计数不受影响。默认并行运行曾出现 2 个
empty_sum control 测试和 1 个 controller snapshot 测试的时序/隔离失败，三者串行重跑通过；本记录以
串行全量结果为准。

## 2026-12-29 当前提交的隔离发布包回归（P1-P4）

对提交 `30c299a72e04188b612d620eb8f6475b9007d1bf` 执行
`scripts/verify_local_install.sh --release-package --authorize-build once --authorize-tests once`（隔离临时目录、
无真实凭据、无付费模型、仅 loopback HTTP）：退出码 0，`release_package=passed`、`local_install=passed`、
`credentials_disabled=failed recorded_failures=1 workspace=unchanged`。输出：package_sha256=
`afe56b938f45447088348d6c0f8377eea7c49c9a80aa3102996ff9064d59c820`，binary_sha256=
`22c8288143f3e21d0c5bb5c88ce80adb6695d3c81b73b4e1452404cf7a6a23d2`，template_sha256=
`35b6cc14a826e32ebe01cc7e2533ba1974ae6aea8db59cdfa82b298797851ea9`，published=false。回归覆盖 release
package 成员/SHA 校验、安装版初始化/预检/禁用凭据、三协议 loopback 写入/取消/验证/失败保留和 route approval；
不包含远程安装、真实付费模型或两 cycle live。

## 2026-12-29 当前提交的隔离安装回归（P1-P4）

以提交 `db45d751c44a39b1b99c59d0f1ff00a56d0f8e77` 的 `git archive` 快照在隔离临时目录执行
`scripts/verify_local_install.sh --committed --authorize-build once --authorize-tests once`（无真实凭据、
无付费模型调用，仅测试 loopback HTTP），退出码 0，输出 `install_source=committed sha=db45d751...`、
`local_install=passed`、`credentials_disabled=failed recorded_failures=1 workspace=unchanged`。该回归
覆盖安装版初始化/预检/禁用凭据失败路径、三协议 loopback 写入/取消/验证/失败保留、route approval
等既有 P1-P4 安装门槛；不包含真实远程安装、真实付费模型或两 cycle live。

## 2026-12-29 Wiki Revision 拒绝审计（P6 窄切片）

新增 host-only `wiki::record_project_wiki_revision_rejected(publication, reason_code, log, as_of)`：
输入须为已生成的 Draft/Pending v1 publication 且通过 `WikiPage::validate`；`reason_code` 仅接受
关闭集合 `conflict`/`insufficient_evidence`/`source_revoked`/`stale`/`verification_failed`/
`policy_rejected`/`superseded`/`manual_rejection`。要求日志中唯一、canonical、payload 匹配的
`wiki_revision_generated` 事件（同 project/page/revision/candidate/object_version/parent）以及该
project/candidate 唯一、精确 payload 的 `wiki_page_candidate_created` 事件；
`generated.causation_id` 必须等于 candidate event ID，candidate 序号早于 generated，
`candidate.created_at <= candidate occurred_at <= generated occurred_at`；以生成事件时间从 candidate
payload 重建完整 Draft publication（title/topic_key/claims/content_ref/生成器标签/evidence pack 内容/
fingerprint/evidence_pack_ids/source_refs/ID/version/parent/lifecycle/scope/confidence/时间戳及状态）
并与传入 publication 逐字段比较。生成事件先于拒绝，`as_of` 不早于生成事件时间；缺失/篡改/重复/
不匹配 candidate 或 generated、缺失/篡改/重复/不匹配、非 Draft/Pending、Published/Published、错误
ID/reason、早时间及 publication 任一字段篡改均拒绝。追加确定性 metadata-only
`wiki_revision_rejected` 事件：payload 仅 candidate/page/revision IDs、object_version、parent、
evidence_pack_ids、source_refs、reason_code，不含 page/claim/source 正文；精确重放匹配 canonical
envelope 且既有拒绝事件序号严格大于生成事件，冲突/重复拒绝事件 fail-closed。不写
`WikiPublicationStore`、不产生 `wiki_revision_published`、不消费审批、不自动发布、不建立默认
wiki-first、不授权读取或来源。

验证（`unshare -m` 挂载 tmpfs `/temp` 运行）：`wiki_contracts` 53 passed；lib 486 passed/
1 ignored；bin 206 passed；changed targets 严格 Clippy、rustfmt 通过；未调用付费模型。测试覆盖
生成→拒绝+重放、缺失/篡改/重复/错序 candidate/generated、早时间、非法状态/ID/reason、重复/冲突
拒绝事件、title/claims/evidence pack/timestamps/content_ref/generator 字段篡改、无 store/query/
approval/authorization 副作用和无正文泄露。发布审批、低风险自动发布、默认 wiki-first、多
EvidencePack/策略驱动生成和发布 candidate 仍开放。

## 2026-12-29 Wiki Revision 草稿生成（P6 窄切片）

新增 `wiki::generate_project_wiki_revision(candidate, log, as_of)`：要求唯一且 payload 完全一致的
source-readback `wiki_page_candidate_created` 事件（Project/candidate），Project 范围与当前 marker
（`candidate_state="new"`、`validation_plan="source_readback_v1"`、
`freshness_status="verified_at_creation"`、`risk_class="high"`、合法 Wiki candidate_id）、单个完整
EvidencePack/合法 claims/source_refs、来源未撤销。candidate event 的 `occurred_at` 必须合法且
`candidate.created_at <= occurred_at <= as_of`；`as_of` 不早于候选时间。确定性生成 Draft/Pending v1
page/revision（parent 空、固定 generator/prompt 标签）并通过 `WikiPage::validate`，追加 metadata-only
`wiki_revision_generated` EventLog 事件（确定性 ID；payload 仅 project/candidate/page/revision IDs、
object_version、parent、evidence_pack_ids、source_refs、risk_class，无正文）。精确重放必须匹配
canonical envelope，且既有事件 `occurred_at` 合法不早于候选时间、`sequence_no` 严格大于 candidate
event；缺失/篡改/重复 candidate、错误 marker/project、撤销来源、冲突/重复或时间/顺序错误、写入
不确定均 fail-closed。只生成草稿审计：不写 `WikiPublicationStore`、不产生 `wiki_revision_published`、
不消费审批、不自动发布、不建立默认 wiki-first、不发布 candidate；候选 marker 是可信宿主元数据而非
授权/审批/来源真实性证明；该生成切片本身不产生 `wiki_revision_rejected`，后续拒绝审计切片已补，
见顶部；多 EvidencePack/策略驱动生成、发布审批、低风险自动发布、默认 wiki-first 和完整
published/rejected 生命周期仍开放。

验证（`unshare -m` 挂载 tmpfs `/temp` 运行）：`wiki_contracts` 47 passed；lib 486 passed/
1 ignored；bin 206 passed；changed targets 严格 Clippy、rustfmt 通过；未调用付费模型。覆盖草稿
roundtrip/replay、无 body/claim/excerpt 泄露、缺失/篡改/重复 candidate、无效证据/claims、错误
project/marker、早 as_of、candidate event 早于 candidate.created_at、generated event 早于 candidate
event、revoked source、冲突/重复生成事件及 draft-only 无 store/query/发布事件。

## 2026-12-29 同根两 cycle 独立校验硬化（P1-P4）

在 `verify_source_in_task_cycles` 上补齐 proposal 阶段的基数/配对校验：要求 `attempt_started`、`attempt_finished`、`loop_started`、`loop_completed`、`strategy_selected`、`loop_stop_condition`、`resolved_loop_stopped` 各一次；按 model call 校验开始/完成、quality、model step consumed/settled，按工具调用校验 requested/completed/consumed；proposal `policy_decision` 现在与 `tool_call_requested` 一一配对，要求同 step/tool、`aggregate_type=policy`、`aggregate_id=tool_id`、decision=`allow` 且位于 request 之前，并拒绝额外、缺失、重复、错配或晚于 request 的 policy。continuation claim 的 budget 与 Attempt 4 之前 StateStore 重建的 TaskRun budget 精确比较；最终 root task evidence 显式要求 final feedback 的 model completion 事件引用。新增两个 cycle 修改不同 target path 的 before-version 重建正例及 receipt/selector/当前字节篡改负例。仍不重算 continuation 的完整任务授权摘要，apply verification 的 task evidence 仍按字符串存在性检查；动态 evidence/quality 事件不做固定逐条配对。

验证：`source_patch_apply_cli` 91 passed、`source_proposal_preflight_cli` 15 passed、lib 486 passed/1 ignored、bin 206 passed；changed targets 严格 Clippy、rustfmt、diff check 通过；未调用付费模型。

## 2026-12-29 显式可信 Wiki 修订发布审计（P6 窄切片）

新增 `wiki::record_project_wiki_revision_published(publication, store, log, as_of)`，复用
`WikiPublicationStore` 当前快照与既有 scoped-writer/capacity/snapshot/日志锁模式：仅接受
Project Published/Published、通过 `WikiPage::validate` 且与 store 当前 project/page 快照完全
相等的 publication；拒绝缺失/旧版本/不同内容/领先/歧义 store 状态和早于 `page.updated_at` 的
`as_of`。成功追加 metadata-only `wiki_revision_published` 事件（确定性 project/page/revision
事件 ID；payload 仅 project/page/revision/object_version/parent revision/evidence_pack_ids/
source_refs），不写 page/claim/source 正文。精确重放返回既有序列；重复/冲突事件、日志快照竞态
和写入不确定性 fail-closed。该入口不修改 store、不生成 revision、不发布 candidate、不消费审批、
不建立默认 wiki-first 或低风险自动发布；store append 与 EventLog audit 是独立操作，宿主须先保证
store 当前快照再审计，audit 失败可重试，不承诺跨 store 原子事务。

验证（`unshare -m` 挂载 tmpfs `/temp` 运行）：`wiki_contracts` 41 passed；lib 484 passed/
1 ignored；bin 206 passed；changed targets 严格 Clippy、rustfmt 通过；未调用付费模型。新增覆盖
有效 store+audit+replay、缺失/不同/旧/领先 store 拒绝、无效/draft/早时间拒绝、冲突/重复事件拒绝、
非 canonical replay envelope（goal/task_run/producer/redaction/early occurred_at）拒绝、无 body/
claim/source 泄露、store 不变、无 authorization/source 读取和无自动发布/authorization/source 变更。

## 2026-12-29 受信 Wiki 发布快照存储与只读 host 适配（P6 窄切片）

新增 `wiki::WikiPublicationStore` 与 `wiki::WikiPublicationStoreHost`。store 是 host-owned
append-only JSONL 发布快照存储；`open` 只预检查叶路径并创建必要父目录，不获取锁或校验历史；
`append`/`read_all`/`current_publications` 获取锁并使用 pinned parent、owner-only、单链接的失败
关闭 I/O。仅接受 `MemoryRecordScope::Project`、`WikiLifecycle::Published`、
`publish_decision=Published` 的完整宿主快照，并通过既有 `WikiPage::validate`。同一
project/page 首条要求 `object_version=1`、`parent_revision_id=None`，后续要求
`object_version=previous+1`、`parent_revision_id=previous.revision_id`；重复 revision/
object_version、缺链/乱序、覆盖、畸形/未知字段记录、不安全路径/权限均 fail-closed。每条记录
必须以换行结束：非空且末字节不是 `\n` 的 store（含未终止空白尾部）、空行或仅空白行在读取
和 append 前拒绝，append 不写数据。`revision_id` 当前在整个 store 全局唯一（强于 per-page）。`read_all` 保留完整
历史，`current_publications` 每页返回最新快照。`WikiPublicationStoreHost` 在构造时加载一次
current publications 快照（之后的 append 不会自动可见），父目录须为可信私有 host 目录；它只
提供该快照，`authorized_scope`/`now_utc`/`source` 仍委托给可信 authority host；复用既有
`query_project_wiki`，store 不授予授权、不认证来源。`WikiPublication` 现在使用严格
deny-unknown-fields 序列化。

边界：该 store 切片本身不建立默认 wiki-first、不自动发布、不生成/发布 revision、不消费发布
审批、不写 `wiki_revision_generated`/`wiki_revision_published`/`wiki_revision_rejected` 等 EventLog
发布审计；现有 query 仍按 authority/source/expiry/low-confidence 规则工作。append 不是事务日志：
物理写入/同步失败可能留下损坏尾部，后续读取按 JSON/revision/unterminated 错误 fail-closed 拒绝，
不自动截断或修复。2026-12-29 后续显式 host publication audit 切片已补当前快照的
`wiki_revision_published` 审计，见顶部；草稿 revision 生成已由后续切片补，自动发布/默认 wiki-first/
发布审批/完整生命周期仍未完成。

验证（`unshare -m` 挂载 tmpfs `/temp` 运行）：`wiki_contracts` 36 passed；lib 484 passed/
1 ignored；bin 206 passed；changed targets 严格 Clippy、rustfmt 通过；未调用付费模型。新增覆盖
store 序列化 roundtrip、store host 查询、revision 链正负例、重复/跳号/乱序/覆盖拒绝、畸形/未知
字段和不安全文件、无半条记录、换行终止/未终止空白尾部、空行/仅空白行及 append 不改写、authorization/source
revocation/expiry/low-confidence 仍由 authority/query 执行，并验证 authority publications 未被读取。

## 2026-12-29 项目记忆 local_recipe observed-only 效果（P6 窄切片）

`ReadOnlyLoopController::record_project_memory_effect` 现在同时接受 `model_input` 与基线只读
`local_recipe` 的历史采用；仍保持 observed-only/count、无 baseline/compared、无 prompt 注入、
无记忆变更、无授权。`local_recipe` 历史采用复用 adoption recording 的严格 provenance helper：
完整 `tool_call_completed` payload、latest 同 scope/attempt `tool_call_requested` 的
`tool_call_identity` 绑定、请求前 latest step/tool `policy_decision` allow 与 aggregate identity、
当前 Goal `allowed_tools`/`forbidden_tools`、附加 `ToolCallRecordStore` 的 completed 记录，以及
完整检索链、retrieval-used 摘要匹配和 adoption policy allow；adoption 事件 step 必须匹配已验证
payload step；effect 在采用校验前对所有 in-scope adoption 强制
`(consumer_event_ref, memory_id, object_version)` 到唯一 `adoption_id`，重复键拒绝。
`model_input` 历史校验保持原行为。缺少 store/record、伪造/mismatched consumer、
错误 recipe/scope/policy、baseline/compared 均 fail-closed；`compared`/baseline effect、verified
custom recipe candidate/registry/promotion、版本替代/再验证、来源自动检测、默认 wiki-first/自动发布、
promotion materialization 与 WorkingMemory 持续闭环仍未交付（受信 Wiki 快照存储已由后续 2026-12-29
切片补齐，见顶部）。

验证（`unshare -m` 挂载 tmpfs `/temp` 运行）：`memory_store` 58 passed；lib 484 passed/
1 ignored；bin 206 passed；changed targets 严格 Clippy、rustfmt 通过；未调用付费模型。新增覆盖
真实 `git_status` producer 的 local_recipe effect、model_input+local_recipe 混合 adoption group、
replay/idempotency、重复 adoption 幂等键拒绝、effect-time Goal allowed/forbidden、adoption step
不匹配、缺失/拒绝 adopt_project_memory policy、forged/missing/mismatched consumer、missing
store/record、wrong recipe/scope/policy、baseline unsupported，并保留 `model_input` 回归。

信任边界：效果校验仅证明可信宿主 EventLog、当前 Goal、policy 事件与附加 ToolCallRecordStore
彼此一致；宿主仍可伪造一致的日志/记录，API 不能证明工具实际执行或 recipe 实际使用记忆。

## 2026-12-29 项目记忆 local_recipe 基线只读采用（P6 窄切片）

`ReadOnlyLoopController::record_project_memory_adoption` 现在同时支持
`MemoryConsumerKind::ModelInput` 与 `LocalRecipe`，保持既有 `memory_adopted` 事件 schema、
检索 requested→filtered→used 链、active record 时效/摘要重验、`adopt_project_memory`
PolicyGate 与幂等规则不变；`model_input` 路径不要求 ToolCallRecordStore，行为不变。
`local_recipe` 的 `consumer_event_ref` 必须唯一指向同一 project/goal/task_run/loop/attempt 中、
`memory_retrieval_used` 之后提交的 `tool_call_completed` 事件；payload 的 `step_id`、
`tool_call_id`、`tool_id`、`recipe_ref` 必须非空，`executed` 与 `output_redacted` 必须为
`true`。还必须满足：

- 同一 scope/attempt 中在完成事件之前解析**最新**匹配的 `tool_call_requested`（payload 的
  `step_id`/`tool_id`/`recipe_ref` 与完成事件相等；同一 step/tool/recipe 可重复调用），且完成
  事件的 `tool_call_id` 等于 `tool_call_identity(loop_run, that_request.sequence, step_id,
  tool_id)`；若更晚的匹配 request 与 completion identity 不一致则拒绝，旧 request 仍保留在历史。
- 同一 project/goal/task_run/loop 中、请求之前存在该 step/tool 的 `policy_decision`
  （`aggregate_type=policy`、`aggregate_id=tool_id`），且请求前最新匹配决定必须为 `allow`；
  控制器当前 Goal 的 `forbidden_tools`/`allowed_tools` 必须允许该工具。
- 控制器已附加的 `ToolCallRecordStore` 中必须存在 `completed` 记录，精确匹配
  project/goal/task_run/loop/step/tool/tool_call_id；缺 store、缺记录、只有 `started` 均拒绝。
- 仅允许 `ToolRegistry::baseline()` 中 `SideEffectClass::None` 的基线只读 recipe，profile 的
  `recipe_ref` 必须与 payload 精确相等；`edit_markdown`、`restore_workspace_snapshot` 等工作区
  写 recipe 被排除，因为其审批/写入/验证链不同且不产生该 `tool_call_completed` 记录。
- 校验通过后，若 consumer envelope 的 `step_id` 为 `None`（真实 producer 不设置该字段），
  `memory_adopted` 事件复制已验证 payload 的 `step_id`。同键同内容重放、同键异 adoption_id/
  consumer 或同 adoption_id 异键继续拒绝，`consumer_kind` 保留在事件 payload。

信任边界：校验只证明可信宿主提交的 EventLog、控制器当前 Goal、policy 事件与附加
ToolCallRecordStore 彼此一致；宿主仍可伪造彼此一致的日志/记录，API 不能独立证明工具实际执行、
不能证明 recipe 实际使用了记忆，不注入 prompt、不授予权限、不产生效果事件。该 adoption 切片
本身未扩展效果；2026-12-29 后续 observed-only local_recipe effect 切片已补，见顶部。verified
custom recipe candidate/registry 或 recipe promotion、compared 效果、版本替代/再验证、来源自动
检测、默认 wiki-first/自动发布、promotion materialization 与 WorkingMemory 持续闭环仍未交付
（受信 Wiki 快照存储已由后续 2026-12-29 切片补齐，见顶部）。

验证（`unshare -m` 挂载 tmpfs `/temp` 运行）：`memory_store` 54 passed；lib 484 passed/
1 ignored；bin 206 passed；changed targets 严格 Clippy、rustfmt 通过；未调用付费模型。新增/更新
覆盖 full tool payload/identity/policy/record provenance、两次同 step/tool 顺序执行的真实
producer 第二 completion 采用、missing store/request/policy/completed record、started-only、
later-request identity 不匹配、latest policy block、wrong project/goal/aggregate policy、policy
deny、forbidden/not-allowed tool、wrong scope/recipe、pre-retrieval、revoked/expired active
record、replay/idempotency 与 `model_input` 回归。

## 2026-12-29 同根两 cycle 独立只读源码复验（同任务反馈切片 6）

新增 `verify_source_in_task_cycles` 与 CLI `dev verify-source-in-task-cycles`，接收最终当前源码 manifest
与按 cycle1→cycle2 排列的两对 `--apply-result`/`--proposal-source`；只读锁定事件/审批账本与锁文件、
比较 metadata，不写文件、不消费审批、不调用模型。它验证 root `Succeeded` 且恰好 6 Attempts/6 Loops、
唯一 `task_run_started`/最终 `task_run_succeeded`、cycle1 apply Attempt 2/approval1 与 held feedback
Attempt 3（无任务成功）、proposal2 continuation Attempt 4（同 root、无第二 task_run_started、held
feedback lineage/claim）、cycle2 apply Attempt 5/approval2/bytes、最终 feedback Attempt 6/root success；
独立重推两个 proposal source、重算两个 approval digest 并核对两条审批记录/目标 Loop 唯一性、两条
apply 链/policy/step/verification/evidence、两个 feedback 阶段、continuation claim，以及从最终 manifest
+ receipt2 before + receipt1 before 重建的 cycle1/cycle2 before versions 与最终当前 workspace 字节。
跨 cycle receipt/selector 交换、缺失/替换回执、审批/proposal/feedback/model/evidence 篡改、错误
parent/Loop ID、额外 Attempts/Loops/事件等均 fail-closed。新增阶段事件白名单与根身份绑定：proposal 阶段只允许只读提案/模型/工具/policy/step/loop/用量/
evidence/stop 事件并拒绝写入/验证/失败事件；apply 阶段只允许已声明 apply 链事件，拒绝未计入的
model/tool/verification/write/failure 事件；所有引用已知 Loop/Attempt 或 root TaskRun 的事件要求
project/goal/task/task_run 与 Aggregate 身份匹配，并按 loop 或 attempt 归属检查。feedback 阶段改为
显式允许集合与基数（各合法事件 1 次，`task_run_succeeded` 0/1；拒绝未知事件、heartbeat、额外
quality/evidence、重复允许类型与未知 Loop）。单 cycle `verify_source_in_task` 保持原行为。

验证（隔离 `/tmp`+tmpfs `/temp`）：`source_patch_apply_cli` 90 passed（含完整两 cycle 正例、
API+CLI 无写入快照、两 cycle receipt/selector/审批/事件/反馈/model/evidence/lineage/额外事件篡改负例、
最终 manifest/当前字节负例），`source_proposal_preflight_cli` 15 passed，lib 484 passed/1 ignored，
bin 206 passed；changed targets 严格 Clippy、rustfmt、diff check 通过；未调用付费模型。已有单 cycle
live 证据仍由只读 verifier 离线复验成功。

## 2026-12-29 同根两 cycle 源码继续（同任务反馈切片 5）

`--retain-task twice` 为同一 root 预留两 cycle 固定预算（6 Attempts、`2*(limit+2)` Steps、
`2*(limit+1)` Model calls、`2*(2*limit+1)` Tool calls、按 cycle 翻倍的其余上限）；`once` 行为、授权
摘要与预检形状保持原样。feedback 新增 `--continue-task once`，仅允许两 cycle root（max_attempts=6）
且首 cycle（反馈前 2 Attempts）并在反馈后保留可容纳完整下一 cycle 的预算，否则预检与执行均拒绝；
成功将 Attempt 3 收尾为 `succeeded`/`not_run`、root 保持 Running 且不写 `task_run_succeeded`；默认
feedback 仍完成 root，预检暴露 `continue_task` 且模式进入授权摘要。source proposal 新增
`--continue-task <parent_attempt>`，在 held feedback 之后以同一 Running root 启动 Attempt 4 与新
proposal Loop，无第二个 `task_run_started`，校验同原点、确定性 Attempt/Loop lineage、held feedback
的 claim/单模型调用/attempt_finished evidence、verifier 同步的 forbidden event 集、model call aggregate、
apply authorized before/after/path/workspace 绑定与 apply Attempt evidence、唯一 ID/剩余预算，成功保持
Attempt 4 `waiting_human`；
continuation 预检只读事件历史、不打开 stores/locks，预检/摘要绑定 `task_continuation`
（root/parent/Attempt/loop/workspace_ref/budget）并报告 `continuation_history_checked=true`。feedback
目标验证完整确定性 Attempt/Loop 祖先链，泛化到 apply Attempt 5 / feedback Attempt 6 及最终
feedback；apply 审批占用只按新目标 Loop/request 判断，前一 cycle 已 Consumed 审批可共存，新
Loop/request 的复用/重复/未知审批仍拒绝（不按 root/tool 拒绝其他历史审批）。旧 once 单 cycle 链路
保持通过。`verify_source_in_task` 未泛化到两 cycle：它仍只验证单 cycle，遇到两 cycle root
fail-closed 拒绝，文档/帮助明确不宣称多 cycle 验证。

验证（隔离 `/tmp`+tmpfs `/temp`）：`source_patch_apply_cli` 88 passed（含注入 transport 的完整
proposal1→apply1→feedback1 继续→proposal2→apply2→feedback2 链、CLI/preflight 模式与摘要、
continuation 预检只读快照、feedback 继续的两次 cycle/步骤/模型/工具预算不足负例、lineage/claim/
evidence 篡改拒绝、wrong parent/root/loop/预算不足/旧审批复用/未继续第二 cycle/单 cycle 约束与两
cycle verifier fail-closed 负例），`source_proposal_preflight_cli` 15 passed，lib 484 passed/1
ignored，bin 206 passed；changed targets 严格 Clippy、rustfmt、diff check 通过。未调用付费模型。

## 2026-12-29 独立 plan_invalidated 正式事件（P5）

新增正式 `plan_invalidated` task_run 生命周期事实，记录被替换计划旧 goal/plan revision 的失效关系：
事件信封使用 `aggregate_type=task_run`、`aggregate_id=task_run_id`，绑定 project/goal/task/task_run/
attempt/loop，`redaction_class=metadata_only`，`correlation_id=loop_run_id`，`causation_id` 指向同次内部
`goal_revised_and_plan_replaced` 的 stored event_id，`occurred_at` 复用同次 `goal_revision_created`。
payload 闭合为 `schema_version=1`、`invalidated_goal_revision`、`plan_id`、
`invalidated_plan_revision`、`replacement_goal_revision`、`replacement_plan_revision`，不记录目标或
计划正文。生产者仅在写有 `task_run_started` 的非 repair observation controller 的
`revise_plan_objective` 路径生成；repair 和未记录 `task_run_started` 的 controller 保持原行为。
观察路径现按内部计划事件、`goal_revision_created`、`plan_invalidated`、`task_run_evidence` 四次追加并
预留 4 条容量；任一正式事件或 evidence 失败时不提交 controller 状态、阻断 token 预算，并保留可核对
且 fail-closed 的前缀；没有 `plan_invalidated` 的旧日志与既有 `goal_revision_created` 记录保持兼容。

StateStore 将该事件纳入 task_run lifecycle 校验：当前 Running Attempt、唯一 event_id、lifecycle sequence
排序、aggregate/schema/scope、metadata-only、非空 loop 与 causation；要求存在当前 TaskRun 最近一次
已接受 `goal_revision_created`，事件 sequence 晚于该源事件，project/goal/task/task_run/attempt/loop 与
源事件一致，causation 指向同 task_run/loop/attempt 且 sequence 更早的内部计划事件，内部 payload 与旧/
新 plan/goal revision 和 plan_id 完全对应；同一旧 plan revision 重复失效、重复 event_id、乱序、终端或
非当前 Attempt、缺失源 goal revision 或伪造计划修订均拒绝。成功后作为生命周期事实恰好增加一次
TaskRun object_version，不消耗 goal revision 预算、不独立刷新 heartbeat（复用同次修订时间）；它不改变
严格 plan 投影，`RecoveryInput` 继续通过 StateStore 重建整体核对，成功观察路径为 `InputsMatchOnly`，
失败前缀报告 `InconsistentState` 且 `resume_authorized=false`。未修改 `plan_revision_projection` 或
`RecoveryInput` 代码；未实现 controller resume、跨进程恢复或完整 P5。

验证（可写 `/temp` 的隔离 mount namespace）：`cargo test --lib loop_controller::observation`
8 passed、`state_store` 20 passed、`task_run_state` 41 passed、`plan_revision_projection` 9 passed、
`recovery_input` 60 passed、`loop_controller` 72 passed；`cargo test --lib` 484 passed/1 ignored、
`cargo test --bins` 206 passed；changed targets 严格 Clippy、`cargo fmt --check`、`git diff --check`
通过；未发起付费模型调用。合同见 [PHASE_1_CONTRACTS.md](PHASE_1_CONTRACTS.md) `plan_invalidated` 段。
仍缺 controller resume、跨进程恢复、完整 P5 与真实剩余验收。

## 2026-12-29 同 TaskRun 独立只读源码复验（同任务反馈切片 4）

新增 `verify_source_in_task` 与 CLI `dev verify-source-in-task`：只读锁定事件/审批账本，重建 StateStore，
允许 root Running（proposal+apply 两 Loop）或 feedback 后 Succeeded（额外确定性 feedback Loop，当前
Attempt 3），但仍独立验证 apply Attempt/Loop、闭合 apply 回执、由调用方 selector 独立推导的 proposal
source、重算的 same-root approval digest、apply claim/source_patch_authorized/source chain/policy/step/
loop/attempt evidence、唯一 Consumed/Once 审批记录及当前工作区字节；不写事件/状态/审批/工作区、不消费
审批、不调用模型，任何不匹配 fail-closed。Succeeded 分支进一步验证 feedback 阶段：唯一
`source_feedback` claim（schema/root/proposal/apply/feedback Attempt/loop、闭合 SourceFeedback、
prompt_hash 格式、workspace_ref、project/goal/root）、唯一 feedback Attempt 3 attempt_started
（resume/parent/route/prompt-pack）、唯一一次 feedback model call（complete_loop/非空 summary/无
action）、无 tool call、step/loop 事件、feedback attempt_finished（succeeded/not_run、evidence 含
apply verification 与 feedback model completion）及唯一 root `task_run_succeeded`（feedback Attempt，
最终 evidence 含 apply verification）。成功输出 `status=verified`、`bytes_verified=true`、
`tests_run=false`、same-root IDs、approval/source-set/workspace 摘要、verification 事件/序列与
`source_binding`。现有 live 证据链（root `task-propose`，proposal→apply→feedback，3 Attempt/3 Loop）
在恢复的 runtime backup 上离线独立复验成功，输出已保存到
`.steerbox/p44-live-same-task/evidence/verify-in-task.json`；使用提交 `5b4352a` 干净 release
二进制（SHA-256 `63deed1a...`）复验 apply+feedback 事件证据，runtime/workspace 前后文件哈希一致。
未调用付费模型。

验证（隔离 `/tmp`+tmpfs `/temp`）：`source_patch_apply_cli` 85 passed（含 root Running 与 feedback 后
Succeeded 正例、CLI 复验、无写入及 selector/auth/approval/capability/result/bytes/origin/claim/
verification/policy/step/extra loop/missing approval 与 feedback claim/model call/tool/evidence/
root-success 负例），`source_proposal_preflight_cli` 14 passed，
bin 206 passed，lib 483 passed/1 ignored；changed targets 严格 Clippy、rustfmt、diff check 通过。
独立复验验证的是 apply 链、当前字节与 feedback 阶段事件证据（claim、唯一 model call、无 tool/action、
evidence、root success）；不执行 live 模型调用或审批消费；第二次源码提案与生产续跑仍未实现。

操作手册：[SAME_ROOT_SOURCE_DEVELOPMENT_RUNBOOK.md](SAME_ROOT_SOURCE_DEVELOPMENT_RUNBOOK.md) 给出当前可用的安装/初始化/
第三方中转配置、source proposal、review/apply、feedback 和独立 verify 命令模板（命令模板不包含
凭据值，实际真实调用仍需明确费用授权）。

安装验证：在提交 `b73ef2b` 上于隔离 `/tmp` + tmpfs `/temp` 执行
`bash scripts/verify_local_install.sh --committed`，退出码 0，最终输出 `local_install=passed`
（日志 `.steerbox/p46-install-verify.log`）。该验证不调用真实模型；包含当前代码路径的离线安装/
初始化/三协议回环检查。

## 2026-12-28 同 TaskRun 源码提案→apply→feedback 首次真实 LLM 验收

以提交 `0cf85745adfd795733288f8f141cb415921cbbd6` 的干净 release 二进制（SHA-256
`65d4886d...`）在隔离合成工作区完成真实第三方 Chat relay 全链路：`init`/`config validate`/
`config check-credential` → `provider-source-proposal --retain-task once`（2 次成功调用）→
`review/apply-source-set-in-task`（trusted operator，1 次 apply，字节验证 passed）→
`preflight/provider-source-feedback`（1 次 tool-free 调用，`complete_loop` 无 action）。
同一 root TaskRun `task-propose` 只有 1 个 `task_run_started` 和 1 个 `task_run_succeeded`，3 个
Attempt 依次为 proposal `waiting_human`、apply `succeeded/verification=passed`、feedback
`succeeded/verification=not_run`；proposal/apply/feedback 三个 Loop 均 Completed。3 次成功模型调用
共输入 3156、输出 872、reasoning 460、上报 4028 Tokens，2 次 proposal 工具调用，feedback 无工具。
源文件 `src/greeting.rs` 只把 `"Hello"` 改为 `"Hi"`（`sha256:9d20e686...` →
`sha256:920009e5...`）。真实调用授权上限 6 次；此前 2 次使用错误既有 `big-model` 凭据/模型组
（Codex gpt 组，对该模型返回 MODEL_NOT_SUPPORTED）在 provider invocation 阶段失败，无成功模型调用；
即使计入也在 6 次内；第二个失败 runtime 已保留，第一个未保留。凭据值未进入命令、日志或结果，
证据扫描无凭据字符串。详见 [LIVE_SAME_ROOT_SOURCE_FEEDBACK_2026_12_28.md](LIVE_SAME_ROOT_SOURCE_FEEDBACK_2026_12_28.md)。

该 live 证据关闭的是“同 TaskRun 源码提案→apply→tool-free feedback 真实 LLM 路径”的单文件合成任务；
该次真实 LLM 运行本身未包含独立 same-root verify；随后离线独立复验已以上述 live 证据成功（见上节）。
仍不包含第二次源码提案、生产续跑、功能测试（`tests_run=false`）、真实人工审批、通用源码/Bash、Messages/Responses 原生工具/SSE、跨供应商 fallback、账单对账或完整 P1-P4/
Phase 1 验收。

## 2026-12-28 同 TaskRun 无工具模型反馈子 Attempt（同任务反馈切片 3）

新增 `ForegroundProviderRun::prepare_source_feedback`、`source_feedback_target`、
`BoundedSourceFeedbackProviderRun` 与 CLI `loop preflight-source-feedback` /
`loop provider-source-feedback`：只接受 retained root TaskRun 的闭合 apply result/`model_feedback`，
要求 root 唯一且 Running、proposal/apply 两个 Attempt 及 Completed apply Loop 匹配、当前工作区 root
与验证事件链一致；创建第三个 child Attempt 和唯一 feedback Loop，不写新的 `task_run_started`。
feedback prompt 只含闭合元数据与调用方 objective/observation，不含源码正文；工具列表为空，
适配器只接受一次 `complete_loop` 无 action。成功时 feedback Loop 完成、feedback Attempt 以
`succeeded`/verification `not_run` 与累计 evidence refs 收尾，root TaskRun 才写 `task_run_succeeded`
（verification `not_run`，累计 evidence 保留已验证 apply 的 verification event）；失败/取消/预算/token
门槛/action 或 provider 失败不会伪造任务成功，也不会重复模型调用。预检和执行授权摘要绑定 apply result
摘要、root/parent/apply/feedback Attempt、Loop、project/goal/task、workspace/workspace_ref、provider/model、
objective/observation 与 prompt hash；只看元数据、不检查源码、不提供工具。独立 same-root verify 见
后续切片 4；第二次源码提案、生产续跑与自动 resume 仍未实现；未调用付费模型。

硬化：root Loop 必须准确为 proposal + 确定性 apply 两个（均 Completed、start Attempt/project/goal/
task_run 匹配），apply Loop `source_apply` claim 必须绑定 root/proposal/apply/loop 与 proposal_source
身份，apply Attempt evidence 必须包含 apply verification event；`SourceFeedback` 复核
`verification_result` 身份字段，并兼容旧 apply 事件缺少 envelope `task_id`，但 verification task id
仍须绑定 retained root origin；reported token budget 必须与 config 精确一致且 `check_send` 拒绝
blocked/exhausted/settled；新增 `completion_matches` 要求最终 Attempt/TaskRun evidence 包含 apply
verification event；apply result 闭合校验 `verification_result` 与 proposal_source 字段。

验证（隔离 `/tmp`+tmpfs `/temp`）：`source_patch_apply_cli` 83 passed（同根 proposal -> apply ->
工具自由 feedback、三 Attempt、累计 evidence；错误身份/claim/verification/loop/审批/stale receipt 与
action/non-complete/provider/cancel 拒绝），`source_proposal_preflight_cli` 14 passed；二进制单元
测试含 loopback HTTP CLI preflight/provider 成功与授权/credential/action/provider/cancel/token 负例，
bin 206 passed；lib 483 passed/1 ignored（含 token budget match/mismatch/exhaustion helper tests 与
SourceFeedback synthetic identity tests）；changed targets 严格 Clippy、rustfmt、diff check 通过。
未调用付费模型。

安装验证：在提交 `daa9c1a` 上于隔离 `/tmp` + tmpfs `/temp` 执行
`bash scripts/verify_local_install.sh --committed`，退出码 0，最终输出
`local_install=passed`；从该提交 git archive 离线构建并安装二进制，覆盖初始化/防覆盖、模板与
relay profile 预检、禁用凭据失败、三协议回环与安装版证据查询。日志位于
`.steerbox/p44-install-verify.log`。该验证未调用真实模型，不覆盖 live same-root feedback。

## 2026-12-28 同 TaskRun 源码 apply 子 Attempt（同任务反馈切片 2）

新增 `review_scoped_in_task`、`apply_scoped_in_task` 与 CLI
`dev review-source-set-in-task` / `dev apply-source-set-in-task`：
只接受唯一 Running root TaskRun，要求当前 parent Attempt 为 WaitingHuman proposal Attempt；
apply 继承 origin Project/Goal/Task，创建下一个 child Attempt（`<root>:attempt:2` 或后续）及唯一
apply Loop，不写新 `task_run_started`。先持久追加 attempt/loop claim，再消费一次性审批；审批摘要
绑定 root/parent/child/apply loop/approval request/selector/source set/before-after/workspace root/
proposal source，apply 前后重验 proposal source 与 `workspace_ref`，并检查事件/审批/模型调用/工具调用/
checkpoint/side-effect/trace 标识未使用。错误 root/parent/selector/workspace、陈旧字节、已用审批、
已有 apply Loop/child Attempt 或部分前缀在写入与审批消费前拒绝。成功时验证事件归 child Attempt，
child Attempt 以 `succeeded`/verification `passed` 与 evidence refs 收尾，root TaskRun 保持
`Running` 且不写 `task_run_succeeded`，回执返回既有 apply result/`model_feedback` 与 same-root IDs。
既有新 run apply API/测试与默认行为保持不变。该切片本身不提供独立的 same-root verify API/CLI；
后续切片已实现工具自由模型反馈与只读独立 same-root verify，生产续跑入口仍延后。未发起付费模型调用，
不改 recovery `resume_authorized`。

验证（隔离 `/tmp`+tmpfs `/temp`）：`source_patch_apply_cli` 83 passed（含 retained proposal ->
review in task -> apply in task、错误身份/selector/workspace/陈旧字节、错误/重复审批、已有 child
Attempt 前缀拒绝）；lib 481 passed/1 ignored、bin 200 passed；changed targets 严格 Clippy、
rustfmt、diff check 通过。仍不关闭同一 TaskRun 模型反馈闭环、生产续跑、通用源码/Bash、live 跨供应商、
P5 恢复或完整 P1–P4/Phase 1。

## 2026-12-28 源码提案 held TaskRun 交接基础（P1-P4 同任务反馈前置）

新增 opt-in `--retain-task once`（`preflight-source-proposal` / `provider-source-proposal`）：
授权摘要绑定保留策略、预留继续预算和 canonical/dev/inode `workspace_ref`，预检暴露这些值；
成功提案后 proposal Loop 终态、当前 Attempt 以 `waiting_human`/verification `not_run` 收尾，
root TaskRun 保持 `Running`，不写 `task_run_succeeded`/`task_run_waiting`。执行输出从重建
StateStore 读取 TaskRun/Attempt 状态，默认模式仍结束 TaskRun/Attempt。

StateStore 的 sequential-loop lineage 现支持一个 Running TaskRun 依次拥有多个 LoopRun：
同一时刻最多一个非终态 Loop；前序 Loop 全部终态；当前 Attempt 已终态或已有新 child Attempt；
显式 loop 事件 Attempt 必须为当前 Attempt（TaskRun 已启动时）；Loop 的 Project/Goal/Portfolio
必须匹配 TaskRun origin（P13 专用修复发布循环按合同保留独立 Goal，受其他 scope/保留规则约束）；
单 Loop 兼容与 P13 保留 loop 绑定冲突检查保留。StateStore 合同已同步更新。

该切片是 same-TaskRun 源码反馈的基础；后续切片已实现同一 held TaskRun 下的 apply 子 Attempt，
独立 same-root verify、模型反馈调用或生产续跑入口仍未实现。该基础切片本身不消费审批、不写源码、
不自动审批，不改变 recovery `resume_authorized`；默认行为不变。

验证（隔离 `/tmp`+tmpfs `/temp`）：`task_run_state` 41 passed、`state_store` 17、
`readonly_provider_loop` 46、`source_proposal_preflight_cli` 14、`source_patch_apply_cli` 79、
`recovery_report_cli` 70、lib 481 passed/1 ignored、bin 200 passed；changed targets 严格
Clippy、rustfmt、diff check 通过。未发起付费模型调用。仍不关闭同一 TaskRun apply/feedback、
通用源码/Bash、live 跨供应商、P5 恢复或完整 P1–P4/Phase 1。

## 2026-12-28 最终交叉回归与剩余门禁

本轮不新增生产功能，补齐最近 P6 失效链路的交叉回归：

- `MemoryStore::revoke_project_memory_source` 在已有匹配 `verification_revoked` 时返回 Replay，
  把撤销事件本身作为源时拒绝；失败前后 `approvals.jsonl`、`memory.jsonl` 与事件日志字节不变。
- `MemoryStore::revoke_project_memory_source("project-a", "build", ...)` 追加的
  `memory_source_revoked` 被既有 Wiki query 消费，隐藏已发布页面并写入
  `wiki_page_staled`（`reason=source_revoked`）。
- 这些回归验证 memory/wiki 两个消费端对同一来源撤销事件的实际闭环，不新增自动来源检测、
  受信发布存储、默认 wiki-first、revalidation、版本替代或 P1–P4 live 能力。

验证（隔离 `/temp`）：`memory_store` 50 passed、`wiki_contracts` 30 passed、lib 481 passed/
1 ignored、bin 199 passed；lib/bin 与 `memory_store`/`wiki_contracts` 目标严格 Clippy、rustfmt、
diff check 通过。未发起付费模型调用。

Phase 1 仍未完成，当前剩余主要门禁至少包括：P1–P4 的真实跨供应商 live fallback/账单、
同一 TaskRun 源码反馈、通用源码/Bash/文件写入、Messages/Responses 原生工具与 SSE、远程安装/
常驻/streaming；P5 的 controller resume、跨进程预算与恢复（独立 `plan_invalidated` 已由 2026-12-29
切片补齐）；P6 的
`compared`/基线/差值、`local_recipe` 效果评估、新版本替代/再验证、来源变化自动检测、受信 Wiki
发布存储与 revision/默认 wiki-first/低风险发布、promotion materialization 和 WorkingMemory
持续闭环。不能将本记录解释为完整 Phase 1 或 P1–P4 联合验收通过。

## 2026-12-28 项目 Wiki 页面显式撤销生产者（P6）

新增 host-only `wiki::revoke_project_wiki_page(publication, log, as_of)`：可信宿主提供完整
项目 `WikiPublication`，实现要求 `lifecycle_state=Published` 并校验 page/revision/packs、
project scope 和 `as_of >= updated_at`；
使用与 writer 锁定文件身份绑定的有界日志读取，追加 metadata-only `wiki_page_revoked`
（project 绑定、`aggregate_type=wiki_page`、`aggregate_id` 为页面 ID、仅 page/revision/
object_version/reason 摘要）。同一项目/页面的重复撤销返回既有序列、事件数不变；调用不需要
审批、不修改发布文件、不发布 revision、不提供默认 wiki-first 或自动 revalidation。既有 query
在下一次读取时把该页视为 `page_revoked` 并记录 stale 审计，历史证据保留。
该切片不关闭受信 Wiki 发布目录/快照、revision 生成/发布、默认 wiki-first、低风险自动发布、
memory/wiki promotion 或完整 P6；仍不实现权威发布存储与自动重建。

测试：`wiki_contracts` 29 passed（新增 page 撤销回归：字段、重复重放、query 隐藏与
`page_revoked` stale 原因、更新前/非法页面拒绝且无事件、仅 Published 页面可撤销、
同页 ID 跨项目事件 ID 隔离）。lib 481 passed/1 ignored、bin 199
passed；lib/bin 与 `wiki_contracts` 目标严格 Clippy、rustfmt、diff check 通过。未发起付费
模型调用。

## 2026-12-28 项目来源撤销生产者（P6）

新增 host-only `MemoryStore::revoke_project_memory_source(project_id, source_event_id, log,
as_of)`。它读取有界项目事件日志，要求源事件存在且唯一、属于同一项目、不是撤销事件且
`as_of` 不早于源时间；已有匹配的 `verification_revoked`/`memory_source_revoked` 或重复调用
返回 Replay。成功后追加 metadata-only `memory_source_revoked`，绑定项目、`aggregate_type=
memory_source`、`aggregate_id`/`source_event_id`/`causation_id` 为源事件，不消费审批、不改写
记忆或 wiki 候选/发布文件，不授予权限。既有 memory 与 wiki 消费端会在下一次读取时把引用该
源的证据视为 `source_revoked`：隐藏活动记忆或使 wiki 命中失效，但历史接受记录仍可重建。
这是显式宿主撤销生产者；不检测来源内容变化、不自动触发 revalidation，也不替代新版本发布。

测试：`memory_store` 49 passed（新增源撤销回归覆盖缺失/跨项目/过早/重复拒绝、事件字段与
无原文泄露、活动检索隐藏、历史重建保留）。lib 481 passed/1 ignored、bin 199 passed；
lib/bin 与 `memory_store` 目标严格 Clippy、rustfmt、diff check 通过。未发起付费模型调用。
该切片不关闭 `compared`/完整 memory effect、local_recipe 采用、版本替代/再验证、来源变化
自动检测、Wiki/recipe 或完整 P6。

## 2026-12-28 项目记忆观测效果生产者（P6）

新增 host-only `ReadOnlyLoopController::freeze_project_memory_metric_spec` 与
`record_project_memory_effect`。冻结规约追加文档化新事件
`memory_effect_metric_spec_frozen`（sha256 digest、`unit=count`、方向、阈值、
`latest_adoption` 相对窗口、封闭 outcome 事件 allowlist、最小观测数）；同一项目
`(metric_spec_id, version)` 不可变，同内容重放、异内容/跨运行冲突拒绝，`metric_spec_ref` 为
`<id>@v<version>`，且必须先于参与的每个 `memory_adopted`。评估重新校验采用事件的检索链、
consumer 与 adopt policy allow，要求采用/规约/outcome/评估同一完整运行身份；按最新采用时间
与窗口重算完整 outcome 集合，`outcome_event_refs` 必须精确匹配，缺失、窗口未闭合或观测不足
记 `inconclusive`，完整证据产出 `observed`、`observed_value` 与 favorable/neutral/harmful。
`attribution_scope` 由采用数量派生；幂等键绑定运行身份、采用集合、规约与 baseline，同键异
载荷或同 `evaluation_id` 异键拒绝。非空 `baseline_ref`/`compared` 以固定 unsupported 错误
拒绝。不新增模型工具、不注入 prompt、不写记忆、不授予权限，也不追加检索/采用/策略事件。

该切片**只关闭观测子集**：不支持 `compared`/基线/差值、任意单位或调用方指标值、allowlist 外
事件、跨运行/attempt 评估、`local_recipe`、新版本替代/再验证、来源变化自动检测/再验证、Wiki/recipe
或完整 P6；观测数仅由封闭 allowlist 中已提交事件计数得出。`as_of` 是可信宿主提供的业务时间，
API 不读取真实墙钟；宿主必须在窗口实际闭合后调用。提前产生的 `window_not_closed`（或其他
结果）会永久占用该幂等键，后续重评需发布新的规约版本。同一项目内相同 `evaluation_id` 即使
出现在另一个 loop/task_run/attempt 也拒绝。

测试：`memory_store` 48 passed（新增 8 项，覆盖规约冻结/重放/digest/版本冲突、三类归因、
窗口/证据不足、窗口边界与运行身份、baseline 与幂等冲突、组归因与无记忆/检索副作用、
规约时序与无效证据、篡改 digest，以及跨运行相同 evaluation_id 拒绝）。lib 481 passed/
1 ignored、bin 199 passed；lib/bin 与 `memory_store` 目标严格 Clippy、rustfmt、diff check
通过。未发起付费模型调用。

## 2026-12-28 受限 Markdown 的显式供应商失败 fallback（P1-P4；包 2/3/5 切片）

`loop provider-markdown` 与离线 `loop preflight-markdown` 现接受唯一的
`--fallback-model <id>`。仅当主模型在解析出 action/decision 之前因可重试 provider 调用错误
（429/超时/传输/上游等）失败时，才在同一 TaskRun 内创建一个带 parent 的 Fallback Attempt；
备用模型使用已冻结的 route/prompt/provider 绑定，共享 step/tool/model-call 与已报告 token
预算，保留主失败记录并写入 `model_route_fallback`，仍至多完成一次授权 Markdown 写入及同文件
验证。两个调用共享 120 秒期限；备用失败后不再请求第三个模型。已解析响应/action、action
被拒绝、写入后验证失败、无 action、请求人工输入、pending cancel/pause，以及主失败用量未知的
已报告 token 预算门禁，均不会启动 fallback。

实现复用既有 resolved fallback/observation 路径并提取 action-capable routed fallback 辅助
（primary 与 fallback 都使用同一 `WorkspaceEditActionRuntime`、PolicyGate、审批与路径检查）。
CLI/preflight 拒绝重复、空、同于主模型的备用 ID，以及与 feedback、draft correction、repair
的组合；普通单文件编辑、`--append-only once`、快照、stdin 命令和既有工作区/审批检查按原合同
执行。**原文披露边界**：同时提供 `--authorize-source-sha256` 时，该授权覆盖本次显式选择的
主模型和备用模型；实现与回归已验证备用请求可收到已授权原文，操作者必须先核对两个端点。
未新增事件类型，只复用失败记录、`model_route_fallback` 和既有预算/Attempt 审计。

验证（独立隔离 `/temp`）：`provider_markdown_runner` 66、`provider_markdown_cli` 26、
`provider_markdown_gates` 15、`provider_fallback_run` 7、`provider_fallback_cli` 6、
`model_call_controller_audit` 139、lib 481 passed/1 ignored、bin 199 passed；lib/bin 与
changed test targets 严格 Clippy、rustfmt、diff check 通过。新增回归覆盖成功跨协议
Chat→Anthropic 与 Messages→Responses、主失败、备用失败仅两次发送、非重试错误、已解析
action 拒绝、写入后验证失败、request_human、pending cancel/pause、已报告 token 门禁、
append fallback、source 披露、构造顺序互斥、CLI 执行接线和无副作用预检。该切片不含真实付费
provider、实际账单或 live 跨供应商验收；仍不关闭同一 TaskRun 源码反馈、通用源码/Bash、
Messages/Responses 原生工具/SSE、跨进程预算/恢复或完整 P1-P4/Phase 1。

## 2026-12-28 项目记忆采用审计生产者（P6）

`ReadOnlyLoopController::record_project_memory_adoption` 实现了 `memory_adopted` 的
`model_input` 生产端（另加 host-only `adopt_project_memory` 工具，不在模型 baseline）。它要求
同一 loop/task/attempt 的 `memory_retrieval_requested → filtered(hit) → used` 完整链及其检索
policy allow；`consumer_event_ref` 必须指向之后已提交的 `model_call_started` 请求记录；通过
新的 `adopt_project_memory` PolicyGate allow，按当前环境重核 active record 的 ID、版本、内容
摘要和时效后，才追加 metadata-only `memory_adopted` 事件。事件包含 adoption/retrieval/
memory/object_version/content_digest/policy_decision_ref/consumer_event_ref/consumer_kind，
绑定项目、goal、task_run、loop 与当前 attempt，并复制 consumer 的 step（若存在）。幂等键
绑定运行身份、consumer 与记忆版本：同键同内容重放返回既有序列；同键不同 adoption_id 或其它
证据、同 adoption_id 不同键、缺少/错序/错作用域 consumer、缺失检索、未激活/已失效记忆、
policy 拒绝均 fail-closed；当时 `local_recipe` 以固定 unsupported-consumer 拒绝（2026-12-29 已扩展为
基线只读 `local_recipe` 采用，见顶部）。该 API 记录宿主声明，不证明模型实际使用、不注入 prompt、不授予
权限，也不产生效果事件；当时尚未关闭 `memory_effect_evaluated`、`local_recipe`、新版本替代或完整 P6。

测试：`memory_store` 40 passed；lib 481 passed/1 ignored、bin 194 passed；lib/bin 与
`memory_store` 目标严格 Clippy、改动文件 rustfmt 与 diff check 通过。未发起新的付费调用，
累计仍为 11 次授权/9 次使用/2 次未用。

## 2026-12-28 项目记忆显式失效生产者（P6）

`MemoryStore` 现提供 host-only `revoke_project_memory` / `expire_project_memory`：输入原始
goal、项目事件日志、审批路径与可信 UTC `as_of`，先按锁定快照重建接受历史并校验 activation
事件，要求记录当前已激活且未被撤销/过期/替代，`as_of` 不早于发布和 activation；expire 还要求
存在 `expires_at` 且 `as_of >= expires_at`；revoke 拒绝在 `as_of` 已到达 `expires_at` 的记录
（stale 不阻止显式撤销）。成功时追加既有 `memory_revoked` / `memory_expired` 事件，payload 仅
为 `{memory_id, object_version:1}`，绑定项目、causation 指向 activation，`occurred_at` 取可信
`as_of`、`recorded_at` 为实际写入时间，且不消费审批或写候选正文；重复/已失效/未激活、错误项目、
越早时间及读取均可区分且不留下事件前缀。
显式读取仍不自动追加失效事件；显式失效后检索立即不再返回该记忆，但接受历史仍可由
`reconstruct_project_memory` 回放。该切片补上失效生产者；未实现记忆采用/使用效果、新版本再验证/
替代、来源变化自动失效、memory promotion 完整 materialization、Wiki/recipe 或完整 P6。

测试：`memory_store` 37 passed；lib 481 passed/1 ignored、bin 194 passed；lib/bin 与
`memory_store` 目标严格 Clippy、改动文件 rustfmt 与 diff check 通过。未发起新的付费调用，
累计授权/使用/未用仍为 11/9/2。

## 2026-12-28 正式 goal revision object version 单调性校验（P5）

StateStore 重放现按 TaskRun 记录已被接受的正式 `goal_revision_created` 的
`goal_object_version` 和 `plan_object_version`：首条正式修订要求两者均大于 1；后续正式修订
要求两者均严格大于上一条正式修订。不要求两条正式事件之间连续 +1，因为中间计划阶段推进可以
增加 plan object version，精确阶段序列仍由 `plan_revision_projection` 校验；不跨 TaskRun
共享版本历史，不改变事件 payload 或公开事件，旧日志无正式事件时不推断或回填。该切片在合同
要求的对象版本单调性校验上补齐正式事件历史，不包含 `plan_invalidated`、controller resume、
跨进程恢复或完整 P5。

测试：`state_store` 17 passed（新增首条 1、非递增拒绝、版本跳跃接受和跨 TaskRun 隔离）；
`task_run_state` 36、`plan_revision_projection` 9、`recovery_input` 60、lib 481 passed/
1 ignored、bin 194 passed；lib/bin 与改动测试目标严格 Clippy、rustfmt、diff check 通过。

## 2026-12-28 f74d6fb 安装脚本复验

在隔离 `/tmp` 与 `/temp` 的 mount namespace 中运行 `bash scripts/verify_local_install.sh --committed`，
安装源 `install_source=committed sha=f74d6fbc38c06e4dc1d6a067abd7b799d572be2b`（该提交当时为 HEAD），退出码 0，最终
`local_install=passed`。脚本从该提交的 git archive 离线构建并安装二进制，未使用真实外部模型或真实
凭据；控制台记录包含 `installed_draft_delivery=passed`、`installed_inflight_cancel=passed`、
`installed_post_write_failure=passed`、三协议 `installed_append_success`/
`installed_append_failure`、`installed_partial_refusal_redaction=passed` 以及
`credentials_disabled=failed recorded_failures=1 workspace=unchanged`。该次只使用 `--committed`，
未启用需要额外授权的 `--authorize-build once --authorize-tests once` 校准分支；不验证远程安装、
真实收费 provider 或 P13 真实构建/测试校准。日志位于 `.steerbox/p33-install-verify.log`。

## 2026-12-28 Messages 受限纯观察 live 复验（新授权上限 2 次，使用 1 次）

使用干净构建的 `2e0ec838dd3d57128a22d0c026e19742f083ee6e` release 二进制
（`sha256:617bb025...`），以上一轮相同的第三方中转、模型 `deepseek-v4.1-flash-1017`、
显式 `anthropic-messages` 协议与根端点完成一次纯观察调用（含在途 cancel）。配置校验、
初始化、凭据检查与 preflight 均通过；模型调用完成且 `finish_reason=end_turn`，无失败记录，
输入 306 / 输出 93 / 延迟 3682ms；该成功记录未写入 reasoning 与 reported total；cancel
在安全边界应用，产生 `loop_cancelled` / `task_run_cancelled`，无 `loop_completed` /
`task_run_succeeded`。运行因取消退出 1，探针 `success=true`、`credential_ok=true`。

上一轮 clean HEAD `79f287b` 在同一配置/模型/端点以 `UnsafeTermination` 安全失败；本次复验
在该失败后接受了 Anthropic reasoning block 并返回 `end_turn`。由于旧失败响应未保留
`stop_reason` 或 content-block 类型，具体因果仍属推断，不能当作旧响应的直接观测。该结果关闭
**此配置的 Messages 受限纯观察 live**；不关闭 Messages 原生工具/SSE/续接、真实跨供应商
fallback、实际账单、通用源码/Bash 或同一 TaskRun/Attempt 源码反馈。

本轮新授权上限为 2 次（仅首次失败且离线可修复时允许第二次复验）；首次即成功，实际使用 1 次，
条件第二次未触发且不可用于其它任务。会话累计授权上限变为 11 次、使用 9 次、未用 2 次（其中
源码提案批次 1 次、本次未触发条件复验 1 次，均不可挪用）；之后未再调用收费模型。完整记录见
[LIVE_MESSAGES_RETEST_2026_12_28.md](LIVE_MESSAGES_RETEST_2026_12_28.md)，证据位于
`.steerbox/p32-live-messages-2e0ec83/evidence-messages/`。

## 2026-12-28 Anthropic 拒绝诊断与 reasoning block 支持（离线）

基于上一轮 Messages 到达 provider 后以 `UnsafeTermination` 安全拒绝的事实，离线增强
Anthropic adapter：`thinking` / `redacted_thinking` block 可与且仅可与一个 text decision block
共存；`tool_use`、未知 block、重复 text block 和未批准的 stop/termination 仍拒绝。Anthropic
生成被拒绝时，`ResolvedCallEvidence` / `ModelCallFailureRecord` 现在保留安全的 `finish_reason`
分类（静态已知值白名单、未知值折叠为 `other`），不保存 provider 正文，便于下一次获准 Messages
调用区分 stop reason 与内容 block 结构；该字段此前在该拒绝路径为 null。新增 regression 覆盖
reasoning block 成功、重复 text、tool block 拒绝，以及 resolved 拒绝保留 `finish_reason`。
共用静态 `safe_finish_reason` 分类已同时用于 resolved 响应的拒绝证据与 Anthropic wire
拒绝路径。验证（隔离 `/temp`）：`anthropic_adapter` 18 passed、`resolved_provider_model_adapter`
18 passed、`model_call_controller_audit` 139 passed；lib 481 passed/1 ignored、bin 194 passed；
lib/bin 与改动测试目标的严格 Clippy、改动 Rust 源文件和测试文件 rustfmt 与 diff check 通过。
该离线切片当时未发起新的付费调用（当时累计 9 次授权/8 次使用/1 次未用），当时 Messages live
仍未验收；后续独立复验见上节并已成功。

## 2026-12-28 clean HEAD 在途取消与 Responses/Messages live 探测（3 次授权已用）

在干净构建的 `79f287b37946f268ed4a5c9ea86c620955a6b494` release 二进制
（`sha256:59da0f0f...`）上完成新一轮最多 3 次付费调用授权，3 次全部使用；本轮前
累计为 6 次授权/5 次使用/1 次未用（未用 1 次仅限源码提案批次），本轮后累计 9 次授权/8 次
使用/1 次未用。同一二进制在隔离 `/temp` 完成 `config validate`、`init`、`config validate`
和 `status` 离线安装检查。三次调用均未启用重试、fallback、反馈或工作区写入，凭据仅经子进程
环境传入，全部证据 `credential_ok=true`。

- **clean HEAD 在途取消（已关闭）**：Chat profile 一次纯观察调用，观察者在
  `model_call_started` 后、`model_completed_present_at_send=false` 时经 stdin 发送
  cancel；命令 `status=applied`，随后出现 `loop_cancelled` 和 `task_run_cancelled`，无
  `loop_completed`/`task_run_succeeded`；模型调用成功（输入 307/输出 103/reasoning 80/
  上报 410）。该结论仍是安全边界应用，不声称中断在途 HTTP。
- **Responses 协议（受限纯观察 live 成功）**：显式 `openai-responses`、端点
  `https://big-model.smart-agi.com/v1`，一次纯观察调用成功完成决策解析（输入 306/
  输出 116/reasoning 94/上报 422），无失败或 Chat 降级，cancel 同样应用。只证明纯观察
  受限路径，不覆盖原生工具、SSE、续接或 Markdown。
- **Messages 协议（仍未通过）**：显式 `anthropic-messages`、端点
  `https://big-model.smart-agi.com`，调用到达 provider 并见 306/74 Tokens，但适配器在
  终止/内容结构检查中以 `UnsafeTermination` 安全失败（
  `failure_stage=provider_response`、`failure_class=response_unmappable`，
  stderr `provider termination cannot authorize a decision`）；raw response、stop_reason
  和 content-block 类型未落盘。cancel 命令为 `classified`，未应用；loop/TaskRun 失败。
  当时 Messages live 验收仍开放；后续独立复验见上节并已成功，不能据当时失败放宽终止检查。

完整命令、时间线、事件序号、token 和证据路径见
[LIVE_CANCEL_AND_PROTOCOL_REVALIDATION_2026_12_28.md](LIVE_CANCEL_AND_PROTOCOL_REVALIDATION_2026_12_28.md)；
本轮未核对真实账单，仍不关闭真实跨供应商 fallback、实际账单、通用源码/Bash、同一
TaskRun/Attempt 源码反馈或完整 Phase 1。三条协议探测中的 clean HEAD 取消已由本节关闭，
Responses 仅完成受限纯观察，Messages 仍开放。

## 2026-12-28 P13 只读终态前缀分类

`inspect-empty-sum-recheck` 报告在既有 `empty-sum-v1:repair-verification:1` 中新增只读
`terminal_prefix`：仅按固定 ID、预期事件类型、task 身份和连续序号识别
`none` / `evidence_only` / `evidence_and_attempt` / `closed`；跳序、重复、类型或身份不符
均不返回正向报告。`task_closed=false` 保持“只读命令未执行收尾”的含义；`closed` 表示三条终态
事件已存在，但不授予重试、恢复或再次收尾权限。新增单元测试覆盖四种前缀、缺口、重复和错误
类型；未修改终态生产者、审批或状态机。该检查也支持读取已经关闭的修复：只读重建历史 Running
视图以核对发布/回读，但绝不提交或重置状态，并对已关闭任务报告 `terminal_prefix="closed"`。
忽略的联合用例 `offline_repair_through_recheck_test_once` 在本地单调 UTC 投影下通过一次（宿主
时钟存在回退），运行后核对 `terminal_prefix="closed"`、`task_closed=false` 且事件文件不变。
验证（隔离 `/temp`）：lib 481 passed/1 ignored、bin 194、`empty_sum_reproduce_cli` 29 passed/
4 ignored；严格 Clippy 与改动文件 rustfmt 通过。该切片改善崩溃/中断前缀的人工对账可见性，
不改变 P13 真实模型修复、live provider 或完整 Phase 1 验收状态。

## 2026-12-28 源码反馈历史绑定当前工作区

源码提案预检的 `--require-verification-history once` 现在要求历史链中的 `workspace_root_hash` 等于
当前请求工作区按 canonical/dev/inode 计算的 root；同一路径和文件摘要但来自不同工作区的反馈历史
会被固定拒绝。新增 `SourceFeedback::matches_history_in_workspace`，保留原只读 `matches_history`
接口；预检入口改用工作区绑定版本。`source_proposal_preflight_cli` 12 项通过，新增不同工作区同摘要
拒绝回归。该检查不重读源码字节、不验证审批、不构造 controller，也不改变同一 TaskRun/Attempt 闭环
缺口。

## 2026-12-28 失败工具 recipe candidate 只读 CLI

新增顶层只读命令：
`steerbox execution recipe-candidate <config.json> <goal_id> <task_id> <loop_run_id> <task_run_id> <source_event_id>`。
项目 ID 取配置的 `project_ref`，调用现有 `recipe_candidate::project_recipe_candidate`，输出
metadata-only 的低置信度 `pending_review` candidate JSON；不包含工具参数、stdout/stderr、错误正文
或源码。命令不写事件、状态或配置，不注册/执行/晋升 recipe，不授予任何授权；查询错误使用固定
`RecipeCandidateError` 文案，参数/配置错误使用 CLI 固定文案，多余参数、空/非法 scope、缺失
source event 和配置错误均 fail-closed。配置读取采用有界入口。
测试覆盖成功查询、metadata-only 字段、事件文件不变、目录不新增文件、无路径/原文泄露、缺失事件、
scope 不匹配与多余参数。验证：`recipe_candidate` 25 项通过（新增 2 项 CLI 回归）；该切片不建立
verified local recipe、registry、版本/回滚或 promotion。

## 2026-12-28 源码提案预检可选凭据可用性检查

`preflight-source-proposal` 新增 opt-in `--check-credential once`：在 profile、endpoint 和
`env:NAME` 引用形态校验之后，使用现有 `EnvironmentCredentialResolver` 只读取本机环境变量并
确认该引用可用；成功时预检输出 `credentials_checked=true`。不构造 transport、不联网、不验证
远端凭据真实性或余额（仅检查 env 引用和本地值可用性，空值/控制字符仍被拒绝），flag 不进入 `authorization_sha256`，默认预检仍为 `credentials_checked=false`；
`provider-source-proposal` 运行入口拒绝该 flag。缺失/不合规环境变量返回固定
`steerbox: source proposal credential unavailable`，不回显变量名或值；非法值、重复 flag 和非
预检使用固定拒绝。测试覆盖无 flag 原行为、缺少环境变量、存在环境变量、授权摘要不变、非法/
重复 flag、运行入口拒绝、无网络连接、无文件修改和凭据正文未出现在输出。验证：
`source_proposal_preflight_cli` 12 项、`provider_readonly_cli` 17 项、`source_proposal_cli` 5 项通过。
该检查只是本地可用性预检，不是凭据真实性、余额、transport、history 或完整 P1-P4 验收。

## 2026-12-28 修订 evidence 边界与计划预算对账

观察型 controller 在正式 `goal_revision_created` 后立即追加既有 `task_run_evidence` 边界，使用
refs-count 事件 ID，内部计划事件/正式事实/evidence 三次追加分别落盘；成功时 TaskRun
object_version 增加两次，下一次 observation 边界不重复。evidence 追加失败不提交
goal/plan/budget/heartbeat/object_version 并阻断已报告 token 预算，恢复输入对内部+正式前缀
报告 InconsistentState。RecoveryInput 另新增只读对账：存在 plan 元数据时要求
`goal_revisions_used <= max_goal_revisions`，且 goal revision 与 plan revision 均等于
`goal_revisions_used + 1`；没有 plan 的旧记录保持兼容，且该检查不依赖 StateStore TaskRun
投影，也不改变 `resume_authorized`；不满足时会落入 `InconsistentState`。

验证（隔离可写 `/temp` + `TMPDIR=/temp`）：`cargo test --lib -- --test-threads=1`
**480 passed / 1 ignored**；`recovery_input` 60、`loop_controller` 72、
`model_call_controller_audit` 139、`plan_revision_projection` 9、`state_store` 15、
`working_memory` 8 通过；改动 Rust 文件 rustfmt 与严格 Clippy 通过。仍未实现
当时仍缺 `plan_invalidated`、controller resume、跨进程恢复或 object version 单调性历史校验；
后续已补充正式 goal revision object version 单调性，见顶部；全量 `cargo test` 的既有 P13
时钟相关失败未被本切片修正，完整 P5 仍未通过。

## 2026-12-28 真实中转 Markdown 与在途取消复验（3 次授权已用）

用户明确授权最多 3 次真实模型调用用于 Markdown/在途取消复验；该批 3 次已全部使用。后续追加
源码提案授权见下节（该批另用 2 次，剩余 1 次未用）。构建所用源码提交
`218beec8ca8265020af05e93285e461f00438d14` 的归档干净 release 二进制
`sha256:97bbb460521a1a1daab668c9979db8f4d5eaa9134ae1543c9e6956dccc74f97e` 在第三方
Chat 中转上完成一次新的受控 Markdown append：退出 0、`decision=CompleteLoop
loop_status=Completed`、验证通过（序号 15），模型用量输入 647/输出 313/reasoning 115/
上报合计 960，无失败或缺口。工作区 `README.md` 仅追加 `## Phase 1 Acceptance`，哈希与
`execution verify-markdown` 证据保存在 `.steerbox/p14-live-20261228-current/evidence-markdown-clean/`。

另外两次调用使用同一源码提交 `218beec` 加未提交 `approval_clock` 增量的工作树构建：一次 Markdown
append 成功（输入 643/输出 303/reasoning 158/上报 946），一次纯观察在 `model_call_started`
后约 2ms 通过 stdin 提交 `cancel`，模型响应返回后安全边界应用，`loop_cancelled` 与
`task_run_cancelled` 均为真、未完成 loop/task，模型用量输入 307/输出 95/reasoning 67/上报 402，
无失败记录。该取消不中断在途 HTTP 请求。影响 release 构建的源码差异仅为已有未提交
`approval_clock` 加法；干净 build 的 Markdown 复验见上，取消结果仍为补充证据。完整记录见
[LIVE_P14_REVALIDATION_2026_12_28.md](LIVE_P14_REVALIDATION_2026_12_28.md)。

该结果推进 P1-P4 的实际安装/中转/受控写入与在途命令证据；后续 clean HEAD 记录已关闭
干净 HEAD 二进制在途取消，并完成 Responses 受限纯观察 live，但 Messages 仍仅在 provider
侧可达后被适配器安全拒绝，真实跨供应商 fallback、实际账单、通用源码/Bash 开发任务或同一
TaskRun/Attempt 源码闭环仍未关闭。

## 2026-12-28 真实源码提案与隔离 apply/verify（追加授权 3 次，用 2 次）

用户追加授权最多 3 次真实模型调用，用于一次干净 HEAD 的受控源码提案运行；实际使用 2 次，剩余
1 次未使用，未再发起其他模型运行。构建所用源码提交 `5f9f196fe280cfca66afd9edf3487878c18fd207`
的干净 release 二进制 `sha256:124fa9361c72065912a5d510f2a30d0ab3170541e59925835572d01a6f428f23`
在第三方 Chat 中转（`deepseek-v4.1-flash-1017`）上完成 `provider-source-proposal`：预检
`max_calls=3`、`source_files=1`，模型先读取授权源码再提出将合成 `src/greeting.rs` 的 `"Hello"`
改为 `"Hi"` 的唯一补丁。两次模型调用均成功（无失败；输入 2591/输出 493/reasoning 178/上报合计
3084），输出 `status=proposed`、`iterations=2`、`written=false`、`tests_run=false`，决策摘要
为 `sha256:6cbe0c2a138badf4a641f7a7f5cae141b888184d9ba1de301259e61a86b5ca38`（469 字节）；
提案前后工作区未变。随后由代理作为隔离合成工作区的可信 operator 离线审查并批准该补丁，独立
loop/task 的 `apply-source-set` 返回 `status=applied`、`source_binding=verified_model_proposal`、
`verification_result.status=passed`，源文件哈希 `sha256:9d20…` 变为 `sha256:9200…` 且仅一行
变化；带完整 source manifest 的 `verify-source` 返回 `verified`、`bytes_verified=true`、
`tests_run=false`、验证序号 41；后续 `--after-verification --require-verification-history once`
预检返回 `history_checked=true`。这证明了真实模型源码提案、隔离审查/apply/字节验证及反馈
provenance 链，但不证明同一 TaskRun/Attempt 反馈闭环、功能测试、通用源码/Bash Agent、
Responses/Messages live、真实 fallback 或实际账单。完整记录见
[LIVE_SOURCE_PROPOSAL_2026_12_28.md](LIVE_SOURCE_PROPOSAL_2026_12_28.md)。

## 2026-12-28 只读统一状态快照

新增公开模块 `runtime_status` 和顶层命令 `steerbox status <config.json> [--loop <loop_run_id>]`。
输出 schema_version=1，聚合 loops（ExecutionQuery）、可选 task（StateStore）、可选 plan（严格
计划投影）、活动命令和有效审批，全部为 metadata-only。`--loop` 同时过滤 loops、commands 和
approvals；未知 loop、事件项目身份缺失/不匹配、非法计划、缺失/损坏事件、损坏命令或审批均
固定报错且不修复；commands/approvals 缺失为空且不创建；事件日志缺失报错，空事件文件只得到
空 loops（commands/approvals 仍独立读取）。
有效审批按本地 wall-clock 判断（Pending 需 resolved_at=None 且 created<=captured<expires；
Approved 需 resolved_at 存在且 created<=resolved<=captured<expires）。输出不含 command
payload/actor_ref、approval summary/capability、路径或凭据；错误 Display 固定分类，不显示原始
账本诊断。查询不写事件/状态/命令/审批、不消费审批、不授权取消或恢复；它是顺序读取的
detached 非原子快照，不证明进程存活，也不替代常驻控制面。各来源语义、字段、排序和非原子
边界见 [RUNTIME_STATUS.md](RUNTIME_STATUS.md)。

验证：`cargo test --test runtime_status` 15 项、`cargo test --lib runtime_status` 1 项通过
（隔离可写 `/temp` 与 `TMPDIR=/temp`）；同一隔离环境 `cargo test --lib -- --test-threads=1` 为
479 passed / 1 ignored；`cargo fmt --check` 与严格 Clippy 通过。

## 2026-12-28 正式 goal_revision_created 事件与 StateStore 重放

新增正式 task_run 修订事实 `goal_revision_created`，作为 goal/plan 修订预算的重放依据；内部
`goal_revised_and_plan_replaced` 与 `plan_execution_*` 继续只是计划读模型，StateStore 不从它们
推断修订次数。正式事件只由写有 task_run_started 的非 repair observation controller 生成；
controller 新增 `repair_observation` 标记，由 `start_observation` 按 `repair.is_some()` 设置。
payload 闭合为 `schema_version`、`goal_revision`、`parent_goal_revision`、`goal_object_version`、
`plan_id`、`plan_revision`、`parent_plan_revision`、`plan_object_version`；信封绑定
project/goal/task/task_run/attempt/loop，`redaction_class=metadata_only`，`causation_id` 引用内部
`goal_revised_and_plan_replaced` 事件的 stored event_id。当前按内部事件、正式事实和
`task_run_evidence` 三次追加；正式事件或 evidence 追加失败时 controller 不提交
goal/plan/budget/heartbeat/object_version，但可能保留内部事件/正式事件前缀，恢复输入对这些
前缀报告 `InconsistentState` 且不授权 resume；正式事实和 evidence 各增加一次 object_version。

StateStore 将该事件纳入 task_run 生命周期：要求当前 Running Attempt、非空 loop、metadata_only
和可命中的 causation；校验 goal parent 链（首次 2/parent=1，之后严格 +1）、plan parent 链（首次
2/parent=1，之后 +1 且 plan_id 不变）、payload schema/字段/数值；并核对内部
`goal_revised_and_plan_replaced` 的 task_run/loop/attempt、更早 sequence、aggregate/type/schema
及所有对应 payload 字段。成功后恰好消费一次 `max_goal_revisions` 预算，heartbeat 取事件
`occurred_at`，TaskRun object_version 恰好 +1。缺失正式事件的旧日志不补记或推断；本切片未新增
当时未新增 goal/plan object version 的单调性历史校验，也未实现独立 `plan_invalidated` 事件、
controller resume 或跨进程恢复；后续已补正式 object version 单调性，见顶部；observation 的
attempt evidence_refs 已由后续切片立即提交，RecoveryInput 也已核对 plan revision 与 goal
revision 预算。

验证：`cargo test --lib -- --test-threads=1`（可写 `/temp` 的隔离 mount namespace 中，后续
evidence/预算切片后）480 passed / 1 ignored；`state_store` 15、`task_run_state` 36、
`recovery_input` 60、`loop_controller` 72、
`model_call_controller_audit` 139、`plan_revision_projection` 9、`working_memory` 8、
`task_attempt_lineage` 5 项通过；`cargo fmt --check` 与 `cargo clippy --lib --bins -- -D warnings`
通过。后台全量 `cargo test` 在隔离 `TMPDIR=/temp` 环境中未绿：`empty_sum_model_source_cli` 的既有
P13 approval-clock/candidate 用例 `unexpected_probe_stderr_is_incomplete_without_a_verdict_or_replay`
失败（`created_in_future`，日志 `.steerbox/goal-revision-empty-sum-test.log` 与
`.steerbox/goal-revision-empty-sum-retry.log`），与本次 goal revision 事件差分无关，但本切片不宣称
全量回归通过。本切片的 lib 全量、相关集成测试、fmt 和严格 Clippy 结果如上。

## 2026-12-28 源码验证反馈的可选历史 provenance

`loop preflight-source-proposal` / `provider-source-proposal` 新增 opt-in
`--require-verification-history once`，必须与 `--after-verification` 同用。启用时，来源预检在
不解析凭据、不联网、不写历史的条件下读取同一配置的 EventLog，并要求 request project 与
`config.project_ref` 一致；随后调用 `SourceFeedback::matches_history`：要求唯一匹配
`source_bytes_verified` 事件的 ID、序号、project/loop/task_run/attempt、路径、after 摘要、
`tests_run=false`、`tool_id=edit_source` 和 `verification_result.status=passed`；同时要求该事件之前
存在唯一、序号为正且严格递增的 `source_patch_authorized`（paths、before/after 摘要和 workspace root）、
`source_patch_started` 和 `file_change_recorded`（tool_id=edit_source）。该检查只绑定这些字段和 status，
不解析完整 VerificationResult。匹配失败返回固定拒绝；该 flag 只有在成功匹配后才使
`history_checked=true` 并进入授权摘要。不启用时保持原先不读取历史的 `history_checked=false` 语义。
此检查不重新读取工作区字节、不验证审批或授权模型调用；反馈仍不能自动批准、写入、构建、测试或继承
原 TaskRun/Attempt。

验收：`source_patch` 反馈单元测试 3 项、`source_proposal_preflight_cli` 11 项、`source_patch_apply_cli`
78 项通过；覆盖合法链、错误 project、before/after 摘要、authorized 缺失/零/乱序序号、started/
file_change/verified 的 tool_id 篡改、verification 状态、序号、attempt、缺事件、重复 event、顺序
篡改，以及 CLI 在缺失历史、无 feedback、flag 非法值/重复时的拒绝、启用后授权摘要变化和真实
apply-source 事件链的 provenance 匹配。

## 2026-12-28 当前提交本地归档安装复核

在提交 `3f985c26835123df77b50beffb598d88a30b1c8e` 上执行
`bash scripts/verify_local_install.sh --committed`（在隔离 mount namespace 中为 `/temp` 提供可写
目录）。脚本从该提交归档源码，在临时隔离目录离线构建/安装程序并运行安装版测试；退出码 0，最终
输出 `credentials_disabled=failed recorded_failures=1 workspace=unchanged` 与
`local_install=passed`。安装版回环测试覆盖 Markdown append 的 Chat/Responses/Messages 三协议成功、
写后断链失败不重试、部分拒绝脱敏和模型路由高风险审批等；未请求真实 provider，未调用收费模型，
工作区保持不变。此前安装证据（如 `b45c43d`/`ba0751e`）保留为历史记录。本结果只证明该提交的
本地离线安装路径可执行，不关闭真实第三方中转、真实供应商/E2E、live fallback、实际账单或完整
P1-P4 联合验收。

## 2026-12-28 成功工具事件的显式调用 identity

`tool_call_completed` 的 payload 现在包含与请求/失败事件一致的 `step_id` 和 `tool_call_id`；它与
tool-call store 中同一调用的 identity 相同，字段不含参数、stdout/stderr 或源码正文。旧日志中的
成功事件若缺少这两个字段仍可读取，不要求回填或迁移。`recipe_candidate` 在成功/失败事件带有
显式 `tool_call_id` 时按该 ID 区分同一调用与后续独立调用；后续同 step 但不同 `tool_call_id`
的成功不再误伤先前的失败候选，而把成功事件伪造成失败调用的 `tool_call_id` 仍会被拒绝；缺少
字段的历史事件继续走原有 event-ID/next-request 兼容判断。

这是未来 `ToolUseErrorEvent → LessonCandidate → verified local recipe` 的前置事实，不代表 recipe
已验证、已提升或已授权；不新增事件类型、recipe registry、版本/回滚或 promotion 行为。recovery
对带显式 `tool_call_id` 的成功事件会执行既有 identity 一致性检查，旧日志缺字段仍兼容。
`recipe_candidate` 25 项、`loop_controller` 72 项通过。

## 2026-12-28 私有恢复快照的计划元数据

`RecoveryState` 现在可捕获当前 controller 的 plan 元数据：schema_version、plan_id、plan_revision、
goal_revision、stage、object_version；不保存 plan body（目标正文仍沿用既有 `GoalContract` 字段），
也不新增恢复授权。字段是可选且
`skip_serializing_if=None`，旧记录缺少该字段仍可加载；字段包含未知字段或非法值会被拒绝。
`RecoveryInput::assess` 使用严格只读 `plan_revision_projection` 对完整 EventLog 对账：日志与快照
的计划存在性、plan ID、修订、阶段或对象版本不一致，或计划事件历史非法时，报告
`InconsistentState`。旧快照缺失 plan 但日志已有 plan 时必须重新捕获，不静默迁移。

`recovery_input` 60 项通过（新增 round-trip、全部 plan 字段篡改、旧记录缺失 plan 且已有 goal
revision、注入 plan 与非法 plan 字段回归），lib 单元测试新增 plan 字段校验；
`resume_authorized` 和 `complete_recovery_coverage` 仍为 false，不构造 controller、不重放计划、
不派发新 Attempt、不改变 StateStore 或事件日志。该切片当时 StateStore 尚未重放 plan revision 对
TaskRun/goal_revisions_used 的影响；后续 2026-12-28 `goal_revision_created` 切片已补 goal revision
预算、heartbeat 和 object_version 重放，随后的修订 evidence/预算切片让观察路径立即提交
attempt evidence，并在 RecoveryInput 核对 plan revision 与预算；完整 controller 恢复和跨进程
resume 仍未完成。

## 2026-12-28 项目记忆 promotion decision 的 project 与 policy 锚定

`record_memory_promotion_decision` 现只接受 `to_scope=project`；`policy_decision_ref` 必须唯一
指向当前 event log 中真实的 `policy_decision` 事件，且该事件的 schema_version、project、goal、
task_run、loop_run 与当前控制器一致、`payload.tool_id` 为 `promote_project_memory`。accept 和
supersede 还要求该策略决定为 `allow` 或 `require_human_approval`；对 accept/supersede，
block、warn、require_checkpoint 或无法识别的决定在追加任何事件前拒绝。有效路径仍只写入 metadata-only 的
`memory_promotion_decision_recorded`（`materialized=false`），不创建 MemoryRecord、不消费审批、
不验证 validation_refs 的事件存在性、不实现目标 MemoryRecord 或 rollback。reject/defer 仍要求
合法同作用域 promotion policy 事件，但不限制其为 allow/require_human_approval；block/warn 等策略
可用于支撑拒绝或延后。

`loop_controller` 72 项通过；positive 测试改用真实同作用域 policy 事件，覆盖 accept、
supersede、reject（block policy）和 defer（warn policy）。负例覆盖 goal/task to_scope、缺失、
重复、非 policy、坏 schema、不可解析/缺失 decision、跨 project/goal/task/loop policy、非
promotion 工具以及 accept 对 block/warn/require_checkpoint 的拒绝；所有负例均不增加任何事件、
不增加 decision 事件且 MemoryStore 不变。

## 2026-12-28 显式可信宿主 Wiki 检索

新增 `ReadOnlyLoopController::retrieve_project_wiki(host, topic_key, retrieval_id)`：调用方
提供可信的 `WikiReadHost` 快照（授权 scope、已发布页面、当前来源状态）。控制器先校验 host
scope 与当前 loop 的 project/goal/task 兼容，再用 host-only 只读工具
`retrieve_project_wiki` 走 `PolicyGate` 并记录策略决定；允许后调用既有
`query_project_wiki`，返回 citation/claim 或 `None`/错误。被拒绝的 scope 不读取 publication
且不写策略事件；策略拒绝会记录 decision 后失败且不写 wiki 事件。

该入口是显式库层接线，不是默认 wiki-first：没有可信发布目录或持久化 publication store，
不自动发布/提升候选、不更改 `ToolRegistry::baseline()`、不注入 prompt、不授权模型使用。
既有 wiki 查询的过期、低置信、来源撤销/漂移和失败语义保持不变。控制器路径在查询时把本次
运行的 loop_run_id、task_run_id、当前 attempt（存在时）以及 retrieval_id/policy_event_id 写入
`wiki_page_revalidated`/`wiki_page_staled` 事件；事件信封的 goal/task 使用当前控制器身份
（项目级页面自身的 None 不覆盖），payload 另存 page_goal_id/page_task_id。直接调用
`query_project_wiki` 仍保持项目范围、不带运行绑定。策略事件自身仍不记录授权 scope，但策略允许
后会追加 run-bound `wiki_retrieval_requested` 事件，记录 retrieval_id、policy_event_id 及实际
授权的 project/goal/task scope；scope 无效或策略拒绝时不写该事件。默认 wiki-first 仍需后续合同。
控制器在评估策略前拒绝缺失/非法 topic、非法 retrieval_id、自身 project/goal/task 身份不合法、
project/goal/task 不一致和 `task_id Some + goal_id None` 的 scope；读取并克隆一次 host scope 后
将它传给查询，避免二次授权读取。策略前检查三事件日志容量（policy/request/wiki），策略允许后
先记录 request 再查询。若 request 追加失败则返回错误且不执行查询，先前已写的 policy allow
事件可能保留；这是 fail-closed 的审计部分失败窗口。

定向测试 `wiki_contracts` 26 项通过，覆盖匹配 scope + 策略允许返回 citations、按序记录
`policy_decision`/`wiki_retrieval_requested`/wiki 事件、request 记录授权 scope、wiki 事件绑定
loop/task_run/attempt 并带 retrieval/policy 引用、项目级页面使用当前控制器 goal/task 身份且
recovery 不报 InconsistentState、foreign/missing/task-only scope 与策略拒绝（拒绝前不读
publications、scope 只读取一次、不写 request/wiki）、非法 topic/retrieval_id 在策略前拒绝，
以及 project-wide scope 的 request 记录空 goal/task 且不泄露绑定页面；host-only 工具不在
baseline。

## 2026-12-28 WorkingMemory 计划元数据

`WorkingMemory::plan()` 现在为该运行暴露当前计划的 `plan_revision`、`goal_revision`、
`stage`、`object_version` 以及终态/验证序号，数据来自完整 sealed 历史经严格只读
`plan_revision_projection` 的投影。计划事件非法、作用域不符或 Attempt/序号等校验失败时，
整个 WorkingMemory 取用失败，不返回猜测阶段；计划属于 TaskRun，fallback 的 attempt 切换
不使其失效。该视图仅提供数字/阶段元数据，不返回 plan/goal/loop ID、目标正文、步骤摘要或
项目候选，不自动注入 prompt；计划终态/验证序号只是原始元数据，不代表验证通过、恢复或授权；视图本身不追加事件或写 StateStore，`working_memory()` 仍先执行
`prepare_action()`，待处理人工命令按原流程写审计。原有最近 32 步窗口和行为不变。

定向测试 `working_memory` 8 项通过，含真实 controller 计划启动、推进到 Executing、目标/计划
修订后 plan revision 2 的投影和隐私断言；并覆盖无计划视图、非法计划历史与末条计划事件
截断时 WorkingMemory 不可用、跨 fallback attempt 被接受、终态序号/验证序号映射。

## 2026-12-28 严格只读 goal/plan revision 投影

新增公开只读模块 `plan_revision_projection`：输入完整事件历史与显式
project/goal/loop/task scope，投影当前 plan 的 plan_id、plan_revision、goal_revision、
stage、object_version 和终态事件/验证序号。校验作用域与 loop aggregate 身份、支持的事件
schema、每个计划事件非空 attempt 身份、严格递增的序号、初始计划版本、目标/计划修订的父子链、
阶段转移和终态后禁止事件；终态事件必须提供 `from_stage`/`object_version` 并按合法转移检查。
计划属于 TaskRun，fallback 引起的 attempt 切换不会使计划历史失效，attempt 字段不作为授权或
归属依据。`Ok(None)` 表示该 scope 没有计划事件，不能把旧日志误判为失败。模块不写
StateStore、不追加事件、不改变预算/审批/策略，也不授予恢复或续跑权限。

`provider_markdown_summary` 已改用该投影：不合规的计划历史返回 `InconsistentHistory`，
不再仅取最后一条计划事件而把乱序、缺字段、篡改或终态后事件误报成 `plan_stage=completed`。
`begin_plan_execution` 也收紧为只接受初始 goal/plan revision（revision 1、无 parent），与投影的
起始版本要求一致，避免生产者生成投影必然拒绝的起始事件。该投影是只读诊断层，不是新的恢复
合同；2026-12-28 已补正式 `goal_revision_created` 事实和 StateStore 对修订预算/心跳/对象版本的重放，后续 2026-12-29 补齐独立 `plan_invalidated`（见顶部）；controller 恢复和跨进程 resume 仍未完成。

定向测试：`plan_revision_projection` 9 项通过（含真实 controller 计划/目标修订事件、
完整生命周期、修订链、跨 fallback attempt 允许、错作用域/序号、非法转移、终态后事件及
终态字段缺失拒绝）；
`execution_query` 48 项通过（含计划的 attempt 身份 fixture 与“无效计划历史不报告成功”回归）。

## 2026-12-28 当前提交离线安装复核

对提交 `ba0751e613dae94aa8bbe4eb4054940ec3a08381` 运行
`bash scripts/verify_local_install.sh --committed`（在可写 `/temp` 的隔离 mount namespace 中执行），
退出码 0，最终输出 `local_install=passed`。安装源为 Git archive 的该提交，脚本使用隔离
`CARGO_HOME`、离线锁定依赖和临时安装目录，未使用真实外部模型或真实凭据。

输出覆盖：工具发现、源码预览/评审、初始化与重复配置保护、合成 credential 检查、
profile 导入与预检、Markdown 预检、源只读与源码提案预检、取消重放与终态拒绝、普通及
append-only/Markdown 发送前取消零调用、takeover、draft correction、安装版跨协议 draft
写入与在途 loopback 取消、写后失败证据、源码 apply/set 摘要验证、受限高风险路由审批及
禁用凭据失败。安装版中 `installed_inflight_cancel=passed`、`installed_draft_delivery=passed`
等回归通过；未验证外部中转的 live 调用、Responses/Messages 真实服务、真实跨供应商 fallback
或实际账单，因此不关闭 P1-P4 联合验收。新接入的 stdin 选项由 `cargo test --bin steerbox`
的 stdin 定向回归单独覆盖，本安装脚本不专门执行该选项。

## 2026-12-28 provider-markdown 进程内 stdin

`loop provider-markdown` 新增可选 `--stdin-commands once`，复用与 `loop provider` 相同的
`StdinCommandBridge`：启动首轮同步 poll，首条预排队命令在模型调用前进入 inbox，其余预排队
命令由工作线程继续读取、可能与首个发送竞争；调用期间命令在安全边界应用、I/O/超长/残缺行失败控制，以及 `loop_started` 保护的回退取消。预检拒绝该执行
选项，Markdown 的 `--authorize-markdown`、workspace/path scope、checkpoint、验证和写后边界
不变。新增定向测试验证预排队 stdin `Cancel` 在 Markdown 模型调用前被应用：没有 transport
请求、`README.md` 保持原样、命令为 `Applied`、事件无 `model_call_started`，并验证执行/预检
对标志的接受/拒绝。桥核本身另有五项 provider CLI 回归。

## 2026-12-28 前台观察进程内 stdin

`loop provider --stdin-commands once` 在纯观察 provider 进程内启动 stdin 命令桥：启动时同步
轮询一次，首轮 poll 返回的第一条预排队命令可在首个模型发送前进入 inbox；其余预排队命令由
工作线程继续读取，可能与首个发送竞争。调用期间桥线程继续读取并提交，controller 在调用后的
安全边界应用，不能打断在途 HTTP。每条接受命令只向 stderr 输出不含 payload 的
状态。非法 JSON 行被拒绝并继续；读取 I/O 失败、超长行或 EOF 残缺行标记桥失败，若该 loop 已
写入 `loop_started` 则尝试提交取消，否则不留下会污染同身份重试的取消命令。桥失败令本次调用
返回错误；在途模型调用仍可能完成，桥本身不重试模型或重置预算。首轮 poll 后、`loop_started`
写入前的窄窗口内发生读取失败不会提交取消；provider 若随后仍启动，调用可能完成并最终返回
bridge failure。`preflight-provider` 拒绝该执行选项；常驻后台 worker 仍未接入。
`provider-markdown` 的进程内 stdin 接线与验证见上一节。

测试覆盖：预排队 stdin `Cancel` 在任何模型发送前被应用（0 次 transport 请求）；调用期间读取
失败会提交回退取消，已发出 1 次模型调用后 loop 进入 cancelled；loop 未开始时读取失败不留下
取消命令，同一身份重试成功；残缺 stdin 行在启动 poll 失败，provider 不运行；解析拒绝缺失/
非法/重复的 `--stdin-commands`，预检拒绝执行选项。

## 2026-12-28 真实 OS stdin 命令桥与 stdio 标志修复

新增 `steerbox command listen <config.json>`：使用现有 `UnixCommandReader`/`CommandPoller`
从当前进程 stdin 逐行读取 `UserCommand` JSONL，校验后提交持久化 `UserCommandInbox`，
每条成功命令输出一行不含 payload 的元数据；EOF 正常退出，坏 JSON、非法命令或额外参数失败。
provider/controller 继续在既有安全边界轮询 inbox 并应用命令。该入口本身是独立进程的真实
OS stdin 桥，不是 provider 进程内 stdin（`loop provider` 的进程内选项见上一节），也没有
常驻后台 Agent；因此只推进“真实 stdin 接入”，不关闭包 4 的 live 控制或 E2E 门槛。

同时修复 `UnixCommandReader` 的共享标志副作用：Linux `stdin()` 通过 `/proc/self/fd/0`
打开独立文件描述并以 `O_NONBLOCK|O_CLOEXEC` 读取，不修改调用方终端；`from_fd` 保留兼容行为，
但在 drop 时恢复原共享文件状态标志，避免终端/管道在调用后遗留非阻塞状态。

定向回归：`command_listen_cli` 2 项（真实子进程 stdin 投递与坏输入/额外参数拒绝）、
`user_command_inbox` 34 项（含 `from_fd` 标志恢复回归）、`runtime_cli` 33 项通过；
严格 Clippy 与格式检查通过。未调用真实模型、未修改真实凭据。

## 2026-12-28 源码验证反馈输入 v1

源码发布的 apply/verify 回执新增闭合 `model_feedback` 元数据对象：只含源码相对路径、前后摘要、
验证事件/序号、loop/task/attempt 标识和 `bytes_verified=true`、`tests_run=false`，不包含源码正文。
新增公共校验类型与 metadata-only observation 构造；验收拒绝未知字段、源码正文、错误状态、
测试已运行、空/越界路径、非法摘要及不一致摘要。`loop preflight-source-proposal` /
`provider-source-proposal` 新增 `--after-verification <apply-or-verify-result.json>`：读取该元数据，
要求路径在本次 `--source` 清单中且 after 摘要等于当前源码摘要，然后用反馈 observation 替换位置参数
observation 并纳入来源预授权摘要。默认标识只做格式校验，入口不查事件历史；显式
`--require-verification-history once` 时读取同一配置的 EventLog，把反馈绑定到
`source_bytes_verified` 事件及其 authorized/started/file_change 链并纳入授权摘要；带非 `updated`
`state_projection` 的回执被拒绝。该命令仍不检查网络，仍须新的费用授权；它不自动批准、写入、构建或测试，
也不继承原运行标识。完整同 TaskRun/Attempt 模型反馈闭环仍开放。

定向回归：`source_patch` 反馈单元测试 3 项通过；`source_patch_apply_cli` 78 项通过（含 apply/verify
回执反馈一致）；`source_proposal_preflight_cli` 11 项通过（含反馈改变授权摘要、陈旧 after 摘要拒绝和
history provenance 链）；`provider_readonly_cli` 17 项通过。该切片把验证结果送回下一次有界源码提案的
输入，不构成完整 P1-P4 源码开发闭环或 live 模型验收。

## 2026-12-28 恢复检查拒绝重复或空事件身份

`recovery inspect` 与 `recovery rebuild-state` 共用的有界事件扫描现在在投影前检查每个事件的非空、唯一 `event_id`：空身份或重复身份在首个坏记录处停止，报告 `invalid_event_id`，不继续比较或重建 State，也不改写事件历史。此前该检查已存在于 `recovery_input` 的严格读取路径，但恢复检查/重建路径只校验封口、UTF-8、schema 与连续序号，存在重复身份可进入投影的缺口。新增 `recovery_inspect_cli` 与 `recovery_rebuild_cli` 回归验证错误定位、前缀保护、失败的 rebuild 保留事件与 State 字节。

定向验收：`recovery_inspect_cli` 22 项、`recovery_rebuild_cli` 18 项、`recovery_inspect_audits_cli` 8 项通过；严格 Clippy 与格式检查通过。该结果只关闭事件身份检查的一个缺口，不代表统一 current-state 更新、跨账本恢复验收或完整 JSONL/JSON 恢复验收完成。

## 2026-12-28 P13 修复终态证据与 TaskRun 收尾（固定 empty-sum-v1 离线）

提交 `d0fbb06` 新增 Linux `dev close-empty-sum-recheck`。它只在既有修复的全部证据重新推导通过时，写入连续的 `task_run_repair_verified`、`attempt_finished(succeeded)`、`task_run_succeeded` 三条终态事件，并在 TaskRun 中保留可选 `repair_verified` 投影；父失败 Attempt、原始证据、预算、token、模型 settlement 与审批不重写、不重复消费。StateStore 在完整证据链上方接受该事件，并以精确 identity、序列、时间和证据引用约束后续 Attempt/TaskRun 终态；裸、重复、错绑或预算已超限的终态仍拒绝，计数器恰好达到上限允许关闭。

生产者在事件、审批、模型成功/失败账本和已存在命令历史的锁内重新推导原始失败、claim、模型结算、发布、双构建/双测试、已消费审批、当前工作区与人类控制状态，并在这些锁保持期间追加三条事件。它不发起模型请求、构建、测试或新审批；输出包含 `actual_cost="unknown"` 与本地结算金额，后者不冒充供应商发票。命令历史不存在时按空前缀处理；存在时持锁读取并在有任何待处理暂停、取消、接管、拒绝或不确定状态时拒绝关闭。命令与事件账本不做跨账本原子事务；已有部分终态前缀时拒绝自动补齐，重复调用失败并要求人工核对。

验收证据：先以当前源码构建匹配 CLI，再运行
`cargo test --lib offline_repair_through_recheck_test_once -- --ignored --test-threads=1`，
一次完整复跑 52.05 秒通过。该离线联合测试执行两套隔离的本地构建与测试，之后验证正常关闭、evidence-only/attempt-only 前缀回放、重复关闭拒绝、待处理 Pause 否决、审批锁/命令历史锁/模型账本锁占用拒绝、错误 correlation/loop/sequence 拒绝，以及关闭前后模型账本、审批文件、proposal、预算和 token 计数不变。同时 `cargo test --lib -- --test-threads=1` 为 471 passed / 1 ignored，`empty_sum_reproduce_cli` 为 29 passed / 4 ignored，严格 Clippy 与格式检查通过。该测试依赖同 profile 的匹配 CLI 二进制；沙箱中早期审批/构建阶段出现过间歇失败，完整成功复跑已记录，详见验证计划。

这完成了固定 `empty-sum-v1` 修复的本地终态证据、Attempt 完成与 TaskRun 成功收尾切片；不包含真实付费 provider 的 P13 调用、跨主机恢复或完整 Phase 1 验收。

## 2026-12-28 受控 Markdown 追加真实闭环通过（Chat，限定范围）

以提交 `3bc6723`（代码包含 `4824032` 的 Markdown 提示与 append 路径修复）的本地归档安装调试版到 `.steerbox/p14-live-20261228/install`，在新项目 `p14live-20261227-165614-fd2387a2` 上使用既有第三方中转 profile（`deepseek-v4.1-flash-1017`、`openai-compatible-chat`、`reported_token_limit=4096`）执行一次 `loop provider-markdown --authorize-markdown once --append-only once --credential-source env`。仅调用模型一次，未启用重试、fallback、反馈、修正或修复。`config check-credential` 与 `loop preflight-markdown` 通过；执行退出 0，输出 `decision=CompleteLoop loop_status=Completed scope=markdown`。模型调用成功（`finish_reason=stop`，输入 639、输出 264、reasoning 126、上报合计 903 Tokens，无失败记录）；`execution summary` 为 `success/completed/passed`、验证序号 15；`execution verify-markdown` 返回 `verified=true`、`artifact_status=matches_checkpoint`、`content_hash_matches=true`、`missing_local_links=0`；`model-call coverage` 为 1 次启动、1 次成功、0 缺口、0 失败。工作区仅 `README.md` 追加 `## Phase 1 Acceptance`，从 `sha256:e8da78ddb5e1a3d78a6f3c20bf199a03139c2d9df0a9e8310a01174abb915bc7` 变为 `sha256:528972151e643f63076751918c55ee3dd065445a8218650f39aad00dd8d8b079`，`git status` 为 `M README.md`。命令输出、事件、账本和摘要位于 `.steerbox/p14-live-20261228/evidence-markdown/`；输出与审计文件未检出认证值。实际金额仍未与第三方账单核对，调用为未定价。

这证明当前基线的“安装→初始化→配置第三方中转→真实 LLM 受控 Markdown 写入→链接验证→审计复查”正向链路已打通，满足用户 P1-P4 目标中的首个低风险真实开发任务切片。按本文“首个受限可用版本”的完整包 1–4 门槛，Responses/Messages 真实服务、真实跨供应商 fallback、外部账单与按成功交付成本、真实在途取消/常驻控制，以及模型驱动的源码/Bash 开发闭环仍未完成，因此不把本次记录当作完整 P1-P4 或 Phase 1 通过。（该段为当时记录；2026-12-28 后续 live 证据见顶部：clean HEAD 在途取消已关闭，Responses 完成受限纯观察 live，Messages 仍被适配器安全拒绝。）

## 2026-12-28 真实 Markdown 追加尝试（响应合同拒绝）

充值后使用第二次授权调用：以 `13fef8d` 归档安装的二进制，在新项目 `p14live-20261227-162554-e3823ff1` 上用既有中转 profile 执行一次 `loop provider-markdown --append-only once`；未启用重试、fallback、反馈、修正或修复，`reported_token_limit=4096`。`config check-credential` 与预检通过；上游返回了可解析的成功响应（`finish_reason=stop`，输入 525、输出 529、reasoning 389、上报合计 1054），但严格 decision envelope 校验拒绝，事件错误为 `provider decision output rejected: invalid decision envelope`（`failure_stage=provider_response`、`failure_class=response_unmappable`）。无成功模型记录、无编辑、工作区哈希未变；`model-call coverage` 记录 1 次已启动调用与 1 次匹配失败，无未决缺口。两次授权模型调用均已使用，实际账单尚未查询。证据位于 `.steerbox/p14-live-20261227/evidence-markdown/`。随后提交 `4824032` 收紧了 Markdown 动作提示与 append 的实际路径 schema；相关离线回归通过；该修复随后在第三次获准调用中复验通过，见上方正向链路记录。完整 P1-P4 联合验收仍未关闭。

## 2026-12-27 P1-P4 离线安装复核与真实中转尝试未通过

对提交 `13fef8d` 执行 `bash scripts/verify_local_install.sh --committed`，退出码 0，最终输出 `local_install=passed`。该离线检查覆盖独立安装、初始化、模板与 profile 导入、预检、发送前取消、禁用凭据失败及三协议 loopback，不调用真实模型。随后用该提交归档安装的二进制在新项目 `p14live-20261227-154038-8a182f37` 中执行一次受权纯观察任务：`config check-credential` 与 `loop preflight-provider` 通过，正式 `loop provider` 仅发起 1 次请求，记录 `model_call_failed`（`failure_stage=provider_invocation`、`failure_class=permission`，HTTP 403），无成功模型记录、重试、切换或工作区修改。当时未进入 Markdown 编辑任务，第二次授权调用尚未使用（后续见 2026-12-28 记录）。证据位于 `.steerbox/p14-live-20261227/evidence/`（含 `commands.json`、`summary.json`、失败账本和事件）。本次仍不关闭 P1-P4 联合验收；需要新的可用中转凭据或权限后再完成真实开发任务。

## 2026-12-27 EventLog 公共追加遵守重建写锁

`EventLog::append` 在没有内部 writer 时先取得事件历史写锁、核对文件身份并刷新序号；状态重建持锁期间，并发追加返回 `WriterBusy`，不会再出现状态先发布、追加随后绕过锁的序列。`source_patch` 的门锁会把已持有的 `RunWriter` 传给后续发布和控制器；显式门锁、memory 验证/激活、wiki 查询与 promotion 路径复用各自的锁令牌，不扩大锁的作用域。新增合成屏障回归验证重建发布时状态与当时可见历史一致，锁释放后追加和重建恢复正常。相关锁兼容定向回归通过；JSONL/JSON 全量恢复验收和 P13 终态接线仍未完成。

## 2026-12-26 P13 单次修复请求预检

Linux 现可从 CLI 读取本地报价，按审核摘要确认唯一预留，再[本地核对修复请求](../README.md#离线核对单次修复请求)。
预检在锁内核对原版失败、预留与双模型账本，根据配置生成请求体摘要及审核摘要。
三种协议的序列化和 CLI 拒绝路径有[离线证据](PHASE_1_VALIDATION_PLAN.md#p13-单次修复请求离线预检)。
已接入[源码披露申请与单次决定](P13_FAILURE_FEEDBACK_CONTRACT.md#dedicated-source-disclosure-decision-v1)。
[CLI 联合离线验收](PHASE_1_VALIDATION_PLAN.md#p13-报价与确认预留)已从原版复现走到重开预检。
可信宿主可在独立确认费用后[记录本地启动](P13_FAILURE_FEEDBACK_CONTRACT.md#trusted-dispatch-start)。
冷启动能区分预留和已扣调用次数但未结算，均要求复核。已验证合成历史下的持锁消费和中断拒绝。
另有[单次模型调用库入口](P13_FAILURE_FEEDBACK_CONTRACT.md#single-repair-model-invocation-v1)，
用合成中转验证一次发送、计量、模型对账和私有提案交付。重开时核对终态、六项计数、
输出摘要和冻结价目，独立显示[本地结算](PHASE_1_VALIDATION_PLAN.md#p13-本地结算重建)及不确定性。
可用[只读命令](../README.md#只读核对已结算的修复提案)重新计算候选，核对现存私有提案与模型输出的一致性。
Linux `dev request-empty-sum-repair` 已接入[可信操作员单次费用决定](P13_FAILURE_FEEDBACK_CONTRACT.md#operator-fee-confirmation)。
已验证离线拒绝路径，命令行标志本身不能证明批准者身份或实际账单。
已接入[单独审批修复提案的发布](../README.md#单独审批修复提案的发布)，申请和决定均重新核对提案。
Linux 已接入[单次发布](../README.md#发布已批准的修复)。合成中转库测试验证审批只消费一次、
写入原工作区及回读，重放仍保留原任务和运行中的第二次尝试。未验证安装版完整发布流程。
修后[只读预检](../README.md#只读核对修后构建输入)会对照原版重放提案，核实发布记录和当前文件，并生成独立构建意图。
修后构建可单独申请、批准一次或拒绝。已接入[单次构建入口](../README.md#运行一次修后构建)，
重放在原任务上记录启动、步骤与工具预算。[测试预检](../README.md#只读核对修后测试输入)
核对独立构建回执和两份产物。已接入[单次测试审批](../README.md#审批修后测试)
和[单次测试执行](../README.md#运行一次修后测试)。测试启动后重开不会重新放行。
[同任务联合离线验收](PHASE_1_VALIDATION_PLAN.md#p13-同任务修后测试与重开)已通过一次。
原版真实失败、合成中转、单独审批发布、修后隔离构建和复测、重开重建均已核对。
重建任务仍为 Running，待接入结果核验与任务终态。输入预算上界、真实发送和外部账单仍待验证。

## 2026-12-22 P13 修前父任务记录与核对

原版失败回查在同一锁内核对已存在的事件和审批快照，仅关联符合
[父任务引用合同](P13_FAILURE_FEEDBACK_CONTRACT.md#pre-fix-parent-reference-v1)的唯一初始失败。
旧记录无匹配历史时仍显示原版验证结果，省略父任务引用。两个显式命令已接通固定流程：
begin 在首次构建申请前写入 task_run_started/attempt_started，record 在已验证原版失败后写入
`task_run_verification_failure_consumed`、`task_run_evidence`、`attempt_finished`。
旧版父任务用例未先取得单独授权，不计入正式验收。新版联合用例另获单次授权并通过，
覆盖原版复现、父证据落盘和 Linux 库入口 `empty_sum::reserve_repair` 领取唯一子尝试、
预留费用和拒绝重放，见[验收记录](PHASE_1_VALIDATION_PLAN.md#p13-单次修复预留与重建拒绝)。
预留不是调用授权或实际账单。同一任务下模型观察失败、修复提案、源码发布及修后验证仍未完成。

## 2026-12-22 P13 固定失败只读诊断投影

`empty_sum::testing::inspection` 现在只在已重核的固定原版失败中生成版本化、metadata-only
`test_diagnostic`，并绑定 `source_sha256`、构建意图、测试意图与原始测试回执摘要。它不保留
原始测试输出，不调用模型，不创建修复 Attempt，也不改变审批、预算或恢复权限。单元回归验证了
Baseline、Published、不确定执行、错误退出码和缺失失败原因均省略诊断。原版隔离复验单次通过，
检查器退出 101、空输入探针退出 42，其余四项探针正常，错配和重放均遭拒绝。
这是发布前原版失败的只读证据；P13 同一 TaskRun 的模型反馈、修后独立构建测试仍未完成。

## 2026-12-22 成功交付成本报表边界

`model-call usage --by-task --reconcile --deliveries` 现在允许没有外部账单时生成只读交付报表。
它保留成功交付数、失败调用、Token 覆盖率和缓存命中率。没有 `--bills` 时，任务与模型行省略
`billing`，交付总金额和每份合格交付的均摊费用为 `null`。`--prices` 只代表本地估算。
离线 `task_usage_cli` 44 项通过，包含失败调用缓存样本和价目不能替代账单的回归。

## 2026-12-22 待审批动作拒绝

已接入受限 `reject_action` 命令和 CLI。它只能拒绝当前项目、本 Loop、本 TaskRun 的有效
metadata-only 待审请求，并在审批锁内核对；已批准、已消费、过期、身份错配或无审批账本的请求
都会保留拒绝收据而不修改目标。源码发布支持精确预定审批 ID 的预排队拒绝，并在授权消费前重查命令；
成功拒绝不会消费授权或写文件。
事件链、恢复核验、未封口账本、审计同步失败和 CLI 往返已通过[合成离线矩阵](PHASE_1_VALIDATION_PLAN.md#拒绝待审批动作复验)。
这不代表通用高风险动作、在途 HTTP 请求、后台控制面或自动恢复已完成。

模型账本锁释放已补复验（`93cd4a4`）。冷启动只读报告补验本地扣账次数、首次路由和提示包
绑定以及延迟结算时的发送前余量（`72002b9`），详见[恢复边界](CRASH_RECOVERY_BOUNDARIES.md)。

## 2026-12-22 审计锁释放

EventLog、ApprovalStore 与 ToolCallRecordStore 共用显式释放的 RAII 文件锁，
避免 fork/exec 窗口中的重复描述符延长锁生命周期。三项故障回归及 725 项定向离线
矩阵已通过；证据和边界见[审计锁释放复验](PHASE_1_VALIDATION_PLAN.md#审计锁释放复验)。
这不关闭其他实际 runtime I/O、权限或崩溃恢复验收。

## 2026-12-22 人工接管

运行中或普通暂停的 Loop 可以通过 [command takeover](BOUNDED_READONLY_PROVIDER_CLI.md#人工接管)
请求人工接管。安全边界生效后，Loop 保持暂停，普通恢复和重复接管被拒绝；
取消仍可生效。执行查询和冷启动报告保留接管标记。接管不授予工具或文件权限，
不代表后台控制面、显式交还、跨进程续跑或真实中转已验收。
`2115a43` 的[安装版人工接管](PHASE_1_VALIDATION_PLAN.md#安装版人工接管)已验证发送前接管、
幂等重提和冷启动查询，模型与工具均为零调用。

## 2026-12-21 暂停与取消

控制器在安全边界记录中断请求、状态变化、应用事件和命令回执。
受控 Markdown 写入或快照恢复的副作用不确定时，暂停与取消转为等待人工，
不报告停机成功；若审计本身失败，保留原错误并阻止不确定请求重放。
恢复检查兼容旧回执，核对新链的顺序、身份和时间，不授权恢复执行。
[离线复验](PHASE_1_VALIDATION_PLAN.md#中断和拒绝引用复验)不覆盖人工接管、
在途外部请求抢占、跨进程自动续跑或真实中转。

## 2026-12-21 进度与知识查询

只读和受控 Markdown 已接入动作生命周期，宽屏只读 CLI 显示耗时和步数预算。
已验证首工具前暂停和取消、暂停通知失败时零调用，以及完成通知失败时保留验证结果并结束步骤。
低风险只读、路由与单次升档未产生额外人工事件。2026-12-22 补验了工具策略、目标漂移、
受限路由和升档安全阻断的[审计序号](CLI_OUTPUT_FORMAT.md)，以及受控 Markdown 动作拒绝的
事件和账本核对。证据为离线合成和本地回环，不代表完整凭据隔离、真实中转或跨进程恢复。

项目 Wiki 新增[可信宿主查询](../src/wiki/query.rs)，要求宿主独立授权并提供已发布快照和当前来源。
过期或低置信度仅返回引用，来源漂移、缺失或撤销不返回命中；查询记录复核或失效事件。
`cargo test --locked --offline --test wiki_contracts` 的 21 项合成测试通过。
尚无默认运行时查询、自动发布或向模型注入知识的授权。

## 2026-12-21 写入目标与漂移检查

受控 Markdown 编辑在审批消费前检查目标范围和宿主计划绑定，阻断时记录人工介入要求，
同一步重复检查分别留痕。[V9 与 V10](PHASE_1_VALIDATION_PLAN.md#v9-goalalignmentcheck)
另覆盖结构变更静态检测。尚不代表通用写工具、Git 自动采集或自然语言目标判断已实现。
提交 `51c0cb6` 的[默认安装复验及工作区离线质量矩阵](PHASE_1_VALIDATION_PLAN.md#离线质量矩阵)
通过；真实中转验收仍未关闭。

## 2026-12-21 P13 发布前原版复现

新增 [`--reproduce`](../README.md#发布前复现固定样例)，将实际工作区原版与发布后内置原版对照分开。
已复验发布后恢复原文仍拒绝、审批账本与锁缺一拒绝，以及终态同步失败保留待确认标记。
[专项验证](PHASE_1_VALIDATION_PLAN.md#发布前原版复现)在 `d93ec29` 上获批执行一次，通过。
原版检查器退出 101、空输入探针退出 42，另四项正常；回查确认缺陷，交付仍为未完成。
复现键不是 TaskRun；尚无模型观察失败、同任务修前修后关联或正式 P13 验收证据。
中转离线检查仍返回 `environment_missing`、`network_used=false`，未发真实模型请求。

## 2026-12-21 Markdown 写后跨运行修正

受限单文件写后修正已接入独立 TaskRun 和 Initial Attempt。父调用的已报告用量只继承一次，
子任务只结算自己的调用，换供应商也沿用收紧后的上限。完整子历史可从事件重建；
父子用量分项、领取、文件绑定、步骤或收尾不一致时不能认证交付。恢复检查不授予续跑权限。
合成修正子进程在写入后、验证前退出的回归已通过：文件保留，产物不认证，领取不释放；
重放时不补发模型请求。此项不覆盖宿主断电或真实服务扣费。
本轮中转离线检查仍为 `environment_missing`、`network_used=false`，未发收费请求。
尚不能据此关闭包 1–4 联合验收、通用跨进程恢复或真实供应商账单验收。

## 2026-12-21 Markdown 写前草稿纠正

同模型纠稿复用一个 Attempt，显式换模型时只在需要第二稿且预算允许时建立直接 Retry 子项。
首稿拒绝不动文件，写后验证通过才清零连续失败计数。换模后、第二次发送前的暂停或取消
保留首笔用量且只结算一次。写后跨运行修正的后续接线见上节。
本轮验证使用合成输入和本地回环，不代表真实中转或断电恢复验收，包 1–4 仍未联合通过。

## 2026-12-21 Markdown 写入与反馈的任务历史

单步替换、追加、写后反馈可重建 TaskRun 和 Attempt、工具及验证失败扣账、可选 Token 结算。
修复了失败收尾被暂停或取消抢占时漏结算、收尾进度错误未阻断账本、已验证后取消丢失验证结果。
新历史只写到 Loop 完成不能认证产物；父任务未结束或用量不一致不能取得修正预算。
26 个目标 1,054 项离线测试通过，见验证计划。草稿纠正、跨运行修正自身的生命周期、
真实断电和跨进程续跑仍待验证或接线。中转离线检查仍为 `environment_missing`、
`network_used=false`；本轮未发送收费请求，包 1–4 联合验收未完成。

## 2026-12-21 Markdown 步骤重名

已修复 Loop 与所选步骤同名时过晚失败的问题。写后反馈的冲突用例从一次合成发送后
报错改为零发送、文件和业务日志不变。预检备用模型、同模型及跨模型纠稿也拒绝重名。
7 个目标 250 项离线测试通过。该修复不提供 Markdown 写任务的完整生命周期重放。

## 2026-12-21 受限只读循环的任务历史

在 `93d7ce0` 全部候选步骤身份预检基础上，`loop provider-readonly` 已能从事件重建
同一尝试中的多轮模型和工具扣账、可选 Token 结算及证据。修复了下一轮发送前暂停漏证据、
工具扣账和模型回执双失败丢诊断、取消时多计工具的问题。23 个目标 933 项及另选的
15 项离线测试通过，详见验证计划。此次宿主环境离线检查仍为 `environment_missing`、
`network_used=false`，未发真实请求。尚未证明跨进程续跑、写入路径统一接线或包 1–4 联合验收。

## 2026-12-21 纯观察备用模型链

`533f597` 修复备用步骤及调用 ID 冲突的预检遗漏。显式备用链的 TaskRun、直接父尝试、
路由和提示包、共享预算及证据已接入事件重放。合成 Chat、Responses 连续失败后
Messages 成功；本机 HTTP 回环验证 Chat 503 后切换 Messages 并重开状态。
两次切换的 8 个落盘后报错位置均未多发请求。详见验证计划。
这不是自动路由、跨进程续跑或真实中转验收；工具和修订路径仍待统一。

## 2026-12-21 模型调用账本尾行

已修复 11 月 22 日记录的完整 JSON 缺换行后拼接损坏问题。成功、失败账本均保留原字节，
拒绝向未封口文件追加新记录；单次与显式一次恢复的启动检查在新请求发送前拒绝该历史。
六个离线目标单线程 430 项通过，默认并发库测试 334 项通过，两组有重叠。未修复既有坏数据，
未完成 OS 掉电恢复验收。此前文件锁 `WouldBlock` 本次未复现，原因未确认。

## 2026-12-21 显式一次恢复的任务历史

`loop provider --recover-once` 已接入 TaskRun/Attempt 重放。第一次可恢复错误在退避前
持久化证据及启用的 Token 结算；允许重试时保留失败父项，并独立绑定子尝试。
两次调用 ID 在发送前一起查重。单线程 16 个目标 856 项通过，含三协议合成传输和
四个不确定写入边界。详见验证计划。未发真实请求；不是跨进程续跑。
当时尚未接入的纯观察备用模型见上节。工具、修订路径及真实中转联合验收仍未完成。

## 2026-12-21 单次 Provider 观察的任务历史

普通单次观察已写入 TaskRun、Attempt、路由和提示包绑定、模型步扣账及结果证据。
启用 Token 预算时记录实际返回的用量或未知状态；没有补发请求。成功响应后处理
调用期间排队的暂停或取消，暂停不关闭尝试；非完成决策不虚报任务成功。
三种协议通过本机 HTTP 回环验收。16 个离线目标单线程 921 项通过；此前一次并发
文件锁测试失败，尚未定位。真实中转离线检查仍为 `environment_missing`，未发请求。

下一步仍需多次调用、工具、切换与修订路径的持久预算和尝试历史、受控续跑及真实中转验收。
本次不授予从历史自动恢复执行的权限，不关闭 P1-P4 或 Phase 1。

## 2026-12-21 本地单步观察的任务历史

`loop readonly` 已实际写入 TaskRun、Attempt 和步数消费事件；正常执行含检查点共 10 条。
当前尝试及步数各消耗一次，成功时 TaskRun 版本为 5、验证为 `not_run`。重复身份在
追加前拒绝，不自动发布 State。恢复对账仍要求完整对象相等，仅作诊断。
默认仓库构建目录下的降权探针已修复（`a1576f5`），不要求放宽主目录权限。
库测试和 15 组集成专项共 682 项通过，详见验证计划。未完成全量正式验收。

当时尚未接入 Provider 的模型、工具预算与尝试证据，以及暂停、取消与受控恢复。
单次真实中转验收仍缺启动进程环境中的凭据，离线结果为 `environment_missing`，未联网。

## 2026-12-21 TaskRun / Attempt 重放与恢复诊断

StateStore 支持从显式生命周期事件重建尝试父链、结果、心跳和尝试预算。
恢复 CLI 支持核验精确历史前缀，冷启动报告列出脱敏任务及尝试状态；
私有恢复输入与已投影 run 冲突时不再判为一致。11 组离线专项 180/180 通过。
仍缺控制器统一写入、完整预算进度、取消和阻塞终态接线、受控续跑及真实中转联合验收。
本轮离线凭据检查仍为 `environment_missing`、`network_used=false`，没有发起真实模型调用。

## 2026-12-21 已提交增量复核

提交 `b41c867` 修正候选编译器诊断 span 的嵌套高亮边界，并把来源限制明确写成 advisory；
提交 `1e8a2fc` 保留本地 Markdown 缺链接验证失败原因，即使后续事件、State 投影、Trace 或
RunSummary 收尾失败也同时说明失败阶段；提交 `c55db76` 扩展安装版成功回查，核验 Goal 事件、
State 投影、两条 Trace、Summary 引用和 9 个连续事件序号。`runtime_cli` 单线程 29/29、
P13 CLI 单线程 20 通过、1 ignored，编译器单元 15/15、全目标严格 Clippy 均通过；
工作树和 `c55db76` 提交快照的普通离线安装均退出 0，输出 `local_install=passed`。

P13 整组此前两次单线程各有 1 项不同测试失败；失败用例单独复跑及后续整组均通过，原因未确认，
不视为稳定性问题已关闭。历史双版本校准通过记录见验证计划 V39，本次普通安装未重跑该项。
真实中转凭据检查为 `environment_missing`、`network_used=false`，本轮未发送真实模型请求。
Phase 1 与 P1-P4 联合验收仍未完成。

## 2026-12-18 P13 编译诊断投影增量

固定工具链对已发布候选的失败构建会排空 stderr，最多保留 1 MiB 于进程内解析；仅对完整、受限且
符合 allowlist 的 rustc JSON 输出投影错误码与源码坐标。原始诊断正文不写入回执或 CLI；未知、混合、
截断及超限输出无投影。投影及其普通 SHA-256 仅为可编辑的 advisory metadata，不认证 rustc 来源，
也不授权模型调用、源码发布或反馈修复。独立 P13 审核要求未来消费诊断前由可信持久记录绑定来源。

`empty_sum_model_source_cli` 两次单线程复验各 19 通过、1 失败、1 ignored。
2026-12-21 两个失败用例各自精确复跑通过，整组单线程 20 通过、1 ignored。
`inspect` 及此前 `test_decide` / `test_preflight` 间歇失败原因未查明，稳定性未验收。
另一次双版本安装校准尝试因缺少 `STEERBOX_TEST_INSTALLED_BIN` 未进入用例主体。该切片不连接模型反馈、
不持久化 TaskRun/Attempt 或共享预算，不关闭 P13、P1-P4 联合验收。

## 2026-12-18 V1 Goal 创建证据链

本地 `dev markdown` 入口现先追加完整 `goal_created` EventLog，再创建 loop；
`StateStore::rebuild` 投影并可查询序列化后的 `GoalContract`，并向 TraceStore
写入带 goal/loop 关联的人类可读摘要。成功、验证失败和检查点写前失败路径均有
CLI 回归核对事件顺序及重开状态；Goal 内容冲突/必需字段缺失拒绝，旧格式 State
JSON（没有 `goals` 字段）仍可加载。专项结果见 [V1 验收记录](PHASE_1_VALIDATION_PLAN.md)。

相同 Goal ID 可跨 Loop 复用原合同和创建 trace；合同不匹配时在任何 workspace 修改及新事件前拒绝，
避免把冲突 Goal 写入 append-only EventLog。Goal-only 状态前缀可由显式恢复流程识别；旧 State
缺少新增 `goals` 字段时仍接受严格恢复核验。

该切片只验收本地 Markdown 开发入口，不代表所有 CLI/Provider 都统一创建 Goal，
不提供 GoalRevision 冲突解决或完整跨进程恢复。其他入口的统一状态更新仍未完成。

## 2026-12-18 ApprovalStore A1 特殊路径扩展

在原 A1 限定实现上，公开入口的合成路径矩阵现覆盖 data/lock symlink、父目录
symlink、`..`、hardlink data 与 FIFO data/lock。`approval_store_paths` 6/6、
`approval_store_process` 4/4 通过；详情及 sidecar 行为见
[验证计划](PHASE_1_VALIDATION_PLAN.md) 和 [ApprovalStore I/O 合同](APPROVAL_STORE_IO.md)。
真实降权权限专项仍未验收，State/workspace 替换端及其余 runtime I/O 也未因此关闭；
A1 仍为部分验收，不解除 live 写 CLI 门禁。

## 2026-12-18 安装版 Markdown 追加回环验收增量

工作树模式的 `bash scripts/verify_local_install.sh` 退出码为 0，输出
`local_install=passed`；随后提交 `504996bf6d303e855d9939d4b55ad6de68f693ca` 的
`bash scripts/verify_local_install.sh --committed` 也退出码为 0，输出
`local_install=passed`。独立安装的 CLI 在回环 HTTP 服务停止后，对 OpenAI-compatible Chat、
OpenAI Responses、Anthropic Messages 三种协议分别核验追加成功和写后缺链接失败；
每种场景各恰好一次请求，合计 6 次安装版只读证据回查。追加成功核对完整 artifact，
失败核对 `post_write_verification/missing_local_links`，且安装版查询前后项目工作区保持不变。
工作树和提交版均由测试进程发起合成 localhost 请求，安装版 CLI 只读回查，不代表真实中转或收费 LLM 验收；
P1–P4 联合验收仍未关闭。

## 2026-12-18 P13 发布后原版对照校准

固定 `empty-sum-v1` 新增发布后原版反事实构建、测试审批和双侧回执核验。本轮以临时安装版执行一次获批校准，
原版测试得到 failed/101，发布候选 passed/0，配对核验通过；普通基线 CLI 回归 3 项通过，
严格 Clippy、格式及 diff 检查通过。详细命令与边界见 [V39](PHASE_1_VALIDATION_PLAN.md#v39-2026-12-18-发布后原版对照复验)。

这不是模型在修复前观察到失败并据此修复的真实开发任务，不关闭 P13 闭环或 P1–P4 联合验收。
历史上真实 Chat 与只读工具 live 成功见 [2026-11-25 记录](LIVE_CHAT_READONLY_VALIDATION_2026_11_25.md)；
随后 2026-12-16 的真实追加请求以 authentication 分类失败。本轮再次离线检查为
`environment_missing`、`network_used=false`，尚未使用本轮单次费用授权，不能据此判断上游认证或余额。

## 2026-12-18 Resolved provider 测量事件增量（P12.3）

在 `6ad8b1a` 后，resolved provider call 的 `model_quality_assessed` 事件可带有与实际 `model_call_id` 绑定的 metadata-only 测量：可选 input/output/total/reasoning/cache token、适配器耗时、明确截断和运行内无进展计数。未知仍为 null，不把零当缺失；失败截断只有 typed `OutputTruncated` 才标记 true。122 controller audit、132 binary、47 execution-query 和两项三协议截断/中断回归通过，见 [V34 验收记录](PHASE_1_VALIDATION_PLAN.md#v34-resolved-provider-测量关联质量事件)。

此增量不改变质量判定或路由，不改写 usage/费用账本，也不覆盖普通适配器的测量。P12.3 和 Phase 1 正式验收保持未完成。

## 2026-12-18 项目记忆激活与安装版证据（P3、P1–P4）

`91456b9` 支持宿主显式记录已通过的独立验证、审核发布、激活及按 ID 检索。
验证来源、候选指纹、项目、适用范围和有效期绑定；旧记录无新验证证明时只能重建历史。
先复现跨运行旧句柄重复写入序号 6（预期 7），修复后通过回归。详见
[记忆合同](MEMORY_SCOPE_AND_LIFECYCLE_CONTRACTS.md) 和 [验收记录](PHASE_1_VALIDATION_PLAN.md)。

`1ee2210` 已通过归档离线安装与 12 次终态检查。当前真实中转离线检查仍返回
`environment_missing`、`network_used=false`；未发送请求，P1–P4 联合验收仍未通过。

最新提交 `e8c879a` 的标准归档安装脚本也已通过，覆盖配置初始化、受控草案修改和只读复验等本地合成/loopback 场景；
该运行没有收费调用，也没有包含扩展固定样例校准，详见 [V36](PHASE_1_VALIDATION_PLAN.md#v36-e8c879a-提交版标准离线安装)。

## 2026-12-18 运行内工作记忆可见性（P3）

宿主可按当前运行查询最近 32 步的来源序号，项目候选仍单独查询。先复现合法 JSONL
丢失一条已确认尾记录未被拒绝，随后补入句柄水位检查。另覆盖同一步跨 Attempt 错配、
运行标识冲突、暂停、重复启动及截断。工作记忆 6 项、候选领域 26 项、候选存储 20 项、
控制器 65 项通过。只关闭可见性定义，长期记忆、PolicyGate 和跨进程恢复未整体验收。

## 2026-12-18 私有 transcript 引用核验（P3 T1）

在 11 月 9 日写入基础上新增显式同步签发和只读核验，详见 `PRIVATE_TRANSCRIPT_STORE.md`。
部分写入或同步失败不签发。回归先复现尾行位置数组被错误接受，修复后要求记录和
entry 均为具名对象。离线 writer 单测 17 项、原存储集成 17 项、新核验集成 7 项通过。
未接入真实模型或自动正文采集；进程内引用不能承担跨重启恢复，运行时接线仍未验收。

## 2026-12-17 构建未完成回执与交付 Token 计量

提交 `0ca45cd` 为 empty-sum 构建、测试执行不确定和功能测试失败添加 metadata-only 的明确未完成原因；
`b627139` 补充 `build_uncertain` 持久回执回归及验收说明。构建回执记录包装阶段及非零退出码，
不推断候选源码错误，也不保存编译器正文。相关单测和 CLI 目标通过。

提交 `48b7e0f` 按任务和模型累计同一调用中可信配对的输入、输出 Token，并在只读交付报告中提供
计量覆盖及每份验收交付的 Token 比值。已落账的失败调用计入；显式零值与缺失计量分开。
金额完整性和 Token 完整性分别判定。报告注明 JSON 增量兼容变化、调用未落账和 Attempt 重试归因边界。

以上源码通过全量离线测试 131 个测试目标、2,390 项通过、0 失败/忽略，严格 all-targets Clippy、
格式及 diff 检查。提交版隔离安装脚本在 `48b7e0f` 快照通过，合成模型来源、独立构建和测试均通过。
此证据不包含收费模型调用或真实模型自主开发；P13 四项及包 1–4 联合验收仍未关闭。
此前观察到的 `build_decide` 间歇失败根因仍待捕获。此增量不减少 Phase 1 顶层待办计数。

## 2026-12-17 P11 失败工具经验候选

对已持久化的只读工具失败，调用 `ReadOnlyLoopController::recipe_candidate_for_failure(event_id)`，
或在控制器退出后用 `recipe_candidate::project_recipe_candidate(events_path, scope, event_id)`
显式重建项目内的低置信度待审候选。新请求和失败事件写入实际 Task 身份及步骤、配方引用。
查询核对请求序号与工具调用 ID、失败事件与 LessonCandidate、运行及 Attempt 身份，
不复制工具参数、输出或错误正文。旧记录缺少必要身份时拒绝生成，不回填。
只校验日志内部一致性，不证明记录来自可信注册表快照或完整 Attempt 生命周期。
此入口不会自动注册、执行或晋升为已验证配方，也不关闭交付包 6。

## 2026-12-17 安装版离线复验

提交 `21c81e9` 的安装版通过工具发现、初始化防覆盖、中转 profile 导入、发送前取消零调用、
受限 Markdown 编辑与验证、源码发布的错误审批及重放拒绝。跨协议草稿修正合成测试报告 6 次交付核对通过。
本轮未运行可选的独立构建与功能测试校准。真实中转的独立离线检查仍返回 `credential=missing`，
本轮未发起收费请求。交付包 1 至 4 的真实开发任务联合验收仍未通过。

## 2026-12-17 P11 安全引用指南

工具注册表和 CLI 可以按精确 ID 读取 `shell-safe-quoting` v1。查询只返回内置说明和固定示例，
无需项目配置。Unix 测试先核验每个示例只含预期的字面参数表达式，再逐字节回读参数和后续哨兵。
工具列表及四种人工控制模式下的 shell 拒绝行为保持不变。执行器 20 项、策略 17 项和查询 CLI 4 项通过。
此项仅覆盖引用指南，失败调用的经验候选另行验收。

## 2026-12-17 失败反思摘要 builder

新增公开 `reflection_summary` 模块，从调用方提供的完整 EventLog 快照生成 metadata-only 失败摘要，
仅保存 project/goal/loop/task/attempt 身份、终态序号、失败与验证事件序号及固定摘要码，不复制错误正文或原始事件 ID。
builder 校验全日志序号连续、作用域事件身份、唯一 running `loop_started`、同一初始 Attempt 和唯一失败终态；
验证阶段 `model_action_failed` 同时列为失败与验证证据。fallback、recovery、effect upgrade 与 Markdown draft switch
在当前缺少可验证持久 Attempt lineage 时明确拒绝。终止原因保持 `Unknown`，不将同一 Attempt 中的任一操作失败推断为 loop 终止原因。
独立审核修正验证失败引用遗漏与未识别 Attempt 转换；CLI
`steerbox execution reflection <config.json> <goal_id> <loop_run_id> <task_run_id>`
使用受限、无创建的配置与日志读取器，缺失/不完整日志固定报错，不输出正文或路径。
21 项 `reflection_summary` 专项测试通过，覆盖 builder 与 CLI。有效空日志和未知目标返回 `execution_not_found`，
已知未失败目标返回 `no_failure_summary`，避免用一个 `null` 混淆状态。失败运行尚未自动生成或持久化摘要，
因此 P6 reflection summary 正式验收仍未完成；不能把手动查询入口等同自动 reflection 生命周期。

## 2026-12-17 源码发布后的状态投影

`dev apply-source` 与共享发布路径的 `apply-source-set` 在运行写锁内，执行后从 EventLog 重建并持久化 StateStore。
成功回执新增 `state_projection`，取值为 `updated` 或 `failed_or_uncertain`。发布和字节回读已成功但投影失败时仍返回成功回执，
避免一次性发布因非零退出被调用方重试；原审批保持已消费。停止与投影同时失败时返回固定诊断，并保留原停止原因。
`source_patch_apply_cli` 串行 68 项通过，覆盖投影失败不重放写入及停止原因保留；本轮单独文件格式检查与 `git diff --check` 通过。
这只是源码发布入口的局部收尾，未建立统一投影接线、崩溃期间可见状态或跨进程恢复，P3 current-state update 继续未完成。

## 2026-12-17 本地循环失败后的状态投影

`loop readonly` 与 `loop fixture` 在控制器返回后持有运行写锁，从已记录的事件重建并发布状态投影。
首条进度输出失败的 Linux 回归覆盖两个入口，核对失败终态、磁盘投影和失败退出码；
阻止投影发布时，事件日志仍保留失败终态，CLI 保留原执行错误并附加固定投影失败提示。
逐事件投影、后续步骤的进度输出故障回归和跨进程恢复仍待验收。

`dev markdown` 复用同一收尾。写前检查点失败时，README 字节保持不变，已记录的运行和步骤投影为
`Running`，表示日志尚无终态。若投影发布也失败，检查点错误仍是主诊断。
写后副作用账本失败时，已发布的 README 字节保留，状态投影仍反映已记录的事件。
`runtime_cli`、`local_run_identity` 和 `recovery_rebuild_cli` 共 48 项定向测试通过。

## 2026-12-17 MemoryRecord/MemoryPromotion v1 schema

新增 project-scoped `MemoryRecord` 与 `MemoryPromotion` 序列化类型及局部校验，
从 crate 公开导出。校验覆盖未知字段/版本、project 可见性与引用边界、脱敏且有界的 UTF-8 摘要及摘要 hash、
artifact hash 形状、验证事件的 support 引用形状、UTC 时间顺序、环境指纹组合和 promotion 基本形状。
`cargo test --locked --offline --test memory_record_contracts` 的 11 项通过；
`cargo clippy --locked --offline --test memory_record_contracts -- -D warnings`、
`cargo fmt --check` 与 `git diff --check` 通过。此 schema 不解析 EventLog/artifact，
不证明来源真实性或授权，不创建 MemoryRecord，不接入检索激活/lifecycle 投影，也不关闭记忆闭环验收。

## 2026-12-17 P3 持久状态与 SQLite 清单差异

当前 `EventLog` 以 JSONL 保存事实，`StateStore` 从事件重建并以 JSON 持久化；若干 CLI 在执行结束后写入投影。
尚未找到把每次事件 append 统一接入 current-state 投影的实现，也未完成崩溃期间的实时状态可见性验收。
与此同时，TODO 仍列出 `events.sqlite` / `state.sqlite` 初始化，而 Contracts 与实施范围把 StateStore 定义为可重建 JSON 投影、
EventLog 定义为 append-only JSONL。该 SQLite 与 JSON 架构差异尚无已验证的裁决；两项 SQLite 和统一 current-state update
继续保持未完成，Phase 1 验收不得把 JSON 文件存在视作 SQLite 条目已完成，也不得在未裁定前径自启动数据库迁移。

## 2026-12-17 提交版隔离安装复验

主代理对提交 `5be1891` 执行 `bash scripts/verify_local_install.sh --committed`，退出码 0，
输出 `local_install=passed`。脚本从本地提交归档构建，并验证初始化、防覆盖、中转 profile 导入与预检、
合成凭据离线检查、发送前取消零调用、受限 Markdown 与源码提案安装版边界。
构建提示 Cargo.lock 中若干锁定包已 yanked，但离线锁定构建成功。此验收不联网、不调用收费模型，
不能替代真实中转成功调用、模型驱动开发任务或完整 P1–P4 联合验收。

随后用刚构建的当前仓库二进制执行 `config check-credential`，目标为
`/temp/steerbox/llm-check-20261123/config.json` 中的 `deepseek-v4.1-flash-1017`；
输出 `{"credential":"missing","network_used":false}`，退出码 1。命令不显示配置正文或凭据，
未构造 provider transport、未联网。收费模型验收因此没有发起，本地配置文件虽存在但当前无可解析凭据。

## 2026-12-17 固定样例现场核对与观察命令运行态

提交 `ba4f1bb` 的只读查询 `inspect-empty-sum` 重核当前发布意图、一次性构建/测试审批、隔离产物和终态回执；
它不执行程序、不消费审批，且仅覆盖固定配方。回归涵盖结果摘要错配、丢失/未消费审批、
互斥损坏终态、构建与测试审批时间倒置、不确定诊断字段非法及将修复版通过结果移植到仅注释版。
检查器不保留原始测试输出，只能核对 transcript 摘要格式；动态候选不能由源码摘要推断行为。
不能把此查询当作独立验收方的结论或真实模型自主开发证据。

提交 `c2ffce6` 在 provider CLI 首次 Loop Started 后、原控制命令及预算/步骤处理前尽力发布运行状态。
独立复审确认不扩展公共进度接口，也不扩大最后一次发送前取消窗口；合成测试覆盖等待期间可见、
取消零发送、投影故障收尾修复及原有调用账本/错误语义。该切片不代表所有 CLI 实时投影或崩溃恢复。

启动投影复用 EventLog 封口与序号检查，不创建缺失文件。相关库回归和 provider CLI 15 项均通过。
首次双线程全量 2,393 项通过、2 项失败：两个非校准候选在测试执行命令退出 1 且无 JSON，
尚未到达新增结果核对。加入脱敏阶段诊断后，双线程复跑两项及完整 CLI 目标 16 项均通过；
该次失败的具体原因未确认。真实中转离线检查仍为 `credential=missing`，无收费请求。

第二次全量离线测试（`--no-fail-fast -- --test-threads=2`）退出 0；严格 all-targets Clippy、
格式及 diff 检查均通过。对同一提交 `ba4f1bb` 的隔离安装执行：

```sh
bash scripts/verify_local_install.sh --committed --authorize-build once --authorize-tests once --authorize-model-source once
```

首次安装版合成提案测试中，修复版核对通过，随后注释版在 `stage=inspect` 退出 1、stdout 为空，
脚本退出 101。相同提交和命令复跑退出 0（`local_install=passed`），覆盖两种功能结论、
重放拒绝、合成交付成本与 6 次跨协议草稿交付。未确认首次查询失败原因，也未证明它与前述
测试执行阶段失败同源。两次均未调用真实模型，P13 及包 1–4 联合验收保持未完成。

## 2026-12-17 固定测试诊断与当前全量复验

固定测试执行器现在把阶段、失败类别、退出码/信号、errno 和输出字节数写入不确定回执，
不持久化命令输出正文；安全隔离、检查器、五项探针、批准消费与失败不重试保持不变。
独立静态审核未见门禁放宽。新诊断回归所在库目标 30 项通过；CLI 目标一次 15 项运行中
`model_fixed_and_comment_run_isolated_build_and_test_once` 在通用 `success()` 断言失败，
没有进入新增的执行器失败诊断。随后目标单项重跑通过，全量复验 `cargo test --locked --offline
--target-dir /tmp/steerbox-phase1-20261217 -j 2 --tests --no-fail-fast --quiet` 退出 0。
严格全目标 Clippy 与格式检查也通过。由于本轮仍复现过波动，且失败发生于诊断覆盖范围之前，
根因仍未知；后续需给 CLI 各审批/阶段命令补充安全的阶段上下文，不能把全量一次通过当作根因修复。

之后为 CLI 合成命令失败增加固定阶段标签和退出码/输出字节计数，不输出完整子进程输出。
目标单项与串行 CLI 目标 15 项再次通过。该补充缩小未来失败定位范围，但未捕获到失败现场，
因此尚未证明它定位或修复了任何根因。

## 2026-12-17 副作用事件定义

执行离线 `cargo test --locked --offline --target-dir /tmp/steerbox-phase1-20261217 -j 2 --test side_effect_contracts --test audit_store --test domain_contracts`，
18 + 14 + 27 项通过。覆盖信封与副作用身份错配、未知字段、旧账本及脱敏边界。
新旧记录共用状态解析，不改变历史存储格式。此项仅完成 P2 事件定义，不关闭 P8 状态机和恢复验收。

## 2026-12-17 项目与任务依赖契约复核

从 `1f41bfc` 加本批暂存的领域对象、测试与契约导出隔离快照，执行
`cargo test --locked --offline --target-dir /tmp/steerbox-phase1-20261217 -j 2 --test domain_contracts --test project_contracts`，
27 + 7 项通过，格式检查通过。覆盖 Portfolio 成员一致性、跨项目和缺失端点拒绝、五种依赖类型、
自定义 Task 分类与旧快照。预算内部结构仍为不透明值，此项不验收预算执行、持久化或调度。

此前工作树全量 `--tests --no-fail-fast` 复跑退出 101：库测试 288 通过、1 失败，
`missing_source_binding_on_one_publication_event_is_rejected` 在构造发布样例时停止，
尚未执行目标断言。该项单独复跑通过。另一次 `model_fixed_and_comment_run_isolated_build_and_test_once`
出现固定测试不可用，后续单项和本次全量中的 CLI 目标通过。两处根因均未确认；
下文较早的全量通过记录不代表当前已消除波动。

## 2026-12-17 模型来源固定构建与独立功能测试

已验证模型来源的 `apply-source-set` 发布可进入固定构建和独立测试审批。校准候选使用
`empty-sum-v1:build:3`，其它已验证模型候选使用 `build:4` 和
`artifact_policy=local_build_receipt`；人工路径仍限于校准候选。动态候选由本地构建器回读
检查程序与探针的实际字节、摘要和大小，测试前重新核验来源、审批与记录链。

本轮主代理实际运行 `empty_sum_model_source_cli` 13 项、库内 finalization 故障注入 11 项、
`project_contracts` 7 项，均通过；`cargo fmt --all -- --check` 和本轮目标文件
`git diff --check` 通过。编译器测试覆盖非校准候选成功构建、固定输入漂移拒绝、checks/probe
编译失败不运行残留且不重试；CLI 覆盖候选功能成功/失败、语法错误、回执与产物漂移及重放拒绝。
finalization 测试覆盖 pending/built 写入、文件同步、目录同步失败和目录替换等注入边界。

随后全量 `cargo test --locked --offline --target-dir /tmp/steerbox-phase1-20261217 -j 2 --tests`
及 `cargo clippy --locked --offline --target-dir /tmp/steerbox-phase1-20261217 -j 2 --all-targets -- -D warnings`
均退出 0；新增候选 CLI 目标 14 项通过。较早一次全量测试曾有单项失败，单项复跑通过，
本次全量复验未重现；该历史波动仍需在后续 CI 中观察。

故障注入仅验证代码对模拟 I/O 故障的处理，不等于真实断电或 WSL2 崩溃演练。该动态路径
仍依赖可信本地存储、工具链和独占运行目录，不防御同 UID 有权限者联合改写记录与产物；
资源限额是进程级，固定探针只覆盖有限输入，编译诊断尚未进入模型修正流程。本交付不证明
真实模型自主开发、通用 P13 任务或完整崩溃恢复验收。

## 2026-12-17 源码来源与发布容量集成复核

发布启动前、审批前、写入前及完成边界已接入恢复日志容量检查。事件预留按阶段为
`10 / 9 / 8 / 5 / 2`，包含回读事件完整写入但同步失败后仍需记录的失败尾部。
命令处理先捕获 pending 批次，再检查并消费同一批次；检查期间的新命令保留待处理。
校验覆盖记录数、字节数、单行上限、追加边界及连续事件序号。该检查不构成跨文件原子预留，
其它独立审计写入者仍可能增长日志；受控发布继续要求独占工作区。

来源链校验同时核对 producer 的 aggregate、correlation、运行身份和已提供的生命周期状态。
主代理在当前工作树复跑库测试 273 项、发布 CLI 66 项及来源提案、控制器、命令收件箱和计划失败相关目标，
命令退出 0。库回归包含时间逆序拒绝，容量失败尾部由合成事件覆盖，尚未在完整发布流程中注入真实同步失败。
此前一次全量测试中 `legacy_publications_without_source_metadata_remain_verifiable` 曾失败；
后续专项和重复运行通过，根因仍未捕获，已增加仅含事件身份及时间的失败诊断，不能据重跑通过宣称修复。

随后将 HEAD 与这批暂存改动导出到 `/tmp/steerbox-source-review-20261217`，
排除尚未交付的模型来源构建改动和其它工作区文件。主代理执行全量离线测试，退出 0，
其中库测试 272 项、二进制单测 127 项、发布 CLI 66 项通过；全目标严格 Clippy 与格式检查通过。
首轮归档副本缺少 `.git`，导致 `git_status_recipe_executes_fixed_read_only_command` 失败；
仅在临时副本初始化 Git 后重新执行全量测试，未改变测试或生产代码。
复验命令与环境见[验证计划](PHASE_1_VALIDATION_PLAN.md#受控源码发布与对账)。

模型来源发布接入固定构建流程的验证见上节，不代表通用候选或真实模型自主修复已验收。
P13 的真实自主定位、功能验证和失败指导修正仍未关闭。

## 2026-12-17 离线凭据可用性诊断复核

新增 `config check-credential <config.json> <model_id>`，按唯一的本地模型 ID 使用环境凭据解析器检查 `env:NAME` 引用，
固定输出 `ready`、`missing`、`rejected` 或 `unavailable` 及 `network_used:false`；只有 `ready` 返回 0，其余返回 1。
该入口不构造 provider transport、不联网、不写运行历史，且不验证中转站认证、余额或模型可用性。
真实 provider 调用仍默认拒绝解析凭据，需显式传 `--credential-source env`。本轮复跑 `cargo test --locked --offline -j 2 --test credential_check_cli`，
5 项通过；`cargo fmt --all -- --check` 与 `git diff --check` 通过。对 `/temp/steerbox/llm-check-20261123/config.json` 中的
`deepseek-v4.1-flash-1017` 执行离线诊断，结果为 `credential=missing`、`network_used=false`、退出码 1。
本轮没有发起真实模型请求。凭据诊断已提交为 `88fb03b`；隔离副本复核二进制单测 127 项、CLI 集成 5 项及全目标严格 Clippy 通过。
容量检查的后续实现与边界见上节。收费测试已获用户授权，当前进程凭据仍缺失，
收费中转验收仍未通过，实际费用未查询。

## 2026-12-16 真实中转追加验收未通过

使用现有中转 profile 和 `deepseek-v4.1-flash-1017`，对 `/tmp/steerbox-live-acceptance-20261216/README.md`
发起一次 `provider-markdown --append-only once`。离线预检通过；正式调用记录为一笔
`model_call_started` 后接 `model_call_failed`，安全分类为 `authentication`，TaskRun
`task-live-20261216-01` 以 `failed` 结束（事件序号 131–137）。未启用重试、备用模型、反馈或修正。
这证明本次执行未成功，不足以确认请求是否到达上游或是否计费。

调用对账为 0 成功、1 失败、1 笔未定价；输入/输出用量、缓存用量及本地估价均未知。
中转账单尚未核实，因此实际花费未知。合成 README 的执行后 SHA-256 为
`b612994e4efa21c4039f8902f2eabaf4bb455803dd583b39383ecc5c38b3ce88`，与已知初始内容一致；
执行事件中没有工具动作或文件写入。不得将此次失败算作真实 LLM 开发任务验收通过。

## 2026-12-16 源码提案发布来源绑定

`review-source-set` 与 `apply-source-set` 现要求明确选择已验证模型提案或 `--unbound-manual`。
模型来源路径重新核对 Project/Loop/TaskRun/Attempt、模型调用及已完成事件、授权引用和私有原始决策摘要，
并将来源身份纳入一次性审批摘要；发布事件和回执记录来源 metadata。错配、候选更换、审核后事件或提案漂移、
授权变化和审批重放均有负向回归。失败模型调用后再发起请求不能被认作有效来源，正常的连续成功请求仍允许。

发布后的 `verify-source` 和恢复对账共用审批摘要及提案历史校验。发布完成后无需保留私有提案即可复验，
原始回执与任一发布事件的来源错配均会拒绝。专项复跑库测试 259 项、`source_patch_apply_cli` 60 项、
`source_proposal_set_cli` 3 项通过。仍不证明真实模型自主定位、修复、功能测试或中转上游身份。
事件日志 advisory lock 仅协调遵守同一锁协议的本地进程，不防同 UID 有权限者绕过锁直接改写；
该威胁模型边界已记录于 Contracts 和 README。

## 2026-12-16 子代理交付冷启动核对

`agent inbox <config.json>` 只读列出已提交但未由 Main 验收的 `result_ready`／`received` 委托；
暂停、审批等待、取消与副作用未知仍带状态提示。缺失/损坏快照报错，不返回伪空队列；
结果与审批引用、账户及供应商字段不进入该投影。此入口帮助重启后找回待审工作，
不证明产物有效、不授予重派或执行权限，也不关闭统一恢复验收。

子进程强杀及重复冷启动报告覆盖三种交付阶段；监管存储和冷启动专项分别 16 项通过。
复验命令见[验证计划](PHASE_1_VALIDATION_PLAN.md#非正常退出后的只读核对)。

## 2026-12-16 P13 摘要绑定源码搜索

独立源码提案库入口现在允许模型对调用者预授权清单中的一个文件，提交固定字符串查询和对应 SHA-256；
本地先按摘要重新读取同一文件字节，再输出最多 12 条、每条最多 512 字节的匹配片段。
搜索经同路径、同摘要的 verifier 记录；搜索后仍须重新读取同一文件，才能提出绑定该文件版本的提案。
无写入、shell、构建或测试授权。普通 `provider-readonly` 未增加源码搜索，目录递归搜索也未实现。

`tests/readonly_provider_loop.rs` 42 项与 `tests/tool_executor.rs` 20 项通过；覆盖 OpenAI-compatible/Anthropic
合成传输成功链、错误路径/摘要/查询拒绝、搜索后未读/错读拒绝、源文件不变、命中和行片段边界及 Unicode。
独立审查发现省略号可能使片段超过 512 字节，现已从总预算中扣除前后标记，并将回归改为同时覆盖两侧截断。
全量离线 `cargo test --offline --locked --target-dir /tmp/steerbox-phase1-p13-20261216 --jobs 1 --quiet --no-fail-fast -- --test-threads=1`
退出 0；加强边界用例后，以上两个专项分别重跑为 42/20 项通过。全目标严格 Clippy、fmt 与 `git diff --check` 通过。
这是本地控制与合成传输证据，不证明真实模型自主搜索定位、修复、测试失败后校准或真实账单；P13 正式验收仍未关闭。

新增 CLI 处理函数级回归 `real_http_source_proposal_cli_searches_then_reads_before_proposing`
在 Chat、Responses、Messages 三协议下依次验证 `rg_fixed`、同文件 `read_file` 与私有提案，核对调用授权、工具事件、用量计数、源码不进入首轮请求、持久化记录无正文、提案按原始决策字节交付，以及工作区内容、inode、修改时间和权限不变。
独立审核后补齐权限与源码片段泄漏断言；提交 `8c3233b`。本地离线全量 Cargo 测试退出 0（库 258 项、二进制 124 项及所有集成目标均通过），格式与差异检查通过。
测试直接调用 CLI 处理函数并注入合成凭据和本机 HTTP 响应，不是子进程 CLI 或真实中转验收，也不证明模型提出的功能修改已被发布及测试。

## 2026-12-16 独立源码提案命令

[使用流程](../README.md#授权生成源码提案) 将离线授权摘要校验、限定读取和私有提案交付接入 CLI。
此入口与通用只读命令分离，不批准写入、构建或测试。后文“正式 CLI 拒绝源码”描述当时的版本。
[专项验证](PHASE_1_VALIDATION_PLAN.md#独立源码提案命令) 覆盖离线授权范围、三协议回环、身份/用量拒绝、
崩溃暂存及安装版无授权拒绝。末轮模型、步骤、循环三个完成通知分别强杀，均保留私有原文和两笔用量；
[新进程核对](CRASH_RECOVERY_BOUNDARIES.md#源码提案断点核对)不等于自动续跑或宿主掉电验收。
工作树全量测试 121 组、2,171 项通过，无失败、忽略或过滤。默认构建目录下只读降权探针无法启动，
改用可穿越的独立临时 target 目录复跑全量，未改家目录或测试权限要求。严格全目标 Clippy、
格式检查和本地安装脚本通过。未进行收费调用。模型身份是中转自报，
不能确认真实上游；真实自主定位、修正和联合交付仍待验收。

独立提案命令初版仅验证私有文件，后续发布审批与执行的来源校验见上文“源码提案发布来源绑定”。

## 2026-12-16 无预保存的只读冷启动报告

[recovery report](CRASH_RECOVERY_BOUNDARIES.md) 可从九个运行来源核对已落盘的进度和未决操作。
合成进程强杀后，无状态快照仍能看到未结算模型请求和待处理暂停；不会重发。独立审核发现
写工具已完成却缺少副作用记录时曾返回 0，已复现并加入同一操作及跨循环错配校验。
提交前 11 项 CLI 测试及另 6 组共 434 项测试通过，全目标严格 Clippy 通过。
本次仅完成诊断，不关闭统一恢复、持久派单、预算接续、自动接管或宿主断电验收。

## 2026-12-16 独立固定样例测试与冷启动恢复边界

`e1c6e95` 增加了独立的一次性测试审批、隔离执行和五项数值探针。安装校准使用合成固定样例，
同时验证参考修复通过、注释版以内部退出 101 复现缺陷，并确认一次批准不能重放。
校准还注入产物字节改变、截断计划记录、以及已消费后测试目录缺失；预检、申请、批准与执行均拒绝，
拒绝前后账本、事件和运行证据不变。从该提交运行
`bash scripts/verify_local_install.sh --committed --authorize-build once --authorize-tests once`，
退出 0，输出 `empty_sum_test_faults=passed`、`empty_sum_product_test=passed` 和 `local_install=passed`。
安装时 Cargo 对四个锁定依赖版本给出 yanked 警告，未改锁文件。这不是 LLM 自主修复验收。

提交前离线专项 10 组 375 项、恢复相关 10 组 139 项、严格 all-target Clippy、格式与 diff 检查通过。
恢复专项首次以 root 直接运行降权权限测试时失败，因为测试临时目录为 0700；在隔离临时目录
增加路径穿越权限后，同一测试集通过，并已恢复 0700。此环境权限修正不进入仓库。

重启后在 `3daeb0e` 上运行 `git fsck --full --no-dangling` 通过，未发现未合并索引、遗留 Git 锁、
跟踪文件丢失或空源码文件。旧的临时构建目录不存在，两个在途子代理句柄查询返回 not_found；
在新目录重编，按原 ID 恢复委派并收回结果。此前两份未跟踪的 Rust 源码仍在磁盘上。
这是仓库检查，不证明未落盘内容可找回，也不是宿主掉电或文件系统持久性演练。

**仍未通过**：无预先保存的任务冷启动对账、子任务恢复协调、未知费用和暂停的统一恢复门禁、
通用模型自主修改与失败修复、真实 LLM 第三方中转任务、完整 P1-P6 验收。参见
[崩溃恢复边界](CRASH_RECOVERY_BOUNDARIES.md) 和 [Phase 1 待办](PHASE_1_TODO.md)。

## 2026-12-16 安装版隔离构建与取消验证

`0367632` 的 [dev build-empty-sum](PHASE_1_VALIDATION_PLAN.md#产品内固定构建) 直接使用复核过的源码快照，
消费本次一次性批准，分别隔离编译测试程序和数值探针。提交前离线专项 10 组共 369 项通过，格式和全目标 Clippy 通过。
工作树一轮校准在修改脚本后、重新编译前被预检拒绝。重编后通过。

从该提交执行 `bash scripts/verify_local_install.sh --committed --authorize-build once --authorize-tests once`，
退出码 0，`local_install=passed`、`empty_sum_product_build=passed input=synthetic tests_run=false replay=rejected`。
安装脚本核对两个产物及三份构建记录，原键及另一获批键重放均被拒绝，后一批准未消费。仅验证固定手写补丁；
产品内测试批准、独立执行和判定、中断后人工对账、真实模型自主修复尚未验收。

`2d695b7` 的[备用传输取消回归](../tests/provider_fallback_run.rs)在首笔合成 Chat 503 返回前提交取消。
只有首笔传输发生，重建状态为已取消，首笔用量未知，关联的合成费用 37 纳美元仍计入任务。

## 2026-12-16 固定样例构建审批

`3342457` 的[构建审批 CLI](PHASE_1_VALIDATION_PLAN.md#构建审批-cli)支持登记、一次批准或拒绝。登记和决定复用发布复验的锁与账本身份。
提交前离线专项 9 组共 354 项通过，格式和全目标 Clippy 检查通过。覆盖通用入口绕过、异常时间、账本消失或同内容替换、追加超过复验容量。

从该提交执行 `bash scripts/verify_local_install.sh --committed --authorize-build once --authorize-tests once`，退出码 0，
`local_install=passed`、`installed_sum_delivery=passed billing=synthetic`。原版、注释版和参考修复版的外部测试退出码分别为 101、101、0。
外部校准结束后，安装版对同一参考修复分别登记两项申请，拒绝一项、一次批准另一项，返回 `empty_sum_build_approval=passed input=synthetic build_run=false tests_run=false`。
批准仍未消费。产品内构建、独立测试授权和执行、异常中断对账及模型自主修复仍待验收。

## 2026-12-16 固定样例构建预检

`db434f3` 增加[只读构建预检](PHASE_1_VALIDATION_PLAN.md#固定源码隔离校准)。
提交前库、源码发布及预览测试分别通过 221、40、3 项，全目标 Clippy 及格式检查通过。
从该提交执行 `bash scripts/verify_local_install.sh --committed --authorize-build once --authorize-tests once`，
退出码 0，`local_install=passed`。安装版的两份发布意图经脚本独立复算，原版、仅注释版及参考修复版
的测试退出码分别为 101、101、0，`installed_sum_delivery=passed billing=synthetic`。
预检本身没有授权或启动构建，隔离执行仍由校准脚本承担；模型自主交付数为 0。

## 2026-12-16 已发布源码只读复验

[单文件与整组复验](../README.md#只读复验已发布的源码)核对选定发布的事件、已消费的一次性审批、工作区身份和当前文件。
成功返回原验证事件引用和 `tests_run=false`。字节相等不能证明最后写入者或功能正确。

- 提交 `8522363` 前的工作树全量离线测试 119 组、2,078 项通过，0 失败、0 忽略。格式和全目标 Clippy 检查通过。
- 从该提交执行 `bash scripts/verify_local_install.sh --committed --authorize-build once --authorize-tests once`，
  退出码 0，`local_install=passed`。安装版分别复验单文件和整组发布，目标变化时拒绝；运行历史和工作区内容保持不变。
  固定样例仍为手写补丁，`empty_sum_calibration=passed autonomous_deliveries=0`，计费数据为合成数据。

## 2026-12-16 进程外数值核对

[固定源码校准](PHASE_1_VALIDATION_PLAN.md#固定源码隔离校准)在保留原测试的同时独立核对五组输入。
工作树调试版 CLI 验证三份固定样例：原版和仅注释版均在空输入触发 panic，参考修复五项返回值正确。
判定器的合成用例覆盖伪造测试输出、错误数值和整组漏项。补丁仍为手写，尚未验收模型自主修复。
主代理在本地提交 `00d168f` 上对**手写样例**执行 `bash scripts/verify_local_install.sh --committed --authorize-build once --authorize-tests once`，
退出码为 `0`。离线合成校准输出 `empty_sum_oracle=passed input=synthetic`，三份证据均复算通过，最终输出 `local_install=passed`。

## 2026-12-16 发布证据与隔离校准

`196b8c9` 对应的开发批次全量离线测试 119 组 2,059 项通过，0 失败、0 忽略。人工介入扩展后另跑
4 组专项 80 项通过，格式和 Clippy 检查通过。新增[发布证据核验](../scripts/check_empty_sum_publication.sh)后，
用本地调试版 CLI 运行[隔离校准](PHASE_1_VALIDATION_PLAN.md#固定源码隔离校准)：原始和仅注释版均仅空输入失败，
参考修复五项通过。补丁仍由脚本提供，自主交付数为零。
主代理从提交 `c576fe0` 执行 `bash scripts/verify_local_install.sh --committed --authorize-build once --authorize-tests once`，退出码为 0。
离线合成校准输出 `empty_sum_publication=passed input=synthetic`，原版、仅注释版和参考修复版的测试退出码依次为 `101`、`101`、`0`。
安装验证另输出 `installed_sum_delivery=passed billing=synthetic`、`installed_draft_delivery=passed` 和 `local_install=passed`。

## 2026-12-16 受限读取与提案

库入口 [prepare_source_proposal](../src/provider_runner/readonly.rs) 在同一次前台运行中接通读取、同文件验证和单个替换提案。
模型只可提议修改上次读验通过的文件。原始决策仅通过私有结果接口返回，不写入事件和调用日志。
循环结束通知后再校验工作区和整组版本；若文件发生变化，拒绝交付，保留已有终态和用量。
因此 `loop_completed` 不能证明提案已交付。发布仍要单独审批，字节回读不能证明功能正确。
本批使用合成传输，正式 CLI 和内置凭据执行入口仍拒绝源码请求。真实模型自主定位和修复尚未验收。

## 2026-12-16 发布事件回执与整组提案核对

`d2dbcc6` 的安装版通过 `bash scripts/verify_local_install.sh --committed`。合成源码预检成功，
同参数正式执行拒绝，运行目录和工作区未变化。单文件及整组回执携带实际验证事件 ID 和序号，
与持久化事件逐项核对，跨运行同名事件使用各自的 ID。

该批工作树首次全量测试中，降权子进程启动仓库内的 CLI 时报告权限不足。保留原降权测试，
改用可遍历的外置构建目录执行 `cargo test --offline --locked --jobs 2 --target-dir <外置目录> --quiet --no-fail-fast -- --test-threads=1`，
119 组共 2,044 项通过，0 失败、0 忽略。扩展验证事件序号耗尽场景后单独复跑发布 CLI 16 项通过。

后续库入口 `review_scoped_provider_response` 复用生成完整性和用量检查，按原始决策复核整组版本。
提案相关 3 组 20 项及单文件协议回环 1 项另测通过。该批次仅验证单次响应的复核。

## 2026-12-16 源码只读检查

[离线预检](../README.md#离线预检源码读取)绑定供应商与文件版本。实际 CLI 和内置凭据解析执行入口仍拒绝源码检查。
宿主显式注入传输时可执行读取，本轮仅使用合成传输。模型或步骤的末次进度通知后，在循环成功前重新核对授权版本。
模型动作指纹改用摘要，旧恢复记录仍须保护，见[恢复输入契约](RECOVERY_INPUT_CONTRACT.md)。
预检或只读完成均不构成模型自主提案、修改和独立功能验证。

## 2026-12-16 整组版本审批

[`dev apply-source-set`](../README.md#本地批准一次源码写入) 使用绑定项目、运行键、工作区、原文集合和候选版本的批准摘要。
写入前后复核整组，只发布一个文件。工作树离线复跑源码提案、预览、发布、恢复与控制器快照共 8 组 122 项通过；
另有库内 `source_patch` 相关 10 项通过。独占工作区仍是前提，回读通过不计为功能测试通过。
提交 `6e1ebd6` 运行 `bash scripts/verify_local_install.sh --committed` 通过，
返回 `source_apply_set=passed wrong_run_key=rejected bytes_verified=true tests_run=false` 和 `local_install=passed`。

恢复检查在显式挂载审批账本时核对已消费批准。仅凭事件无法区分旧单文件历史和同时丢失两个整组摘要的历史，
不能证明已获得整组批准，也不授权续跑。

## 2026-12-16 任务重试与人工等待恢复

`c89da02` 对应[能力复审 1.5、1.6](AGENT_CORE_CAPABILITY_BASELINE.md#复审记录)。带编号的看板历史在人工等待后恢复时，
同一运行必须使用新尝试。任务重新排队后保留策略阻断和历史证据，重新进入运行时须重新取得成功依据。
工作树离线测试 `board_projection`、`domain_contracts`、`runtime_cli`、`task_usage_cli` 共 95 项通过。

兼容边界：旧快照缺少证据起点时仍可读，不能从该快照直接以旧证据判成功。全程无编号的历史仍可重放，
但无法证明迟到事件归属；依赖旧证据判成功的历史可能在重建时被拒绝。此处只验证投影，跨进程续跑仍待验收。

## 2026-12-16 固定源码隔离校准

`a30d721` [提交版安装检查](PHASE_1_VALIDATION_PLAN.md#固定源码隔离校准)在授权后可独立编译、运行三份固定版本。
安装版发布的注释变更和参考修复都通过字节核对，只有后者通过全部功能测试。执行者是校准脚本，
后续 `3a191dc` 在安装版上把独立测试结果与合成账单归到同一委托，验证失败费用保留、成功只计一次、缺账不报单价。
实际模型按失败修正和真实账单仍需在同一次委托中验收。

## 2026-12-16 源码提案审查

提交 `190781f` 的 [`dev review-source-set`](../README.md#离线审查源码提案) 可核对 1 至 8 份源码的版本，
再返回其中一份的补丁。安装版以同一合成决策复验，未选文件过期时拒绝，工作区不变。
该提交对应的独立快照全量测试 119 组、2,011 项通过，0 失败、0 忽略。安装脚本另复验了六个 Markdown
跨协议切换方向，均为本机回环。此次未调用真实中转。该版本的写入只校验单个目标。

提交 `67e4331` 新增[离线审查入口](../README.md#离线审查源码提案)。调用者指定目标、版本并提供原始决策，
程序只返回可供审查的补丁，不会自动传给写入入口。库入口另按宿主指定协议检查生成终态及输入、输出用量。
[三协议回环](PHASE_1_VALIDATION_PLAN.md#源码提案审查)使用合成响应，未外发源码，不证明真实模型能定位缺陷和提出修复。

提交版安装检查在 `67e4331` 通过，含提案审查和六个 Markdown 跨协议切换方向。该提交的独立归档全量测试首次有 1 项失败，
通用帮助里的 `Private` 命中初始化测试检查的保密标记。`0f8523a` 只调整提示，保留原测试和保密提醒。
独立归档同步该修正并核对文件摘要后，重跑 117 组共 1,999 项通过，0 失败、0 忽略。未复跑真实中转。

## 2026-12-16 本地源码发布

提交 `91abd89` 把结构化 `VerificationResult` 接入写后回读。[专项验证](PHASE_1_VALIDATION_PLAN.md#受控源码发布与对账)
覆盖库、领域契约、恢复、快照和源码发布 CLI 共 324 项。提交版隔离安装通过，核对了授权事件、唯一回读事件和
CLI 的任务、尝试与产物摘要。回读通过只适用于 `source_bytes`，功能测试仍未运行，不计作自主修复成功。

提交 `341451c` 提供[一次性批准写入](../README.md#本地批准一次源码写入)。调用者选定目标、原文版本、补丁与候选版本，
控制器检查策略、消费本次授权，登记写入意图，在发布后重新读取文件并核对完整字节。源码工具仅在本地命令内注册。
没有运行候选代码。核对成功与功能测试分开记录。工作区须独占，检查点不含原文，写后异常需人工核对。

从暂存树 `fa0c5c6fd5e43af6e1cdaaf81f5709c69ade7953` 导出归档，核对该树与提交一致。
在独立临时目录初始化 Git 并按下节外置构建目录命令执行全量离线测试，116 组 1,992 项通过，0 失败、0 忽略。
从提交运行 `bash scripts/verify_local_install.sh --committed`，安装版返回
`source_apply=passed wrong_approval=rejected replay=rejected bytes_verified=true tests_run=false` 和 `local_install=passed`。
另有六次合成 Markdown 跨协议交付复验通过。锁定依赖仍有下文列出的撤回警告，未修改锁文件。

[专项验证](PHASE_1_VALIDATION_PLAN.md#受控源码发布与对账)覆盖暂停、取消、写入失败、写后审计异常和对账。
本次不含工作区中的供应商源码预检改动。包 1 至 4 联合验收仍需真实服务和开发任务证据。

## 2026-12-16 源码补丁预览

提交 `d9b845b` 增加[离线源码预览](../README.md#离线预览源码修改)。调用者指定目标文件与原始字节摘要，
补丁只描述唯一的原片段和替换文本。返回候选摘要及起始行，不写入、不启动模型、不运行候选代码。
这项本地能力与供应商源码读取授权分开；不能用预览结果替代写入审批、检查点或功能验证。

执行 `bash scripts/verify_local_install.sh --committed`，从该提交隔离安装。
安装版返回 `source_preview=passed workspace=unchanged tests_run=false`、`local_install=passed`。
安装脚本独立计算期望摘要并比较工作区。固定求和样例的预览由[CLI 测试](../tests/source_patch_preview_cli.rs)覆盖。

另从 `d9b845b` 导出干净归档，用可遍历的外置构建目录执行
`cargo test --offline --locked --jobs 2 --target-dir <外置目录> --quiet --no-fail-fast -- --test-threads=1`。
首次 1,976 项通过、1 项失败：归档没有 Git 元数据，`git_status_recipe_executes_fixed_read_only_command`
未取得分支信息。只在临时归档根目录执行 `git init -q` 后原样复跑，115 组 1,977 项通过，0 失败、0 忽略。
未包含工作区中尚未提交的供应商源码读取改动。

## 2026-12-16 安装版写入复审

程序和模板取自 `8ea94d1`，使用本轮[验收脚本](../scripts/verify_local_install.sh)分别运行
`bash scripts/verify_local_install.sh --committed` 和 `bash scripts/verify_local_install.sh --release-package`。
两种安装均返回 `local_install=passed`，后者同时返回 `release_package=passed`、`published=false`。
本地 `dev markdown` 不提供试写模式。给 `approved` 追加 `--dry-run` 时退出码为 1，目录内容不变。
去掉该参数后，README 内容从 `old` 变为 `new`，摘要记录 `completed` 和 `passed`。本例没有调用模型。

另用可遍历的外置构建目录串行运行全量离线测试，114 组 1,972 项通过，0 失败、0 忽略。
全量结果对应含未提交源码预检改动的工作区。安装验收不包含该改动。包 1 至 4 仍需真实服务联合验收。

## 能力全景（2026-12-15）

代码基线 `a150b7c`。现在可以通过 CLI 配置第三方中转，在给定范围内执行只读任务，
或让模型修改一个已授权的 Markdown 文件并核对结果。六个交付包都有实现，各包仍有验收缺口。
验收主线是[通用核心](PHASE_1_IMPLEMENTATION_SCOPE.md#1-harness-core-最小运行底座)，
软件开发是第一个验证场景。包号沿用本文的六包划分，开发清单 P0–P14 另行编号。

横向复审见[通用智能体八项能力对照基线](AGENT_CORE_CAPABILITY_BASELINE.md)：按同一任务追踪能力变化，
不以外部路线图的版本号替代本页交付包或正式验收。

### 通用核心先验什么

| 核心对象 | 已有实现 | 跨场景复用前还要证明 |
|---|---|---|
| GoalContract、LoopController | 目标边界、有限多轮、计划阶段、预算和停止规则 | 目标修订后旧计划失效；按验证结果推进或调整，不能靠模型自述完成 |
| ToolRegistry、PolicyGate | 工具描述、风险、授权检查和受控执行 | 注册、允许调用、实际执行和验证通过是四件事；更换工具后仍按其结果判断成败 |
| EventLog、TraceRecord | 事件日志、工具追踪和投影 | 同一任务跨尝试仍可追到每步决策、执行、验证与成本；失败和中断不丢账 |
| RecoveryCheckpoint、SideEffectLedger | 修改边界、部分操作记录与单文件快照 | 重启后核对未决副作用，恢复不重复执行、不重置预算 |
| HumanSteeringMode | 安全边界应用暂停、继续和取消 | 在途插话、接管、重新授权和恢复能贯通；人工暂停不能被自动恢复覆盖 |

按[核心契约](PHASE_1_CONTRACTS.md)检查同一任务从目标到执行、验证、证据和看板的全过程。
质量看独立验证通过率、误报完成和人工纠正次数；速度分开看首个有效进展、干预生效和
端到端完成时间，按任务类型报告样本量及中位数、P95。成本按同类任务全部尝试的实际费用
除以验证成功任务数，纳入失败与重试。缺账单或无成功样本时不报确定单价。
这些是待建立的联合实测指标，不能用离线测试数、单次请求耗时或收件箱微基准替代。

增量 `1b0647a` 已提供[每份验收合格交付的模型成本](PROVIDER_PROTOCOL_MATRIX.md#每份验收合格交付的模型成本)
只读查询。传入最终账单和独立验收清单，按委托归并多次运行。离线专项测试 69 项通过，
包括已启动但缺调用记录的运行。只能核算对账范围内的模型费用，尚未完成真实账单和交付效果联测。

[V35](PHASE_1_VALIDATION_PLAN.md#v35-合格交付的逐份账单与整批均摊) 将每份合格交付自身的模型账单
与整批费用均摊分开。失败尝试计入所属交付，独立失败委托的费用只计入整批总额。
本次为离线合成对账，不证明验收方独立或上游账单真实，也未核算非模型成本。

### 用户能委托什么

| 层次 | 当前可用范围 | 证据与待完成工作 |
|---|---|---|
| 安装与初始化（包 4） | 本地安装、init/setup、模板导入、预检、防覆盖 | 本轮隔离安装通过。远程安装和发行签名待验证 |
| 模型与中转（包 1） | Chat、Responses、Messages 三协议，模型选择和响应模型名差异提醒 | 三协议本机回环通过。2026-12-28 单一第三方 Chat/Responses/Messages 受限纯观察 live 成功（Messages 见 [复验记录](LIVE_MESSAGES_RETEST_2026_12_28.md)）；最终上游输入未知 |
| 预算与选路（包 2） | 显式备用模型、调用与 Token 预算、缓存统计、估价及账单对账；2026-12-28 Markdown 单备用 provider-failure fallback（合成/本机） | 尚缺真实跨供应商 live 验收、跨进程预算连续性、按成功交付的实际成本选路 |
| 研发执行（包 3） | 普通 provider-readonly 限 Git 状态和 Markdown 链接检查；独立源码提案入口可在调用者预授权且摘要绑定的单文件上搜索、读取并提案，不写工作区；2026-12-28 干净 HEAD 真实模型一次源码提案 live 成功，并在隔离合成工作区经可信测试 operator 审查后完成独立 loop/task 的 apply/字节 verify | 真实模型对多文件清单的自主选择/解释未验证；安装版真实 README 修改记录不等于通用源码任务。构建/测试授权、失败后反馈、同一 TaskRun 闭环和通用交付仍缺；见 [LIVE_SOURCE_PROPOSAL_2026_12_28.md](LIVE_SOURCE_PROPOSAL_2026_12_28.md) |
| 审批与干预（包 4–5） | 可指定审批模型、查询审批状态、提交控制命令，在安全边界处理 | 审批意见不代替人工授权。仍需在途干预和常驻接收命令的联调 |
| 审计与恢复（包 5） | 任务与步骤记录、看板投影、检查点、执行摘要、状态重建 | 能重建状态。中断后仍需核对副作用、授权、预算与计划，不能直接继续执行 |
| 代理协作（包 5 及后续） | 委托跟踪、心跳、批量通知、按任务和尝试查询结果 ID | 宿主提供唤醒回调。独立工作进程、自动调度、跨主机接管和外部消息投递待实现 |
| 项目知识（包 6） | 记忆候选、范围过滤、来源回链、审批发布、显式 revoke/expire、来源撤销、Wiki 页面撤销生产、WikiPublicationStore 快照/read host adapter、显式 wiki_revision_published 审计、source-readback 草稿 revision 生成（wiki_revision_generated）、显式 wiki_revision_rejected 审计、显式一次审批 Wiki 发布（capability+store+published audit）、项目记忆 v1→v2 版本链（独立审批/发布/单事件激活/默认 active 选择/历史重建）、model_input 与基线只读 local_recipe 采用审计及 observed-only memory effect（count，含 local_recipe） | 失效/采用/观测效果/显式 Wiki 撤销、受信快照存储与只读 host 适配、显式发布/拒绝审计、草稿生成、一次审批发布及 v1→v2 版本链已补；compared/完整 memory effect、v2 显式 revoke/expire、v3+ 独立验收、来源变化自动检测/再验证、默认 wiki-first、发布策略门禁（若有）、完整 published/rejected 生命周期、多 pack 生成、低风险自动发布仍未完成。自主进化留到后续阶段 |

### 普通源码任务还差什么

以“修复这个函数在空输入时的错误，再跑对应测试”为例。以下是研发场景的演示检查点，
不把具体语言、文件格式或测试命令写成通用内核的成功条件，也不改变正式验收范围。

| 用户要看到的结果 | 当前断点 | 下一次演示需要的证据 |
|---|---|---|
| 提交目标，能追问同一个任务 | 运行命令需要手填多种 ID；有历史事件和任务关联，不能等同连续对话 | 返回可复用的任务标识；补充要求后不丢目标、审批和预算 |
| 自主定位并解释问题 | 2026-12-28 live 模型在一个调用者预先授权且摘要绑定的合成源码文件中成功读取并提案；清单仍由调用者预先给定，普通 `provider-readonly` 不开放源码搜索，多文件自主选择未验证 | 真实模型在明确授权的多文件源码/测试集合中自主选择并解释相关位置；未授权内容不进入请求 |
| 提交可检查的修复 | 模型可在一份预先授权的源码文件中提出唯一补丁；写入仍需可信 operator 审查并批准，自动模型写入仍限 Markdown。2026-12-28 隔离 apply/字节验证见 live source 记录 | 在授权源码集合中提出可审查修复并保存同一 TaskRun 差异边界；功能测试与失败后反馈仍缺 |
| 用测试判断是否结束 | 链接检查通过不能证明代码正确 | 同一测试修前失败、修后通过；仍失败时按预算修正或明确报告未完成 |

多台机器上的独立研发团队属于后续架构目标。正式验收仍按[范围](PHASE_1_IMPLEMENTATION_SCOPE.md)、[契约](PHASE_1_CONTRACTS.md)、
[任务清单](PHASE_1_TODO.md)和[验证计划](PHASE_1_VALIDATION_PLAN.md)执行。

### 本轮验证

`a150b7c` 全量离线测试通过 1,938 项，失败和忽略均为 0。复验命令：
`cargo test --offline --locked --jobs 2 --quiet --no-fail-fast -- --test-threads=1`。
重跑 `bash scripts/verify_local_install.sh --committed`，结果为 `local_install=passed`。
验证普通、追加、跨协议草案三类预取消均零调用，禁用凭据时一次失败、工作区不变。
离线安装输出对锁定的 pin-project-lite 0.2.17 及 serde、serde_core、serde_derive 1.0.229
给出 yanked 警告。保留锁文件，发布前单独核对依赖。下文历史实测未在本轮重复付费调用。

## 定位与证据边界

### 单文件追加与诊断（交付包 2 至 4）

受控 Markdown 编辑已增加[本地拼接模式](BOUNDED_MARKDOWN_EXECUTION_CLI.md#单文件追加)，
不要求把目标文件正文放进模型请求。前提是已有单文件且执行期没有其他写入者；
不保证原子并发追加。覆盖范围与复验命令见[验证计划](PHASE_1_VALIDATION_PLAN.md)。
纯观察 CLI 的执行与投影双故障分类见 `2a84d27`。以下旧包验收记录不覆盖这些增量。

### 2026-12-15 本地 Release 包验收

源码与模板基线 `ca90d0765bed8e39ba423a269cf872b055a63f36`。该版 Rust 代码通过
1,853 项离线测试（无失败或忽略）、格式检查及库、二进制、测试目标的严格 Clippy。
使用本轮工作区验证脚本分别执行 `bash scripts/verify_local_install.sh --committed` 与
`bash scripts/verify_local_install.sh --release-package`，均返回 `local_install=passed`。
两种模式都验证了模板导入、重复配置保护、预检、普通和跨协议草案预取消零调用，
以及禁用凭据时仅一条失败记录、工作区不变。Release 模式另核对解包清单与文件摘要。

| 本次临时产物 | SHA-256 |
|---|---|
| tar 包 | c9d62235c9a6c9c8aa5cad20ad35d54917a5e9441cc675c1130687e3969ce550 |
| bin/steerbox | 91dc4de0937f668b4dd013ac5062bcd6e6d3be31438de52c1349d0ccebebadb7 |
| examples/relay-profile.json | 35b6cc14a826e32ebe01cc7e2533ba1974ae6aea8db59cdfa82b298797851ea9 |

摘要只描述这次构建，未证明可重复构建、远程安装或发行签名。未发布、未接入收费模型。
独立测试团队的长期职责与交接门禁见[团队设计](HARNESS_DELIVERY_TEAMS.md)，不计为已运行的后台测试服务。

### 2026-12-15 状态投影恢复

在可信运行目录内，先用 `recovery inspect` 核对日志与状态。明确需要重建时执行：

```bash
steerbox recovery rebuild-state "$config" --apply
```

命令从配置定位已有事件日志，持有与供应商运行相同的独占锁，检查非空日志、
完整行、版本和连续序号。默认上限沿用 inspect（日志小于 16 MiB、单行含换行
最多 1 MiB、最多 10,000 条、状态小于 2 MiB）。仅当状态缺失或与非空历史前缀
的 Loop/Step 投影完全匹配时才发布并回读验证，返回 `rebuilt`。已匹配返回
`unchanged`，保留原字节。冲突时保留现场，发布结果不确定时应先重新检查。

此命令不补写事件、不调用模型、不恢复执行，成功输出 `execution_resumed=false`。
不支持外部进程绕过写锁修改或替换运行目录。预算、Attempt、工具及副作用仍须另行对账。
离线复验：`cargo test --offline --locked --test recovery_rebuild_cli`。

### 2026-12-14 当前入口

代码基线 `91028d2` 通过 1,734 项离线测试、严格 Clippy 和格式检查。
`bash scripts/verify_local_install.sh --committed` 从该提交的本地归档构建并通过
安装验收，含失败原因查询。远程获取和发布构建仍待验证。

包 1–4 真实中转抽验（`7f74a3c`）。用户授权最多三次，实际使用两次。
通过 Chat Completions 调用 `deepseek-v4.1-flash-1017`，仅允许修改隔离 Git
工作区的合成 README.md，绑定原文 SHA-256，两个任务分别运行，无自动重试或切换。

| TaskRun | 结果 | 可核查证据 |
|---|---|---|
| `task-live-j5LeHSCO` | 约 30 秒后超时 | `provider_invocation / timeout`，`loop_failed`，文件哈希未变，用量未知 |
| `task-heading-j5LeHSCO` | 标题从 Demo 改为 Demo Ready | 输入 617、输出 426 Token，`model_action_verified`、`loop_completed`，逐字节比对通过 |

第二次使用更短的任务描述。无法据此判定第一次超时的根因。
对 `loop-heading-j5LeHSCO` 执行 `execution verify-markdown`，原验证序号 108，
产物与检查点一致，缺失本地链接数为 0。两项任务在 `model-call usage` 的
`--by-task --reconcile` 报告中均有一笔未定价调用。超时是否收费及实际金额待查账单。
随后在同一真实配置中预先提交取消命令，关闭凭据解析后启动
`task-cancel-j5LeHSCO`。仅记录 `loop_started`、`loop_cancelled` 和
`user_command_applied`，文件逐字节不变。此用例验证发送前取消。
此次使用本地构建，远程安装、真实请求在途取消、跨供应商和双调用修正仍待验收。

另经单次授权，从本地提交 `8f6fbe0` 归档安装的调试版通过同一中转模型执行
`task-installed-j5LeHSCO`，无重试。README.md 由 Demo Ready 更新为
`# Demo Verified` 加换行，逐字节比对通过。此时旧检查点 108 仅代表上次写入。
`execution verify-markdown` 确认新检查点 125 与文件一致，缺失本地链接数为 0。
按任务对账有 1 次启动、1 次成功、0 次失败，无缺失终态。输入 621、输出 416、
上报合计 1,037 Token。缓存用量未知，1 次未定价，实际金额待查账单。

`7f74a3c` 离线全量通过 1,721 项（单测试线程）。安装脚本覆盖空项目导入首模型、
设置 4,096 Token 上限、导入备用模型后保持原上限及双模型预检。
审批可用 `approval status` 查询并用 `approval expire-due` 显式清理过期授权。

包 3 故障回归：`cargo test --offline --locked --lib --bin steerbox repair`。
独立进程竞争同一父运行的领取文件，获胜进程在启动审计前退出，第三进程仍不能重领。
另用合成传输模拟领取审计和失败收尾同时不可写：保留两个错误，零发送、文件不变，
换子运行 ID 仍不能重试。此时子运行可能只有 `loop_started`，须人工核对，不能认定已完成收尾。
这两项分别验证领取函数和执行器，不代表已验证完整 CLI 多进程崩溃恢复。

按[成功标准](PHASE_1_IMPLEMENTATION_SCOPE.md#第一阶段成功标准)及下方六包验收。历史记录中的旧待办以本节和当前测试为准。
六包均有可运行部分，仍需分别核对下列交付证据。包号不代表工作量。

包 2 已支持[调用对账与任务估价](PROVIDER_PROTOCOL_MATRIX.md#中转成本与缓存计量)。
停止写入后用 `steerbox model-call usage "$config" --by-task --reconcile --prices call-prices.jsonl`
同时检查事件缺口、估价和缓存命中率（`39472be`）。只有事件的任务也保留，证据不全时
完整估价为空。即使缺口为零，仍需中转商账单和独立交付验收
才能核算每个成功任务的实际成本。

包 2–4 离线复验（代码基线 `39472be`）覆盖以下边界。

- `bash scripts/verify_local_install.sh` 在独立目录安装并验证双模型配置。
  未授权修正被拒，发送前取消时零调用、无切换、工作区不变（`9d0722c`）。
- `cargo test --offline --locked --bin steerbox cross_protocol_draft` 覆盖备用请求已发、
  响应尚未返回时暂停或取消，保留两笔已知用量且无写入（`fb36a21`）。
- `cargo test --offline --locked --test task_usage_cli --test model_coverage_cli` 通过 25 项。
  全量离线测试以 `--test-threads=1` 运行通过 1,701 项。2026-12-28 真实中转见顶部 live 记录（干净 HEAD 受控 Markdown、在途取消和源码提案成功；Responses 与 Messages 受限纯观察成功）；远程安装仍待验收。

| 包 | 当前证据 | 剩余验收重点 |
|---|---|---|
| 1 供应商 | [单一第三方 Chat 观察和只读工具](LIVE_CHAT_READONLY_VALIDATION_2026_11_25.md)、[2026-12-28 真实 Markdown 与在途取消](LIVE_P14_REVALIDATION_2026_12_28.md)、[追加源码提案](LIVE_SOURCE_PROPOSAL_2026_12_28.md)、[clean HEAD 取消与 Responses/Messages 探测](LIVE_CANCEL_AND_PROTOCOL_REVALIDATION_2026_12_28.md)、[Messages 复验](LIVE_MESSAGES_RETEST_2026_12_28.md)；clean HEAD 取消已关闭，Responses 与 Messages 受限纯观察 live 成功 | Messages 原生工具/SSE/续接、Responses 原生工具/SSE/续接、受控网络/认证/超时失败矩阵；真实跨供应商 fallback |
| 2 路由和审计 | `2026-12-28` 干净 HEAD Chat Markdown 与源码提案真实调用记录 prompt pack、route、usage、verification；[纯观察 CLI 显式备用链](PROVIDER_OBSERVATION_CLI.md#显式备用模型)、三协议离线两跳、请求绑定、共享预算、Attempt 父链与阶段审计故障收尾；Markdown 显式单备用 provider-failure fallback 合成/本机跨协议回归 | 真实中转跨供应商 live 切换、通用/自动或多候选写任务路由、跨进程累计预算和成本/缓存验收 |
| 3 开发动作 | [受控 Markdown 编辑与结果查询](BOUNDED_MARKDOWN_EXECUTION_CLI.md#查询执行结果)及 2026-12-28 干净 HEAD 真实 Chat 写入/验证；2026-12-28 源码提案 2 次 live 调用及隔离审查/apply/字节验证（`tests_run=false`）；单文件原文授权、[三协议写前草案修正和可选验证反馈](PHASE_1_MARKDOWN_FEEDBACK_PLAN.md)、[写后单次修正](BOUNDED_MARKDOWN_EXECUTION_CLI.md#写后单次修正)及[只读产物复验](BOUNDED_MARKDOWN_EXECUTION_CLI.md#复验当前产物)已有离线回归；源码提案 `--retain-task` held TaskRun/Attempt、顺序 Loop lineage、同 TaskRun review/apply 子 Attempt、无工具模型反馈子 Attempt（2026-12-28 真实 Chat relay 单文件合成任务 live：`p44live-20261228-154339`；3 次成功模型调用，root 1 个 task_run_started/succeeded，3 Attempt/3 Loop）与独立只读 same-root verify（基于该 live 事件链离线复验成功） | 第二次源码提案与生产续跑入口、通用源码/文件写入和 Bash、写后修正跨进程故障验收、双调用真实服务验收及通用/跨进程真实任务的产物复验 |
| 4 可用入口 | [隔离安装验收](../scripts/verify_local_install.sh)：安装版中转模板初始化、防覆盖、预检、预先取消零调用、禁用凭据时单次认证失败、终态与任务用量对账；2026-12-28 clean HEAD Markdown 与在途取消成功，Responses 与 Messages 受限纯观察 live 成功；只读 `status` 快照；源码提案 preflight/run/独立 operator 审查/apply/verify 一次 live 路径；同 TaskRun review/apply 与工具自由 feedback CLI（2026-12-28 真实 Chat relay 单文件合成任务 live 完成）；Markdown 显式单备用 fallback 的 CLI/preflight 接线（合成） | 远程安装、通用受限 Agent 的成功/失败/取消端到端复盘、第二次源码提案/生产续跑、常驻控制与 streaming、Messages 原生工具/SSE、Responses 原生工具/SSE、live 跨供应商 fallback 与账单、status 到常驻 live 控制面的接线 |
| 5 控制和恢复 | 目标修订、检查点核对、宿主监测和唤醒；2026-12-28 正式 `goal_revision_created`、立即 `task_run_evidence` 边界、RecoveryInput plan revision/预算对账及正式 goal revision object version 单调性校验；2026-12-29 正式 `plan_invalidated` 生产者/StateStore 验证 | 跨进程恢复预算、计划与尝试记录，协调未确认副作用和人工干预；controller resume 与跨进程恢复仍缺 |
| 6 项目知识 | 候选、审核、授权发布、接受证据重建、显式 revoke/expire、来源撤销、Wiki 页面撤销生产、WikiPublicationStore 快照/read host adapter、显式 wiki_revision_published 审计、source-readback 草稿 revision 生成（wiki_revision_generated）、显式 wiki_revision_rejected 审计、显式一次审批 Wiki 发布（capability+store+published audit）、项目记忆 v1→v2 版本链（独立审批/发布/单事件激活/默认 active 选择/历史重建）、model_input 与基线只读 local_recipe 采用审计及 observed-only memory effect（count，含 local_recipe） | 运行期记忆、compared/完整效果归因、v2 显式 revoke/expire/扩展版本验收、来源变化自动检测/再验证、已验证的本地 recipe、默认 wiki-first/自动发布/发布策略门禁（若有）/完整 published-rejected 生命周期/多 pack 生成 |

先联合验收包 1–4，启用自动切换前须满足包 5 的父链和总预算要求。完整 Phase 1 还需包 5–6 及适用的[验证计划](PHASE_1_VALIDATION_PLAN.md)。
真实服务验收应明确供应商、模型与费用上限。未获授权时继续离线验证，保留真实服务待验收标记。

包 2–3 写前切换：`cargo test --offline --locked --bin steerbox cross_protocol_draft`。
显式指定备用模型后，首稿断链时可在同一 TaskRun 内切换一次。六种跨协议回环组合验证
父子 Attempt、共享预算、一次写入和产物复验，另测预算耗尽不发送。未验收真实中转或通用自动路由。

包 2–3 手动切换：`cargo test --offline --locked --bin steerbox repair_switches`。
两个回环中转端点覆盖 Chat、Responses、Messages 之间六种有向切换。父任务写后验证失败，
子任务显式换本地模型 ID 与供应商，继承预算并复验产物。夹具使用相同上游模型名，
未验证真实供应商、不同上游模型能力或同一写任务内的自动切换。

包 3 跨进程离线回归：`cargo test --offline --locked --bin steerbox repair_across_processes`。
使用合成传输，分别在独立进程执行首次失败、修正和换 ID 重放。首次用量 5，配置上限从 10
提高到 20 后仍继承原上限 10。成功路径累计用量 10 并复验产物。另测发送前退出、
收到回环 HTTP 200 后尚未交给适配器即退出。三条路径均拒绝重放。
后一场景中服务器累计收到一次修正请求，调用对账的缺记录数从 0 增至 1。父任务明确断链时
已有[写后验证失败终态](PROVIDER_PROTOCOL_MATRIX.md)，缺模型终态数从 0 增至 1；
对照旧格式合成历史，父任务有用量记录但无模型终态，缺终态数仍从 1 增至 2。
缺失用量不能计为零，仍需外部对账。
中断后重建的 Running 不证明进程仍存活。此测试不等于安装版真实中转或账单验收。

本地隔离安装后，使用合成中转模板完成 `setup` 与 Markdown 预检（`8a3f48f`）。
本机 HTTP 夹具使用同一配置先预检，再完成 Chat、Responses、Messages 的单次编辑和验证
（`e8eeb79`）。执行汇总校验新记录中的验证事件序号，并保留旧记录的证据匹配方式（`f9b5c59`）。
历史缓存覆盖率与调用报价估算见[协议与计量](PROVIDER_PROTOCOL_MATRIX.md#中转成本与缓存计量)。

[子代理监管](AGENT_SUPERVISION.md) 提供宿主登记的任务快照和持续报告。
通过 `agent status` 查看当前状态，或用 `agent watch` 订阅周期输出。
当前需宿主接入心跳、余额通知和执行器，CLI 不会自动发现外部进程。

| 能力 | 已验证范围 | 仍需验收 |
|---|---|---|
| [用户取消](BOUNDED_READONLY_PROVIDER_CLI.md#查询与取消) | 只读循环、[单次观察和一次恢复](PROVIDER_OBSERVATION_CLI.md#取消纯观察任务)、[受限 Markdown 编辑](BOUNDED_MARKDOWN_EXECUTION_CLI.md#动作验证与结果)在安全边界处理排队命令 | HTTP 等待期间的即时响应、进程退出后的命令处理、跨文件崩溃一致性 |
| [写入核对](RECOVERY_INPUT_CONTRACT.md#markdown-write-comparison) | `recovery compare-markdown` 用明确指定的工作区和文件核对写前哈希与预期哈希，结果始终保留 `resume_authorized: false` | 关联审批和副作用历史、跨进程续跑 |
| 计划修订 | 宿主调用 `revise_plan_objective` 校验目标和计划版本，保留累计预算和原工作区范围。审计成功后进入新规划阶段。已解析请求引用旧目标时在发送前拒绝 | 从用户指令判断是否属于原任务、自动分流和重排、跨进程恢复计划 |
| 项目记忆 | 显式审核、一次性审批、三库证据重建、项目版本 1 激活、当前策略约束下的元数据检索、显式 revoke/expire、来源撤销生产、`model_input` 与基线只读 `local_recipe` 采用审计及 observed-only memory effect（count，含 local_recipe） | 新版本再验证、compared/完整 memory effect、来源自动检测、Wiki 和配套验证 |

宿主使用 `begin_markdown_plan` 后，先进入 `Executing`，再调用
`begin_markdown_verification(expected_content)` 进入验证阶段。原先直接调用
`advance_plan_execution(Verifying)` 的 Markdown 调用方需要迁移。控制器保存路径和内容的
SHA-256 摘要，工具在检查本地链接时核对同一份字节。内容变化时即使链接都有效也无法完成。
通用计划仍由宿主管理验证阶段。测试见 [控制器回归](../tests/loop_controller.rs)。

### 较早验收记录

2026-12-14 取消命令与审计顺序（`8a0994d`）。[只读 CLI 文档](BOUNDED_READONLY_PROVIDER_CLI.md#查询与取消)列出了查询、提交和复查命令。8 个并发调用提交同一命令的测试曾产生 8 条记录，加锁后只产生 1 条。暂停、恢复和取消在首笔状态事件追加失败时保留原有状态，收件箱仍为待处理。离线串行测试 1480 项通过，严格 Clippy 和格式检查通过。此处并发测试使用独立文件句柄的线程，事件与收件箱仍缺少跨文件事务。

2026-12-17 只读 Provider 在安全边界消费命令，启动前取消可阻止首次调用。已绑定收件箱的
resolved 模型请求等待期间，观察线程每 200 ms 尝试检查一次追加日志，只在长度变化时扫描。
`command show` 返回 `classified` 和 `cancel_receipt=waiting_for_boundary` 表示已观察取消请求。
短请求、锁竞争或观察失败可跳过中间回执。版本与状态仍在安全边界裁定，过期版本可返回 `conflict`。
阻塞模拟传输验证了返回后保留用量、应用取消、不执行工具或再次发送、可从事件重建 `Cancelled`。
该回执不证明上游停止计费或请求已中断。真实 HTTP、暂停后跨进程恢复和命令与事件崩溃一致性仍待验收。

Markdown 的 `execution summary` 保留 `loop_status=cancelled`。写入未闭合、回执错配或明确记录
副作用不确定时返回 `status=partial` 和 `side_effect_state=side_effect_uncertain`。
写完后单独的验证失败不会被误判为第二次写入。查询不授权恢复操作，也不证明工作区已回滚。

2026-12-14 写后版本检查覆盖 `dev markdown` 和模型的受限 Markdown 写入。两个入口都按本次 replacement 比对链接验证读取的同一份内容。CLI 将换版记为 `content_changed`，模型写入遇到换版时要求恢复并保留现场。模型写入前还校验验证器及其目标参数。独立的只读计划仍只绑定目标路径，验证结束后的并发修改也不在保证范围内。

2026-12-14 Markdown 链接核验共用本地目标判定。工具入口保留原有有界读取。工作区内的上级目录引用可通过，工作区外的文件和目录目标视为断链，重复断链保留首次出现的记录。`dev markdown` 的成功和断链失败终态均引用对应验证事件序号。此检查覆盖基础内联链接，完整 CommonMark 解析和文件版本绑定仍待完成。

2026-12-14 R02 增量：bounded resolved loop 遇到模型 `RequestHuman` 后追加 `human_required` 停止审计，再记录原有 bounded loop 退出事件。测试覆盖停止原因、审计顺序及模型只调用一次。等待期间的持久状态与恢复仍待验收。

2026-12-15 人工介入：带工具运行时的 resolved 步骤接受无动作 `request_human` 后，
在 `model_call_completed` 之后、进度回调之前追加一次 `human_intervention_required`，
载荷仅含固定原因及模型调用 ID。只读循环停止迭代，Markdown 未编辑时不报成功。
同一回复还要求执行动作则拒绝，保留失败用量证据，不执行工具。纯观察和审批评估不追加该通知。
离线专项覆盖进度回调失败后通知仍可查。人工通知写入最大序号后报错的回归验证：
该行确实已落盘，用量仍结算，严格预算阻断下一次发送；未覆盖写入前丢失。
这是本地事件，不代表已送达外部应用、人工已签收或可自动续跑。

2026-12-14 初始化验收：`init`、`setup` 和 `runtime init` 共用配置发布流程。在支持硬链接的项目目录中，完整写入并同步后才发布 `config.json`，并发初始化只有一个成功。Linux 文件大小限制测试验证了写入失败后可以重试。本地隔离安装、配置校验和离线 fixture 已验证；远程安装待验收。通用控制器计划继续由调用方管理阶段，验证证据约束目前仅适用于带目标文件的 Markdown 控制器计划。

2026-12-14 补充：控制器拒绝其他目标的计划。控制器的 Markdown 计划在开始时绑定工作区和目标文件，成功阶段由通过策略检查且具备工具预算的链接验证触发，完成事件引用本次工具审计序号及计划版本。断链会使计划失败，预算不足则保留待验证状态。这项验收覆盖控制器的单文件入口，目标文件版本绑定、通用验证契约及 CLI 接线仍待完成。固定单步 Markdown CLI 对非 Markdown、非法路径等明确的写前拒绝记录失败和 `not_run`，I/O 结果不确定时保留未决状态。初始化在创建配置前检查事件日志，日志打开失败后可先处理历史再重试。

2026-12-14 R04 局部接入。固定单步 `dev markdown` 在启动、写前检查点、链接验证和循环终态事件中保存同一计划的阶段快照。原文不匹配时记录步骤和计划失败，验证状态为 `not_run`。链接验证失败产生失败终态，写入或审计异常提前返回时不得推断计划完成。仍缺通用计划调度、异常续跑与跨步骤验证。初始化命令见 [README](../README.md)。

2026-12-13 LoopController stop-condition 审计切片（代码提交 `e92915b`，后续补入 tool-call 预算检查）：增加显式条件评估，覆盖 loop 终态、策略审批标记、step/tool/model-call 预算耗尽及 no-progress；连续相同条件只记一次，条件解除后再出现会以新事件 ID 重新记录。新增 pause→resume→pause 回归，先复现漏记、再验证修复。最终 focused `loop_controller` 53 项、`loop_strategy_controls` 7 项、全量离线测试、构建、定向严格 Clippy、fmt/diff 均通过。该入口只报告/审计，不自动终止或迁移 loop，也未接入所有执行入口；stop-condition 整项仍未完成。

2026-12-13 bounded resolved loop stop-condition 接线：`run_resolved_model_loop` 在 CompleteLoop 终态、已有 typed budget/pause/terminal/strategy-approval 错误及迭代预算结束出口调用既有 evaluator，追加 metadata-only `loop_stop_condition` 事件；审计成功时保留原有执行决策与 typed 错误，不把 evaluator 的判断扩展成新的工具/模型授权门禁。两协议真实 transport 适配路径（合成响应）验证完成与预算停止；`readonly_provider_loop` 20 项通过。仍未统一接入其它执行入口、处理 side-effect-uncertain、自动迁移所有 loop 状态或实现审计失败后的安全恢复；无真实供应商/live 验收，stop-condition 整项仍未完成。

2026-12-13 独立审核 R01–R05 收口：预算停止事件关联最后实际执行的 step/prompt pack，零次迭代与 caller 迭代上限低于共享 step 预算时也记录停止条件；真实 pause→resume 转换清除旧暂停去重标记，无需调用方中间手动评估。R02 已在 bounded resolved loop 的预算、暂停、终态和策略审批错误出口保留原停止错误和审计错误。只读 Provider 收尾再次失败时也保留这两项和收尾错误（`122d897`）。R04 仍只是阶段状态机，不是实际计划执行闭环；三份 README 已补受限 Markdown 执行入口（R05）。本地 `tool search` 只搜索已注册元数据，不授予执行权限，也不代表 MCP 发现或模型驱动延迟加载已实现。

中转模型和用量分析（`eb5259b`）支持本地模型别名、非流式缓存读写审计、按供应商和端点统计命中率及单次冷缓存报价。宿主可另按调用 ID 传入历史价格。CLI 仍显式选模型，自动选路、费率快照落盘和真实账单对账仍待完成。详见[协议与计量](PROVIDER_PROTOCOL_MATRIX.md#中转成本与缓存计量)。

2026-12-13 受限 Markdown 本机 HTTP 验收增量：新增测试通过真实 `HttpProviderTransport`/`HttpAnthropicTransport`、本机 loopback HTTP、三种显式协议、中文带空格 workspace，走实际 CLI 私有执行链，完成编辑、同文件验证、审计与 State 投影。异常覆盖 Responses/Messages/Chat 的生成截断、HTTP Content-Length 中断、验证失败和重复身份；写入最多一次且不自动重试。全量 98 个 harness / 1,408 项通过，0 失败/忽略，fmt/diff 通过。
本片仅为合成凭据、本机 HTTP 测试；不等同于独立进程 CLI、TLS、真实供应商、真实凭据或 live mutation 验收，不解除通用文件/Bash、后台控制、跨进程恢复和 Phase 1 总门禁。

2026-11-30 纯观察 CLI 恢复接线：`loop provider` 默认仍单次，显式
`--recover-once --total-timeout-ms <1..120000>` 才使用三协议的有界恢复入口。
新增 `loop preflight-provider` 仅离线解析/prepare，不解析凭据、构造 transport 或创建 store。
普通单次 resolver 同时修正 Messages 的 transport 分派；执行错误不被后续 state 投影错误覆盖。
合同与本轮验收见 `PROVIDER_OBSERVATION_CLI.md`；本片不新增工具/写入或真实模型验收。
最终全量 98 个 harness / 1,404 项通过、0 失败/忽略；严格 all-targets Clippy、实际
lib/bin build、fmt/diff 与独立只读质量审核通过。完整 Phase 1 门禁仍未解除。

2026-11-27 恢复边界复审修复：EOF/HTTP body 读取失败不再覆盖此前收到的拒绝、
工具或过滤信号；非 2xx 的状态优先于错误正文读取，晚到明确错误优先于 deadline。
超限/非法响应/重定向/未知传输失败不再取得恢复或 routed fallback 权限。
合同与回归证据见 `PROVIDER_RESPONSE_RECOVERY.md`；本轮没有新增 live 模型调用。
本轮全量 97 个 harness / 1,394 项通过、0 失败/忽略；严格 all-targets Clippy、实际
lib/bin build、fmt/diff 通过，独立只读质量复审无剩余阻断。

### 当前主线队列（本轮核对，不等同于已完成）

1. 接入验收：Chat 与 Responses 已有 2026-12-28 受限纯观察 live 证据；Messages 已到达
   live provider 但被适配器以 `UnsafeTermination` 安全拒绝，尚未验收。三种协议配置支持
   不等于所有后端/中转已验收，原生 Gemini/Bedrock 未实现。
2. 恢复落地：显式纯观察恢复已有宿主库与 opt-in CLI；生产 token streaming、
   语义进展 watchdog 与跨后端安全切换/并行调度未完成。
3. 开发闭环：单一第三方 Chat 已有安装版单文件 Markdown 写入与复验记录。
   真实双调用修正、通用源码修改和多步开发任务端到端验收仍有缺口。
4. 用户与后台控制：补齐真实 stdin/运行中干预、常驻 worker 与 status/cancel 集成；
   既有 inbox/safe-boundary 测试不等于完整 OS 用户接口。
5. 崩溃恢复：已有日志/私有恢复输入等基础；跨 store 对账、controller 跨进程 resume、
   fencing 与副作用安全恢复仍未交付。
6. 记忆闭环：已有运行内步骤投影、候选审计、项目版本 1 显式发布及检索激活；完整版本替代、实际消费、效果评价和 Wiki 仍待补。

详细协议范围见 `PROVIDER_PROTOCOL_MATRIX.md`。上述阻塞仍在时，不宣称完整 Phase 1 完成。

2026-11-27 结果完整性与有界观察恢复：resolved Chat/Responses/Messages 入口区分
生成截断、未确认收尾、拒绝/工具/过滤信号；失败仅保留安全 usage/hash，不用合法 decision
JSON 覆盖不完整协议状态。新增显式 `ForegroundProviderRun::prepare_recovering` 宿主库入口，
最多两次纯观察调用，复用同一 TaskRun/预算/token 账本并记录 child Retry；不提供工具或
副作用重放。普通单次入口不隐式重试；截至该次验收 CLI 未接入恢复选项，11-30 增量见上。
合同、验收结果和剩余边界
见 `PROVIDER_RESPONSE_RECOVERY.md`。最终全量 97 个 harness/1,384 项通过，0 失败/忽略；
严格 all-targets Clippy、实际 lib/bin 构建、fmt/diff 与独立规格/质量审核通过。
不代表生产流式、后台续跑、跨后端恢复或 Phase 1 完成；本轮未进行真实模型验收或性能基准。

2026-11-27 Provider 中断防护：基础 Chat SSE 已缓冲解析不再接受缺终止标志、
reasoning-only 或终止后继续输出为成功；允许合法 usage 尾块。共享 Chat/Responses
及独立 Messages HTTP transport 的响应体超时修复为 `Timeout`，localhost 心跳回归
证明字节到达不延长总期限；Unicode 审计目录的无效正文记录失败而非完成。
相关 54 项定向及全量 96 个 harness/1358 项通过，0 失败/跳过；严格 Clippy、实际
lib/bin 构建、fmt/diff 检查通过。证据和未来流式门禁见 `PROVIDER_INTERRUPTION_GUARDS.md`。
本段中断防护切片的生产 HTTP 仍非流式，不含自动重试/跨后端恢复；不据此确认用户 OpenCode 事故根因，
不表示 Phase 1 或 live mutation 验收完成。

2026-11-25 多后端接入一致性修复：公开 Anthropic 工厂按显式 Messages 协议接入，
不再误拒绝自定义中转 provider 名称；配置加载和工厂拒绝重复模型 ID，避免静默选错后端。
混合 Chat/Responses/Messages 离线测试已通过，覆盖地址、模型、认证引用、wire 与审计身份；
不代表并行多模型调度、跨后端 fallback、Responses/Messages live 或 Phase 1 完成。
规则、公开错误项变更与剩余接入门禁见 `PROVIDER_PROTOCOL_MATRIX.md`。

2026-11-25：第三方 Chat Completions 的单次真实模型调用与受限只读工具闭环均已
通过；修复了 `usage.completion_tokens_details` 导致的 wire 解析误拒绝，内部审计
契约未放宽。只读闭环包含两次模型调用、`git_status`、Markdown 链接验证及完成终态，
无文件修改、无失败模型记录。详见 `LIVE_CHAT_READONLY_VALIDATION_2026_11_25.md`。
这是包1/2/3/4的限定 live 增量，不代表所有 provider、写入/Bash、后台控制、完整恢复
或 Phase 1 完成；下方旧“未 live”说明保留为各历史切片的验收范围。

2026-11-23 私有恢复输入 RI1（基线 `c25aea4`）：新增显式宿主库入口，保存并重载
Goal/Loop/TaskRun、完整 Attempt 父链、累计预算/token 账本、无进展 tracker 与策略版本。
七源有界 typed JSONL/同字节 hash、事件身份/步号/投影比对；私有独占文件完成文件及
pinned parent 同步后确认，失败保留不确定残留，不覆盖、不自动重试。本轮发现的
身份绕过、步号问题及保存确认权限窗口均有真实 RED/GREEN；23 项模块、15 项集成
通过，含新进程重载。隔离树全量 93 个 harness/1325 项通过、0 失败/跳过；严格
Clippy、实际 lib/bin build、fmt/diff 与独立规格/质量审核通过。提交及合入复验见
验证计划及外置 `recovery-input-20261123/RECEIPT.md`。
合同见 `RECOVERY_INPUT_CONTRACT.md`：仅 inputs/诊断，两个恢复授权/完整覆盖标志
永远为 false；无默认采集、定时保存、恢复 CLI、自动续跑或 mutation 重发。其他 store
绑定依赖可信宿主；跨 store joins、snapshot/审批/命令游标和恢复器仍未完成。
本片不解除 live E2E 或完整 Phase 1 门禁。

2026-11-23 Markdown 执行 CLI（基线 `45d4e73`）：获准实现范围及 mandatory
`--authorize-markdown once` 合同见 `BOUNDED_MARKDOWN_EXECUTION_CLI.md`。本次 scope
宿主授权不是持久 ApprovalStore/可恢复 Once；复用一次模型、一次 edit 及同文件验证，
要求十一目的地/双向隔离、历史身份 guard 和投影错误门禁。定向75项及隔离树全量
1284项通过，0失败/跳过；严格Clippy、实际lib/bin build、fmt/diff及独立规格/质量
审核通过。提交/主树复验见验证计划与外置`markdown-execution-cli-20261123/RECEIPT.md`；
仅交付单动作离线验收切片，不解除获准live E2E、status/cancel或完整Phase 1门禁。

2026-11-23 Markdown读取门禁（基线 `2a4a74f`）：checkpoint hash与实际Markdown tool
verifier改用pinned parent/实际regular FD的2 MiB完整有界读取；tool verifier拒绝坏UTF-8，
不再把16 KiB展示前缀当完整输入。controller的expected/replacement超限在capture/
checkpoint/mutation前拒绝；policy/approval顺序不变。隔离树全量91个harness/1269项通过，
严格Clippy、实际构建、fmt/diff及三路审核通过；提交/主树复验见验证计划和外置
`markdown-read-gates-20261123/RECEIPT.md`。不解锁执行CLI/live，不表示自动恢复或Phase 1完成。

2026-11-22 Snapshot SS1（基线 `4586e5f`）：限定安全磁盘 I/O 已通过独立审核及隔离树全量验证。
store root、record create/read/cleanup/sync 绑定实际目录 FD；root private 与 record
single-link/private 校验保留，source/current 逐组件安全打开，capture 仅创建末级 root。
五项普通文件目录替换/失败清理回归旧实现真实RED为0通过/5失败，修复后通过；
首轮定向 lib128、snapshot46、controller17项通过；补强后的snapshot实际FD/故障9项通过。
最终全量89个harness/1240项、0失败/跳过，严格Clippy、实际lib/bin build、fmt/diff通过；
独立规格、质量与覆盖复审无剩余阻断。精确提交/合入复验以验证计划和
外置 `snapshot-io-20261122/RECEIPT.md` 为准；合同见 `WORKSPACE_SNAPSHOT_IO.md`。
不表示原子snapshot发布、读期间稳定性、持久binding、完整对账/fencing或live验收；Phase 1未完成。

2026-11-22 RDI2（基线 `73886fe`）：显式 tool/side-effect 日志观察已实现，
隔离树全量89个harness/1219项、0失败/跳过，严格Clippy、实际lib/bin build、fmt/diff通过；
三路独立审核无剩余阻断。提交及合入复验状态见验证计划和外置 `recovery-audits-20261122/RECEIPT.md`。
旧 API/JSON 保持；新入口逐源有界 no-create 读取，预校验全部请求源 cap 总和<=26MiB；
固定 status/class 记录计数与异常首次位置，不关联身份、不推断动作闭合或执行成功。
events 失败不跳过请求的辅助源；completed-only 不误报，verification_failed 独立保留。
合同见 `RECOVERY_AUDIT_OBSERVATIONS.md`。不代替请求/工具/副作用/快照对账、
持久恢复输入、fencing、live验收；Phase 1 未完成，不解除 live 写门禁。

2026-11-22 Workspace editor W1（基线 `c7df098`）：限定 Unix 普通文件替换切片已实现并验证。
保留审批/scope/Markdown、bounded expected 比较、noop、PID-temp 冲突与权限复制；
读取/权限来自同一 source FD，临时创建/写入/同步/发布/清理/目录同步绑定同一 pinned parent。
父目录替换真实 RED 为0通过/1失败，修复后通过；新增普通入口7项、实际FD10项、目录替换2项通过。
最终全量87个harness/1201项、0失败/跳过，严格Clippy、实际lib/bin build、fmt/diff通过；
独立源码/兼容/故障审查无剩余阻断。非Unix（含approved noop）fail-closed，未跨平台实测；
保留regular hardlink源语义，不套用audit的nlink/UID策略。发布后sync失败可能已改文件，不回滚或重试；
可信目录、无CAS/fencing/孤儿恢复/掉电保证，性能未测。合同见 `WORKSPACE_EDIT_IO.md`；
提交及合入复验以外置 `workspace-edit-path-20261122/RECEIPT.md` 为准。
不代替snapshot存储/关联、未获准A1专项、持久恢复输入与对账或live验收；Phase 1未完成，不解除live写门禁。

下方保留各切片独立历史验收范围与计数，不将其历史待办作为 W1 的当前状态：

2026-11-22 StateStore S1（基线 `ac0070c`）：限定 Unix 普通文件读写切片已实现，
通过独立审核与全量验证。load 安全 no-create；persist 在同一 pinned parent 中
exclusive temp → 完整 pretty JSON → 实际 FD sync_all → renameat → parent sync 后 ACK。
保留 API/schema/投影及 rename-entry 替换语义，修复裸相对 basename；错误诊断改为
stage/kind，新建请求0700/0600，非 Unix 实际 I/O fail-closed，目录链同步成本未测。
发布前失败尽力清理本次 temp；发布后目录同步失败可能已发布，不回滚或自动重试。
普通文件新增入口10项、真实FD6项、共享helper15项通过；最终全量86个harness/1182项、
0失败/跳过，严格all-targets Clippy、实际lib/bin build、fmt/diff通过。
合同见 `STATE_STORE_IO.md`，提交/合入复验见外置 `state-path-20261122/RECEIPT.md`。
不代替未获准的 A1 专项、workspace 写端、持久恢复输入/对账或 live provider 验收；
不提供 CAS/fencing/事务、孤儿清理或掉电恢复。Phase 1 未完成，不解除 live mutation 门禁。

2026-11-22 ApprovalStore A1（基线 `ee87518`）：审批历史及真实 `.lock` 的限定
安全 I/O 增量已实现。单次操作在同一 pinned parent 下 try-lock、全量重载并追加，
新记录经完整 JSON+LF、同 fd 文件同步和 parent 同步后确认；保留审批范围、
消费、幂等及历史兼容语义，不扩展授权。扩展特殊路径/FIFO/真实降权权限专项
被拒绝、未验收，不称完整 A1。合同见 `APPROVAL_STORE_IO.md`。
本轮验证：全量85个harness/1164项、0失败/跳过，严格all-targets Clippy、
实际lib/bin build、fmt/diff通过；限定规格、安全与文档审核无剩余阻断。
提交及合入状态见 `PHASE_1_VALIDATION_PLAN.md` 与外置
`approval-path-20261122/RECEIPT.md`。不解除 live mutation 门禁，
不代表 State/workspace 写端或完整恢复已完成；Phase 1 未完成。

2026-11-22 恢复检查 RDI1（基线 `75cdb2e`）：限定诊断切片已通过独立审核与全量验证，独立零写入入口
`recovery inspect <events.jsonl> [--state <state.json>]` 已实现，只诊断事件封口、schema、
连续序号与 loop/step 投影，并在完整重建后可选比较 State。固定状态/计数/位置报告不回显正文、
身份或路径；安全只读打开、实际 fd 前后检查及各类读取上限，不创建 sidecar 或 runtime。
exit 0 仅表示本片覆盖内无 finding，不表示可安全续跑；2 为异常/不完整，1 为参数/输出错误。
未知事件计数但未对账，不把 mismatch 称 stale，不自动截断、修复、重放或消费授权。
未闭合请求/工具/副作用、快照关联、持久 TaskRun/Attempt/预算及 fencing 仍未收口；
审批/State/workspace 写端门禁不变，Phase 1 未完成。合同及验证见
`RECOVERY_INSPECTOR.md`、`PHASE_1_VALIDATION_PLAN.md`。全量82个harness/1148项通过，
0失败/跳过；严格Clippy、lib/bin构建、fmt/diff通过。最终审核/提交/复验状态以
`/temp/codex/steerbox-validation/recovery-inspect-20261122/RECEIPT.md` 为准。

2026-11-22 UserCommandInbox I1（基线 `d271f7c`）：安全磁盘读取与追加限定切片已验收。
缺失查询零创建；NOFOLLOW/regular/nlink 后完整 JSON+LF、同 fd 文件及 pinned parent 同步，
再返回追加 ACK。既有权限不改，新建请求0700/0600；parent 可读与目录整链同步带来收窄/成本，
成本未测，非 Unix 实际 I/O fail-closed。保留全历史解析、物理行号、幂等及无LF读取语义。
同 intent 公开重试直接返回最新历史，不再同步；前次目录 ACK 失败留下完整记录时亦可能成功，
不能称 identical-retry re-ACK。无锁、原子判重、尾修、controller Applied事务或完整恢复；
读/追加分别 pin，失败字节不回滚，不解除 live 写门禁。审批/其余真实锁、State/workspace 替换端仍待验收。
独立审核无剩余阻断，全量80个harness/1122项通过、0失败/跳过；严格Clippy、lib/bin构建、fmt/diff通过。
专项结果、提交/合入及后续复验以
`/temp/codex/steerbox-validation/inbox-path-20261122/RECEIPT.md` 为准；Phase 1 未完成。

2026-11-22 RunSummary R1（基线 `d78fa6f`）：普通 JSON 安全读写限定切片已验收。
NOFOLLOW/regular/nlink 及完整路径校验后，以 O_WRONLY 原位覆盖，不提前截断；文件及 pinned parent
同步后 ACK。保留 inode/owner/mode（含0644）、pretty 无末尾LF、缺失读取 Io无创建、UTF-8 Io
与 JSON `InvalidJson line: 0`；不做 UID/owner-only 拒绝。新目录/文件请求0700/0600，非Unix fail-closed。
parent 现在需可读，写入同步完整目录链，性能未测；失败可留空/部分/完整新正文，非atomic、无锁、
无自动重试/恢复，不解除live写门禁。公共RED6通过/7失败；GREEN路径13、audit14/路径20、CLI16，
真实unit5通过；目录屏障mutant2通过/3失败，恢复后5通过。最终全量79个harness、1097通过、0失败/跳过，
严格all-targets Clippy、lib/bin build、fmt/diff通过；提交/合入及后续复验状态见
`/temp/codex/steerbox-validation/run-summary-path-20261122/RECEIPT.md`。
上述是 R1 当时范围；Inbox I1 状态见本文开头。State/workspace替换端、审批及其余真实锁仍待验收，Phase 1未完成。

2026-11-22 ToolCallRecordStore T1（基线 `4fe81d9`）：限定切片已通过独立审核与全量验证。
只覆盖 tool JSONL 及一个真实锁；同 pinned parent、安全打开与实际 fd regular/nlink/UID/mode
校验，持锁至完整 JSON+LF、文件同步和最终 parent 同步后 ACK。constructor 的 metadata-only
诊断不构成 anchored 身份保证；append 改用 O_WRONLY，0200 data 可追加但不可查询，
查询仍需可读 data、RW lock。不扫描/判重，保留重复记录和分页 cap/zero/missing 语义。
不防 sidecar 替换、无 timeout/事务/自动恢复；失败字节不回滚，无 LF 追加拼接风险未修复。
成本未测，非 Unix 实际 I/O fail-closed，不放开 live 写 CLI；Phase 1 未完成。
最终全量 78 个 harness、1079 项通过，0 失败/跳过；严格 all-targets Clippy、实际 lib/bin
build、fmt/diff 通过。真实 seam 5 项、扩展路径 13 项通过；省略目录同步的 mutant 被
4 项失败拦截，精确恢复后通过；独立规格、质量与文档审核无剩余阻断。日志与提交/合入复验以
`/temp/codex/steerbox-validation/tool-store-path-20261122/RECEIPT.md` 为准。

2026-11-22 ModelCallStore M1（基线 `0a1ca50`）：限定切片已通过独立审核与全量验证。
成功/failure JSONL 及两实际锁接安全目录 fd，逐组件 NOFOLLOW、同 fd regular/nlink 校验；
同一 pinned parent 派生锁与数据，持锁至完整追加、文件同步与最终 parent 同步后 ACK。
identical retry 完整扫描后同步原 history read fd 与 parent，不新增记录、不改字节。
`open` 的父目录准备同步整条既有目录链；后续操作不重做整链，只做最终 parent 屏障。
查询仍建 RW lock，零页先锁后跳过数据；保留页前解析/contract 校验与双历史 identity 全扫描。
新目录 0700、新数据/锁 0600；非 Unix 实际 I/O fail-closed，性能未测。
不防锁 sidecar 替换、锁无 timeout，不修尾行、不提供事务或完整恢复；其他 runtime I/O、
恢复器、真实 provider/live 写与 Phase 1 门禁不变。完整无 LF 尾行后追加不同记录仍可拼接损坏，
本片仅刻画而未修复。最终全量 77 个 harness、1061 项通过，0 失败/跳过，严格 all-targets
Clippy、lib/bin build、fmt/diff 通过；新增 helper 6 项、模型库 12 项、路径专项 21 个入口
（含 3 个子进程 probe）。两个定点 mutant 均被回归拦截，精确恢复后通过；独立规格、质量和
文档审核无剩余阻断。日志与提交/合入复验以
`/temp/codex/steerbox-validation/model-store-path-20261122/RECEIPT.md` 为准。Phase 1 未完成。

以下保留 EventLog 和三 store 的独立历史范围与计数，不外推为后续切片验收结果：

2026-11-22 EventLog 安全 I/O 增量（基线 `76f31dc`）：五入口实现及回归通过。
`open`、append、全量/分页查询、run identity 查询均接安全目录 fd 原语；
逐组件 NOFOLLOW、同 fd regular/nlink 校验，缺失查询不创建节点。
追加须完整记录与 LF、文件同步、pinned parent 同步均成功后才推进序号并 ACK；
失败可能已写出字节，不自动回滚或盲重试。保留只读历史、UTF-8、尾行、
identity 全扫描及分页短路语义；零 limit 无 I/O，非 Unix 实际 I/O fail-closed。
`open`/append 同步整条既有目录链，成本未测。MAX 写后溢出仅特征测试，未修复；
共享 audit 读取目录的错误文本 kind 改为 `IsADirectory`，拒绝行为不变。
定向 209、全量 1022 项通过，严格 all-targets Clippy、lib/bin build、fmt/diff 通过；
目录同步缺失的定点 mutant 2 项失败，精确恢复后通过。独立审核、提交与合入复验
见 `/temp/codex/steerbox-validation/event-path-20261122/RECEIPT.md`。
此片不提供生命周期身份固定、多写者协调、跨 store 事务或持久续跑；model/tool、
真实锁文件、RunSummary、State/workspace 替换端仍须独立验收。Phase 1 未完成，不放开 live 写 CLI。

以下三 store 条目保留其独立历史范围，不将其测试数字外推至 EventLog 增量：

2026-11-22 checkpoint/side-effect/trace 安全 I/O 增量（基线 `bc17025`）：限定切片已验收。
三 store 共享 JSONL 追加与历史读取使用 dirfd-relative 逐组件 NOFOLLOW 打开，
同一 fd 验证 regular file 与 nlink=1；每次追加写前同步遍历目录链（含既有目录），
完整追加后同文件 `sync_data` 再最终父目录同步才返回成功。目录屏障随深度增加，
性能成本尚未测量。缺失读取不创建文件或目录；拒绝 symlink、
hardlink、device、FIFO、`..` 和无 basename 路径，非 Unix fail-closed。
每次访问独立 pin，不是 store 生命周期的目录/文件身份绑定。
event/model/tool、真实锁文件、State/workspace 替换端及 RunSummary 普通 JSON I/O 不在本片；
坏尾/失败后重试、并发写者、跨 store 原子性及持久续跑仍未解决。
模块 13 项、集成 54 项、全量 987 项通过，严格 all-targets Clippy、build、fmt/diff 通过；
两名独立生产/规格复审无剩余阻断问题。Linux 验收不等于其他平台已实测。
本片不放开 live 写 CLI，Phase 1 仍未完成。

本轮主仓 `bc17025` baseline 补跑为 959 passed / 0 failed / 0 ignored，退出码 0；
证据为 `/temp/codex/steerbox-validation/runtime-recovery-20261122/baseline-dev-tests.log`
及同目录 `baseline-dev-tests.exit`。这是新片实现前的 baseline，不是本片专项或最终验收，
本片最终验证见同目录 `full-test.log/.exit`、`clippy.log/.exit`、`build.log/.exit`、
`fmt.log` 与 `RECEIPT.md`，不把旧片未完成的 dev 收据倒填为历史完成。

2026-11-12 审计文件同步增量（基线 `904606a`）：checkpoint、side-effect、trace 共享追加路径
在完整记录和换行写入后，对同一打开文件 `sync_data` 成功才返回；错误按阶段/类型收敛。
新增 4 条单测、真实同步失败与三 store 传播、自建子进程 ACK 后 SIGKILL，以及 controller
三处写前同步失败阻止编辑的回归；定向为单测 5 项、集成 3 + 14 + 17 项通过。
master 全量 959 项、严格 all-targets Clippy、lib/bin 构建及 fmt/diff 检查通过；独立复审无
剩余 Critical/Important。提交态和合入后证据以
`/temp/codex/steerbox-validation/audit-sync-20261112/` 交付收据为准。
**未解决目录项持久性、路径安全、并发写者、坏尾/失败后重试、跨 store 原子性或自动恢复**；
trace 逐条同步有尚未测量的延迟成本。本片不放开 live 写 CLI，Phase 1 仍未完成。
下方日期段保留各片当时状态；其中旧称 checkpoint/ledger 缺文件同步已由 2026-11-12 片替代。
三 store 共享 JSONL 目录/路径/历史读取的旧缺口由 2026-11-22 片限定替代；
其他 runtime I/O 与恢复阻塞保留。当前边界见 `CRASH_RECOVERY_BOUNDARIES.md`。

2026-11-09 私有 transcript 库基础：新增独立 write-only fresh-session 存储，默认首次未同步写起 1s 或累计 64KiB 同步；用户消息、请求正文及完整响应在同步成功后 ACK。私有目录/独占 fd 创建、精确正文、序号/持久化水位、容量/敏感检查、定时与故障注入、受控 SIGKILL 已有专项测试。**尚未接入实际 provider、controller、CLI 或自动聊天采集**；无 reader/轮转/完整恢复，不能消除原有 runtime I/O 与 checkpoint 阻塞。具体契约及最终验收证据见 `PRIVATE_TRANSCRIPT_STORE.md`；Phase 1 仍未完成。

2026-11-09 EventLog 重开尾部门禁：拒绝完整 JSON 无末尾换行、截断和未封口空白，不改写/截断原始历史；新增公开错误 `UnterminatedRecord { line }`。最终定向 event 10、state 6、audit 14 项通过，包含已确认 append 后真实 SIGKILL/重开续号、CRLF/空行和 UTF-8 正反例；master 全量 72 个 harness/916 项、严格 clippy、lib/bin build、fmt/diff 通过。这不是写入中途强杀、OS/VM 掉电或完整 controller resume 验收。实际 runtime 安全 I/O、checkpoint/ledger 同步和对账式恢复仍待完成；不得据此放开 live 写 CLI。当前能力、已做未记账风险及后续顺序见 `CRASH_RECOVERY_BOUNDARIES.md`；Phase 1 仍未完成。

2026-11-09 bounded Markdown 门禁增量：补独立 pre-open 十条 runtime/lock 路径与 optional state 检查、workspace canonical/dev/inode 冻结、provider 前后复核和双协议 resolver。保持原 policy/approval/checkpoint/ledger/verification 路径；library 同目录 audit 兼容，不冒充全 workspace 隔离。定向 14+15 项、全量 907 项及严格 clippy/build/fmt/diff 通过；独立审核收据见验证计划。公开检查无写入，实际 run 拒绝仍可能写失败审计；共享 stores 的 runtime by-path 替换并非本片原子保护范围，未来 live 写入 CLI 前必须解决。详见 `BOUNDED_MARKDOWN_RUNTIME_GATES.md`。CLI、live、通用工具、后台及恢复仍未完成，Phase 1 未完成。

2026-11-08 离线只读预检增量：新增 `loop preflight-readonly`，复用实际只读运行入口的参数、配置/profile、授权范围和八条 runtime 目的地门禁。固定摘要明确 credentials/transport/history 均未检查；不解析凭据、不联网、不打开 stores、不预留身份。最终新增 9 项及既有 CLI 8 项定向回归通过，完整验证与审核收据见 `PHASE_1_VALIDATION_PLAN.md`。预检不是执行许可，不检查可写性、历史内容/身份或真实工具结果；获准 live、后台控制、通用写入/Bash 和持久恢复仍未完成，Phase 1 未完成。

2026-11-08 受限只读CLI接线：新增`loop provider-readonly`，显式workspace/路径/迭代授权，参数先于配置解析，八条store/lock/state目标先于open检查；执行后重验冻结scope再投影，投影失败不掩盖原执行错误。生产resolver沿用双协议分派及默认拒绝/显式env；合成双协议工具闭环、实际停止摘要与身份关联已补测。master全量70组/884项、严格clippy、lib/bin build、fmt/diff通过；独立规格与质量安全审核通过，零Critical/Important/Minor。release两轮各86次采样完成：简单CLI启动中位0.680–0.717ms、峰值RSS中位3.24–3.48MiB；注入式只读循环峰值中位4.51–4.59MiB。第一轮启动器污染的RSS字段已废弃，用GNU time独立复测纠正；不是live或daemon idle。用法见`BOUNDED_READONLY_PROVIDER_CLI.md`，测量口径与证据见`CLI_RESOURCE_BASELINE_2026_11_08.md`；live、通用写入/Bash、后台控制与持久恢复仍未完成。下方记录保留各片当时的边界，Phase 1仍未完成。

2026-11-08 bounded只读provider循环：新增`prepare_readonly()`库入口，OpenAI-compatible与Anthropic共用现有resolved多步循环；只允许显式授权的Git发现仓库元数据和Markdown链接检查，action与verifier均在工具执行前检查。Git可发现祖先仓库，元数据不受workspace子树隔离。单TaskRun/Attempt共享迭代、模型、工具与已报告token预算；校验七条外置runtime路径并复核工作区身份，当前仅Unix支持，其他平台fail-closed，非Unix行为尚未实测。补齐实际事件的StateStore/ExecutionQuery与身份关联证据后，规格与独立质量安全终审通过，零阻断项；master重启后全量69个harness/871项、严格clippy、lib/bin build、fmt/diff通过，提交树复验另记持久台账。CLI接线、获准live、通用写入/Bash和跨进程恢复仍未完成；human/no-action是已返回的显式停止，不表示后台worker。详见`BOUNDED_READONLY_PROVIDER_LOOP_CONTRACT.md`与验证计划；Phase 1仍未完成。

2026-11-08 普通foreground失败收尾：OpenAI-compatible与Anthropic两个普通入口在controller创建后遇到配置/模型步骤错误，关闭仍Running的Attempt、TaskRun和Loop，保留原预算、artifact/evidence；终态审计成功后返回原错误，审计失败则返回审计错误且内存已终结。零token上限无模型发送/凭据解析；已Completed后的进度错误不改判失败，其他非Running状态不覆盖。规格与质量安全审核通过，master全量852项及严格clippy、构建、fmt/diff通过。初始启动进度回调失败、Markdown/升档编排、持久恢复和live不在本片内；详见`FOREGROUND_FAILURE_CLOSURE_CONTRACT.md`。Phase 1仍未完成，下方各片保留其当时的范围说明。

2026-11-08 resolved routed候选失败收口：primary/fallback的resolver或候选binding校验失败，均先终结当前Attempt、TaskRun和Loop，再返回原错误；终态审计失败则返回审计错误，内存仍已终结。fallback拒绝保留原失败证据和预算，不创建child、不进行第二次发送。独立规格、质量审核通过；master全量839项、严格clippy、构建、fmt/diff通过。仅此四个出口已修复；普通foreground失败、其他route binding/adaptation出口、持久恢复和live仍不在本片内。见`RESOLVED_ROUTED_FAILURE_CLOSURE_CONTRACT.md`与验证计划；Phase 1仍未完成。下方白名单片的“未完成”描述仅为该片当时边界。

2026-11-08 resolved模型白名单修复：普通resolved共用路径检查实际request与route模型，routed首选在resolver前拒绝未授权模型，fallback在adaptation前及候选选定后复核；拒绝fallback沿用既有失败收口，不创建child、不重置预算，空白名单仍不限制。真实行为RED已复现后修复，master全量835项通过、严格clippy及构建通过；证据见`PHASE_1_VALIDATION_PLAN.md`和`RESOLVED_MODEL_ALLOWLIST_CONTRACT.md`。其他resolver/binding错误收口、后台服务、live及完整Phase 1仍未完成。

2026-11-07 显式foreground升档接线：新增`prepare_upgrade()`，要求profile明确允许自动升级、仅OpenAI-compatible纯观察、由可信宿主提供质量evaluator；复用既有candidate/controller，在同TaskRun内最多两次调用并升相邻一档，共享次数和已报告token预算。新resolver入口使用一个HTTP client，只调用一次历史身份门禁；不会改变旧one-shot/CLI/Markdown/Anthropic行为。独立验收结果以`PHASE_1_VALIDATION_PLAN.md`对应日期记录为准；不代表自动质量采集、CLI自动调度、通用编码循环、完整恢复或live验收，详见`FOREGROUND_EFFECT_UPGRADE_CONTRACT.md`。

2026-11-01 配置/runner接线增量（历史验收，后续增量见上）：顶层`reported_token_limit`缺省/null关闭、0启用并阻止首次发送，错误类型使用字段级固定诊断，不回显非法字符串。prepare冻结重验后的额度，OpenAI foreground、Anthropic foreground及共用Markdown双协议路径在首次调用前统一启用；成功outcome通过只读getter返回私有用量账本快照。现有OpenAI provider CLI沿用配置加载，无新参数；Anthropic/Markdown在本增量中仍是既有注入式库入口。master独立全量783项通过、0失败/忽略，严格all-targets clippy、lib/bin build、fmt/diff均退出0，证据单列于`PHASE_1_VALIDATION_PLAN.md`。每次runner仍新建TaskRun，本限额不是跨运行配额，getter不是持久恢复；当时同ID重跑防护、安全恢复、单请求硬上限、金额预算、生产自动升档、live和完整Phase 1仍未完成。契约见`REPORTED_TOKEN_RUNNER_CONFIG_CONTRACT.md`。

2026-11-01 已报告token门禁库片（历史验收）：`enable_reported_token_budget(limit)`库API默认关闭且只能在首次模型调用前启用；TaskRun持有私有累计账本，resolved普通/fallback/upgrade/continuation共用，unknown不计零、checked累计、重复ID不重发、审计/进度故障阻断。独立边界回归验证实际修复故障后跨入口零新增发送、TaskRun恢复继承及两次升档请求累计。规格、质量与测试增量审核通过，master最终全量64套/774项、严格clippy、lib/bin build、fmt/diff均通过，持久日志见`PHASE_1_VALIDATION_PLAN.md`。该库片本身不是单请求token硬上限、金额预算、生产runner/CLI接线、live验收或Phase 1整体完成；后续配置接线见上方独立增量，契约见`REPORTED_TOKEN_BUDGET_CONTRACT.md`。

2026-10-31 tool-call CLI 复核：`tool-call page <config.json> <offset> <limit>` 查询固定 metadata schema，缺日志返回空页且不创建主 JSONL；沿用 store 锁机制，可能创建父目录和 `.lock`，不是零磁盘写入。正常 append 的 summary 会先脱敏，但读取不对任意导入记录提供通用 DLP。已复现并修复坏记录类型错误回显正文的问题，CLI 现在只报告行号；合成敏感 summary、错误回显、零 limit、越界 offset、1024/1025 边界回归通过。master 在 `/tmp/steerbox-cli-resume-20261031-target` 下执行 `cargo test --locked --offline --test runtime_cli --test tool_call_store`，16 + 14 项通过；不代表 live provider 或完整 Phase 1 已验收。

2026-10-31 profile 增量：可选 typed `effect` 已接入配置 HTTP factory、foreground 和 bounded Markdown 共用装配 helper，支持显式固定档位与严格递增的稀疏映射；配置及公开变异使用前复验，Anthropic 当前明确拒绝该声明。无配置不发送 native 参数，配置 `x_high` 对应 native `xhigh`。foreground 四档/no-effect 与 Markdown 有/无配置验证实际出站 body/hash；非法 Markdown 配置在 prepare 拒绝，零调用、无审计文件且原文不变。真实 loopback 仅在 `#[cfg(test)]` 中向生产共用的 crate-private helper 注入 loopback transport，不宣称公开生产 factory 支持 HTTP；HTTPS 门禁不变。master 在独立 `/tmp/steerbox-profile-master-20261031-target`、jobs=2 下执行 `cargo test --locked --offline --tests --quiet`、严格 lib/bin/tests clippy（`-D warnings`）、lib/bin build、fmt/diff，均退出 0。固定配置不授予自动升级权限；没有 live 调用或真实凭据验收。

2026-10-31 profile 集成复验：保留主仓原 `tool_calls_path()`、tool-call CLI 及备份政策；状态文档文本冲突已精确合并，两个验收记录均保留。master 在独立 `/tmp/steerbox-profile-integrated-20261031-target`、jobs=2 下重新执行上述全量 tests、严格 lib/bin/tests clippy、lib/bin build、fmt、暂存及工作树 diff 检查，均退出 0；独立只读集成审核通过。以上不扩大自动升级或 live 验收边界。

2026-10-31 增量：已实现 `BoundedAdaptationController` 纯状态切片的执行前复核和无 panic 错误处理，以及 `OpenAiCompatibleAdapter` 按精确 wire model 显式 opt-in 的效果参数绑定。默认请求不新增字段，普通/resolved/stream 共用绑定校验，实际请求哈希含 native 参数，prepared 不能绕过当前策略。纯状态机不证明决定来源，也不创建真实 Attempt；同级 fallback 防重放、NeedsUpgrade 自动新 Attempt/RouteDecision 与重新调用、统一质量采集和 live 验证仍未完成。以下旧记录按原日期解释，不能将底层绑定或固定 profile 装配等同完整自适应 runtime。

本增量由 master 在 `3865e52` 基线的隔离工作树重新验收：`CARGO_TARGET_DIR=/tmp/steerbox-adaptive-target CARGO_BUILD_JOBS=2 cargo test --locked --offline --tests --quiet` 全部通过（其中 `adaptive_routing` 22 项、`provider_effect_binding` 8 项、`resolved_provider_model_adapter` 13 项）；相同 target/jobs 下严格 `cargo clippy --locked --offline --lib --bins --tests -- -D warnings` 和 `cargo build --locked --offline --lib --bins` 均退出 0；`cargo fmt --all -- --check`、`git diff --check` 通过。已复核独立需求/质量审核及主审 diff；不使用主目录既有未提交代码，构建产物不写入项目目录。以上仅为 fixture/local 回归，不包含真实帐号、live provider 或完整 Phase 1 验收。

2026-10-31 独立产物目录复验：在 `/tmp/steerbox-effect-final-target`、`CARGO_BUILD_JOBS=2` 下，全量 `cargo test --locked --offline --tests --quiet`、严格 `cargo clippy --locked --offline --lib --bins --tests -- -D warnings`、`cargo build --locked --offline --lib --bins`，以及 fmt/diff 检查均通过。此前在不同修订工作树共用 `/tmp/steerbox-adaptive-target` 后，曾出现测试编译找不到新 API 的失败；该失败不计为通过。共享目录内已查到旧验证工作树来源的库 metadata；推断（高置信度）为跨修订缓存复用，新独立目录源码不变复验通过。后续不同工作树／修订不共用该构建目录。

本次增量核对日期：2026-10-19。以下 provider runner 接线与回归结果已在本轮重新执行；此前历史验证仍按原日期和证据边界解释。

状态核对日期：2026-10-18。`5a51851` 为本次 snapshot 实施基线；当前现场另有已提交的 `8cecdef` restore 审计收口，以及已提交的 ToolCallRecord store/runtime 与安全加固切片（`6b2b0fa`、`106afa6`、`a0f3c05`、`c93deed`）；本批快照与共享 editor 改动验收见文末，提交状态以 Git 记录为准，不把旧全量结果覆盖到新代码。未跟踪的历史审核、参考资料与 benchmark 目录不计入交付。`202cec6` 已加入独立 `ModelCallFailureRecord`、failure JSONL 和 `MemoryStore::read_catalog`，`e754d07` 已加入 controller scoped memory retrieval，`5a51851` 已收紧 controller mutation 前审计门禁；`564db6d` 又加入了 resolved-provider local contract fallback 与显式 endpoint protocol；`d140846` 至 `6f45e11` 收口了 controller restore 的 PolicyGate、ApprovalStore、SideEffectLedger 授权路径及旧兼容入口移除；`8cecdef` 补充了未消费 Once approval 的 blocked/uncertain metadata-only 审计，二者均不继续物理 restore；本轮 provider runner 不属于此前历史验证基线，必须以本轮新增的 focused/full regression 证据核验；验证范围仍以实际执行证据为准，不因文件出现或 subagent 报告自动计入完整交付。

本文是剩余验收的归并视图，不替代 [PHASE_1_CONTRACTS.md](PHASE_1_CONTRACTS.md)、[PHASE_1_IMPLEMENTATION_SCOPE.md](PHASE_1_IMPLEMENTATION_SCOPE.md)、[PHASE_1_TODO.md](PHASE_1_TODO.md) 或 [PHASE_1_VALIDATION_PLAN.md](PHASE_1_VALIDATION_PLAN.md)。对象、身份、授权、事件及恢复语义以 Contracts 为准，范围以 Scope 为准，逐项状态和验收用例分别回查 TODO 与 Validation。

2026-10-20 设计更新：参考项目与交互边界见 [AGENT_REFERENCE_ARCHITECTURE_REVIEW_2026_10_20.md](AGENT_REFERENCE_ARCHITECTURE_REVIEW_2026_10_20.md)。该文档只确认参考仓库入口和设计取舍，不增加已实现能力；紧凑 CLI 输出、统一 ProgressEvent、AI 辅助路由的运行时裁决和 endpoint/auth_ref 输入隔离仍按 TODO/Validation 待验收。

2026-10-20 自适应路由审核：用户要求的主动性纳入 Phase 1，但收敛为当前 TaskRun 内、预算约束下、由确定性质量信号驱动的有限效果升级和低风险 fallback。跨任务在线学习、并行 quorum、自动修改全局路由权重仍属 Phase 2。`EffectLevel`、`QualityAssessment`、`QualityObservation`、`AdaptationDecision` 及 secret-free `plan_adaptation()` 已实现并通过 focused 契约测试；planner 已接入普通 routed 与 resolved routed controller 的 retryable fallback 门禁，质量观察已提供 fail-closed 分类，普通与 resolved model step 的成功/失败/action/verification 结果已写入 metadata-only `model_quality_assessed` 查询事件，父 Attempt 失败证据仍被保留并受总 Attempt 预算约束。NeedsUpgrade 自动效果升级、完整 `AdaptationController` 和根据质量事件自动重路由仍未实现。详细边界见 [ADAPTIVE_MODEL_ROUTING_AND_QUALITY_POLICY_2026_10_20.md](ADAPTIVE_MODEL_ROUTING_AND_QUALITY_POLICY_2026_10_20.md)。

188 项及此前 focused/build/fmt/all-targets 结果仅为历史证据；`e754d07` 和 controller 门禁切片的回归记录见本文末尾，不覆盖本轮 snapshot 代码。未跟踪 benchmark 和历史资料不计入验收。本轮未调用 live provider，不能据本地/fake/localhost 回归宣称真实帐号或完整 Phase 1 通过。当前不提供新的聚合完成百分比：六个交付包的完成边界不等价于可加总的任务数量，且 live provider、真实模型驱动开发任务、跨进程恢复等关键门槛仍未取得本轮完整验收证据；历史 `79.2%` 只能作为当时评估的历史记录，不能引用为当前完成率。

当前可运行的是只读 observation、secret-free fixture 决策、固定只读 recipe（git status、git diff、bounded `read_file`、rg fixed search、Markdown link check），以及经过 `ModelActionEnvelope → PolicyGate → ToolExecutor → verification` 的只读动作闭环。`git status` / `git diff` 使用固定 executable 与固定 argv；recipe 不接受 shell 字符串、额外命令参数或任意 Bash。

controller `execute_workspace_edit_action()` 强制配置 `CheckpointStore` 与 `SideEffectLedger`，先应用生命周期/命令安全边界，再执行 policy 与 mutation 前审计。缺 store、待处理 pause/cancel、终态或 mutation 前审计写入错误均阻止修改，不增加低风险自主模式的审批请求。已有 started/completed/failed/verification_failed metadata 和 before/after hash；缺失 Markdown 链接不产生 verified 成功事件。bounded Markdown controller 现在支持通过 `with_snapshot_store(...)` opt in，在 mutation 前 capture；唯一 controller restore 入口还要求专用 PolicyGate、metadata-only ApprovalStore 的 `Once` 审批和 SideEffectLedger 生命周期。默认路径仍不自动 capture，verification failure 不自动 rollback。snapshot 的显式文件恢复不等于 controller/任务/进程恢复，不确定副作用状态和真实模型 E2E 仍未完成。

ModelRouter 有静态 capability/risk/privacy/cost/latency 约束及 deterministic `RouteExplanation`；routed fixture/model-adapter fallback 与 resolved-provider local contract fallback 均已有 child Attempt 和共享预算，但当前只完成注入式/local transport contract，不等于真实 live-provider fallback、并行调用、代理/中转健康路由或 prompt cache。用户输入已有 bounded `RuntimeTick` 与 controller safe-boundary 接线；StreamReporter 支持 action/progress、非法进度拒绝、逐事件 flush，并可把已验证 provider delta 序列转换为不暴露正文的 lifecycle 进度，增量生命周期桥接也已覆盖 identity、完成顺序和脱敏计数；command submit/show CLI 只返回 metadata 并把 command 持久化到 inbox。新增 `loop provider` bounded foreground 入口，默认仍使用拒绝型 credential resolver；只有显式 `--credential-source env` 才解析 opaque `env:NAME` 引用，因此尚不构成完整真实模型开发任务入口，也不代表 live provider 已验收。`dev markdown` 仍是调用者预先指定路径、原文、替换内容和审批标记的修改／链接验证切片。当前不能作为任意 coding Agent 交付，也不能声明完整 Phase 1 已完成。

## 六个交付包

下列编号表示验收归并，不表示剩余工时、任务条数或完成百分比。
下表为当前（2026-12-28）包级状态，真实调用证据以本文开头 2026-12-28 Markdown、在途取消、
源码提案和 Messages 复验记录为准：
已有干净 HEAD Chat Markdown、在途 stdin cancel 与源码提案正向证据（取消在安全边界应用，不中止
HTTP）；2026-12-28 clean HEAD 取消已关闭，Responses 与 Messages 均取得受限纯观察 live 成功
（Messages 为此前 `UnsafeTermination` 失败后的 reasoning-block 兼容性复验），Messages 原生
工具/SSE、真实跨供应商 fallback、实际账单、通用源码/Bash、同一 TaskRun 源码闭环和常驻控制仍未
验收。本会话四次授权上限共允许 11 次真实调用，实际使用 9 次（首批 Markdown/取消 3 次 + 源码
提案 2 次 + clean HEAD 取消/Responses/Messages 3 次 + Messages 复验 1 次），剩余 2 次未用
（源码提案批次 1 次 + 本次未触发条件复验 1 次，均不可挪用）；未再调用收费模型。

包 5 的增量：宿主可显式传入审批来源，关联快照恢复的策略、单次审批、请求、
终态与副作用记录（82ecba4）。详见[恢复来源](RECOVERY_INPUT_CONTRACT.md#source-boundaries)。
不适用于所有工具或复用授权，不能据此自动续跑。命令待办查询的性能数据见
[验证计划](PHASE_1_VALIDATION_PLAN.md)，不代表跨进程调度吞吐。

| 包 | 交付结果 | 验收层级 | 当前边界 |
|---|---|---|---|
| 1 | 真实网络 transport 与隔离 credential 配置 | 首个受限可用版本门槛 | non-stream OpenAI-compatible/Anthropic HTTP transport、注入式 credential resolver、`EnvironmentCredentialResolver` 的 opaque `env:NAME` 边界、secret-free provider profile binding、Anthropic profile binding、Anthropic library-only foreground runner 和 localhost 安全集成测试已通过；bounded Markdown runner 现在也有 OpenAI-compatible 与 Anthropic injected/fake transport 覆盖；CLI 默认仍 fail-closed，显式 env source 提供受限本地凭据解析；2026-12-28 Chat relay Markdown、clean HEAD 在途取消和源码提案调用已 live（取消在安全边界应用，不中止 HTTP）；Responses 与 Messages 受限纯观察 live 成功（Messages 先失败、后在 reasoning-block 支持后复验）；Messages/Responses 原生工具/SSE/续接与受控失败矩阵仍未交付 |
| 2 | prompt 解析、后端绑定与实际调用审计 | 首个受限可用版本门槛 | opt-in resolved bridge、成功 ModelCallStore 和 adapter-error 的独立 failure JSONL 已接线；routed fixture/model-adapter fallback 以及 resolved-provider local contract fallback 已有 child Attempt、parent lineage、失败 JSONL 保留和共享预算；2026-12-28 干净 HEAD Chat Markdown 与源码提案已通过真实 provider 记录 prompt/route/usage/verification；Markdown 显式单备用 provider-failure fallback 已完成合成/本机跨协议接线与回归；真实跨协议 live fallback、通用自动/多候选 fallback、provider resolver 的其他生产接线和完整恢复绑定仍未交付 |
| 3 | 模型提出受控动作，经策略、执行、验证返回模型 | 首个受限可用版本门槛 | 只读动作已连成 `ModelActionEnvelope → PolicyGate → ToolExecutor → verification` 的 controller 闭环；另有 fake/injected transport 驱动的 bounded Markdown 写入、`markdown_link_check`、checkpoint/trace/side-effect/ModelCallStore 审计切片，并覆盖预算与路径碰撞门禁；2026-12-28 干净 HEAD 已用真实 Chat 完成一次 bounded Markdown 编辑/验证及一次源码提案+独立 operator 隔离审查/apply/字节验证；写后修正跨进程故障验收、双调用真实服务验收、同一 TaskRun 源码反馈、通用源码/文件写入、Bash 或多步 coding loop 仍未交付 |
| 4 | 用户入口、preflight、状态／取消及真实开发任务 E2E | 首个受限可用版本门槛 | fixture CLI、注入式安全进度报告、逐事件 flush、bounded RuntimeTick/controller safe-boundary、独立进程 `command listen` 和 `loop provider`/`loop provider-markdown` 的 `--stdin-commands once` 进程内 stdin 已有；2026-12-28 已取得一次干净 HEAD 受控 Markdown 追加 live 证据，另有 clean HEAD 在途取消、Responses 与 Messages 受限纯观察 live 成功（Messages 复验）；源码提案 preflight/run/独立 operator 审查/apply/verify 一次 live 路径成功；仍缺通用/常驻受限 Agent 入口、同一 TaskRun 源码闭环、通用源码/Bash E2E、streaming、Messages/Responses 原生工具/SSE、fallback、账单 |
| 5 | TaskRun／Attempt、目标／计划修订与 controller 恢复 | 完整 Phase 1 补齐项；fallback lineage／总预算是包 2 前置门禁 | TaskRun／Attempt 领域 schema、父关系、跨 Attempt 总预算校验以及初始 Attempt 到 controller 完成的最小绑定已通过；EventLog 顺序 reopen/追加与 StateStore 同进程 rebuild/persist/load 已有回归证据，StateStore 临时文件和目录同步也已收紧；严格只读 goal/plan revision 投影已接入 Markdown summary 防误报，RecoveryState 可捕获 plan 元数据并由 assess 对账；2026-12-28 新增正式 `goal_revision_created` 事实与 StateStore 对修订预算、心跳、对象版本的重放（含 causation/plan_id/内部计划字段核对和失败前缀对账），并补齐观察修订后立即提交 `task_run_evidence` 与 RecoveryInput 的 plan revision/预算对账；2026-12-29 补齐独立 `plan_invalidated` 生产者与 StateStore 验证；controller 恢复、跨进程 resume 和完整残留历史迁移仍未交付 |
| 6 | 项目范围 recipe／memory／wiki 候选与验证回链 | 完整 Phase 1 补齐项 | LessonCandidate 来源回链、成功工具事件的显式调用 identity、MemoryCandidate/Catalog、JSONL store、scoped retrieval、promotion decision 的 project/policy 锚定、host-only `memory_revoked`/`memory_expired`/`memory_source_revoked` 生产、`model_input` 及基线只读 `local_recipe` `memory_adopted` 审计、observed-only `memory_effect_evaluated`（count，含 local_recipe）生产、显式 `wiki_page_revoked` 生产、Wiki schema、受控 source-readback candidate、可信宿主查询、显式 host-only wiki 检索 PolicyGate 入口、`WikiPublicationStore` 快照/read host adapter、显式 `wiki_revision_published` 事件审计、source-readback 草稿 `wiki_revision_generated` 生成、显式 `wiki_revision_rejected` 审计、显式一次审批 Wiki 发布、项目记忆 v1→v2 版本链及 WorkingMemory 当前计划元数据投影已交付局部切片；compared/完整 memory effect、v2 显式 revoke/expire、v3+ 独立验收、来源变化自动检测/再验证、verified custom recipe／registry、完整 promotion materialization、默认 wiki-first retrieval、低风险发布、发布策略门禁（若有）、完整 published/rejected 生命周期、多 pack 生成及 WorkingMemory 持续闭环仍未交付 |

包 1–4 必须共同通过，才能称为“首个受限可用、连接真实模型的开发 Agent”；该版本只承诺经过验收的工具和任务范围，不承诺任意代码任务。包 5–6 和正式规范中的其余适用验收一并通过后，才可称完整 Phase 1。受限版本仍必须遵守现有 Contracts，不得以分包为理由取消授权、预算、证据或副作用边界。

自动 fallback 是跨包硬依赖：启用前必须先验收包 5 中的新 Attempt、`parent_attempt_id`、原失败证据保留及 TaskRun 总预算约束；切换不能清零既有消耗。首个受限版本缺少这部分时必须关闭自动 fallback，primary 失败按原证据进入明确失败或等待人工，不静默换模型或自动重试。禁用 fallback 不等于通过 Validation V13 的 fallback 用例，也不等于完整 Phase 1 验收通过。

## 包 1：真实网络 transport 与隔离 credential 配置

已有：

- [provider_adapter.rs](../src/provider_adapter.rs) 定义 `ProviderTransport`、OpenAI-compatible 请求／响应、超时和错误分类；[provider_model_adapter.rs](../src/provider_model_adapter.rs) 可将严格 decision/summary 响应转换为既有模型决策，并提供 secret-free `stream()` 事件边界。
- [runtime_config.rs](../src/runtime_config.rs) 已有 model profile、endpoint 和 `auth_ref` 配置字段；fake transport 测试不需要真实认证信息。
- `RuntimeConfig::build_http_provider_adapter` 已将 profile 的 provider／endpoint／model／opaque `auth_ref` 绑定到 `ProviderModelAdapter<HttpProviderTransport<_>>`；factory 不调用 resolver、不读取环境变量、不发起网络请求。
- [http_transport.rs](../src/http_transport.rs) 已提供 non-stream OpenAI-compatible HTTP transport；credential resolver 可注入，生产默认拒绝普通 HTTP，显式禁用 redirect、自动 retry 和 Referer，并限制响应体大小。
- `tests/http_transport.rs` 的 localhost-only 测试已覆盖 credential 失败零连接、请求头／body、HTTPS/loopback policy、redirect、响应上限、timeout 和 streaming 明确拒绝。
- 2026-12-28: 获准真实 Chat 中转调用已发生。干净 HEAD 归档二进制完成受控 Markdown append（1 次模型调用成功）；工作树二进制完成一次纯观察在途 stdin cancel（模型调用完成并保留用量，取消在安全边界应用）。均使用 `env:` 凭据引用，证据未检出凭据正文；见 [LIVE_P14_REVALIDATION_2026_12_28.md](LIVE_P14_REVALIDATION_2026_12_28.md)。
- 2026-12-28 clean HEAD 批次：`79f287b` release 二进制完成一次在途取消（已关闭）、一次 Responses 受限纯观察 live 成功、一次 Messages 到达 provider 后被适配器安全拒绝；后续 `2e0ec83` 的 Messages 复验成功；见 [LIVE_CANCEL_AND_PROTOCOL_REVALIDATION_2026_12_28.md](LIVE_CANCEL_AND_PROTOCOL_REVALIDATION_2026_12_28.md) 与 [LIVE_MESSAGES_RETEST_2026_12_28.md](LIVE_MESSAGES_RETEST_2026_12_28.md)。
- 2026-12-28: 追加授权的一次干净 HEAD 源码提案也在同一 Chat relay 上完成 2 次成功调用、0 失败并产出私有提案；见 [LIVE_SOURCE_PROPOSAL_2026_12_28.md](LIVE_SOURCE_PROPOSAL_2026_12_28.md)。

剩余：

- Chat relay endpoint 与 `env:` credential resolver 已在 2026-12-28 受控调用中实际使用；Messages 与 Responses 均已有受限纯观察 live，Messages 原生工具/SSE/续接、Responses 原生工具/SSE/续接、受控超时/认证/网络失败的 live 矩阵、其他中转配置与非成功响应的安全分类仍待验收；不得把 resolver 返回的 credential 正文写入 registry、prompt、事件、trace、checkpoint、summary 或错误摘要。
- 一次协议或环境的受限纯观察 live 成功不能冒充原生工具、流式、失败分类或其他 endpoint 已验收。
- 验证超时、网络失败、认证失败及非成功响应的终止和安全分类，不把上游敏感正文透传给日志。

可复现验收证据：`cargo test --locked --test config_provider_binding --test provider_model_adapter --test resolved_provider_model_adapter` 已通过 17 项（3+5+9），其中配置绑定 focused 测试为 3 项；全量 test、clippy、build、fmt 和 diff 门禁亦已由 master 复跑通过。这些测试覆盖 secret-free metadata binding、fake 请求体与安全错误分类，不能代替 live 验收。2026-12-28 已记录 Chat/Responses/Messages 纯观察请求的模型标识、用量与安全审计引用（Messages 先失败后由 reasoning-block 支持复验成功）；Messages/Responses 原生工具/SSE、受控失败矩阵和其他 endpoint 仍需在获准环境验证；不记录 credential 正文。

正式依据：Scope「10. 多模型接入最小垂直切片」；Contracts「十一、Secret 与敏感数据边界」；TODO P12；Validation V13。

## 包 2：prompt 真实解析、后端绑定与实际 ModelCallStore

已有：

- [prompt_registry.rs](../src/prompt_registry.rs) 提供 ID/version、role/task binding 和模板登记查询；[model_registry.rs](../src/model_registry.rs)、[model_router.rs](../src/model_router.rs) 与 controller 已有本地规则路由。
- [model_contracts.rs](../src/model_contracts.rs)、[model_call_store.rs](../src/model_call_store.rs) 提供 `RouteDecision`／`ModelCallRecord` 字段校验、独立 append-only 存储及有界 `read_page(offset, limit)` 查询；`main.rs` 已提供独立 `model-call page` 只读入口。
- provider bridge 的固定输出契约位于 system；用户 objective／observation 经 JSON 编码放入 user。该分层修复不等于完整 prompt resolution 或提示注入防护。
- `ReadOnlyLoopController::run_resolved_model_step` 已将 `ResolvedPromptPack`、`ProviderModelAdapter`、`ModelCallRecord` 和 `ModelCallStore` 接成 opt-in 路径；成功、provider 失败、审计写入失败、binding mismatch 和审批阻断均有 focused 回归。
- resolved adapter-error 分支已追加独立 `ModelCallFailureRecord`，成功与 failure JSONL 分开；失败记录不保存原始 provider error，不伪造缺失的 response facts，failure audit 错误 fail-closed。前置 binding/approval 和 routed 等其它失败路径不因此自动获得该覆盖。
- 2026-12-28: 干净 HEAD 的真实 Chat Markdown 调用沿 `ResolvedPromptPack`／route／`ProviderModelAdapter`／`ModelCallStore` 路径记录 1 次成功调用，包含 route、prompt pack、usage 和 verification_status；工作树二进制的一次在途取消调用也保留了成功模型记录；后续 clean HEAD 批次另有 Chat 取消、Responses 成功及 Messages 先失败后复验成功的记录。见 [LIVE_CANCEL_AND_PROTOCOL_REVALIDATION_2026_12_28.md](LIVE_CANCEL_AND_PROTOCOL_REVALIDATION_2026_12_28.md) 与 [LIVE_MESSAGES_RETEST_2026_12_28.md](LIVE_MESSAGES_RETEST_2026_12_28.md)。
- 2026-12-28: 干净 HEAD 源码提案 live 运行沿同一 resolved prompt/route/ModelCallStore 路径记录 2 次成功调用（无失败；输入 2591/输出 493/reasoning 178/上报合计 3084）；后续审查/apply/verify 是独立 operator loop/task。见 live source 文档。

剩余：

- Chat relay 的 provider bridge 与 ModelCallStore 正向路径已获得干净 HEAD Markdown 与源码提案的真实调用证据（源码提案 2 次）；后续批次已获得 Responses 与 Messages 受限纯观察 live 及 Messages 安全失败分类记录。resolved-provider fallback 的生产接线与 live 验收、Messages/Responses 原生工具/SSE 仍未完成。
- 在真实 provider 与 resolved fallback 的生产接入中复用并验收现有 resolver、冻结请求及模板 binding，扩展适用 skill/context 层；干净 HEAD Chat Markdown/源码提案已有 live 正向证据，其他协议与 fallback 尚未验收。
- Chat Markdown/源码提案已记录 prompt pack、route、model call、usage 与 verification 的 live 关联；通用源码/Bash 多步 coding loop、fallback 父链 live 和更完整 output artifact/lineage 仍待完成。
- resolved-provider local contract fallback 已有能力兼容校验、非静默事件、新 Attempt／父链／共享累计预算、失败 JSONL 保留及候选 route/prompt 重新解析；剩余为生产入口接线、相关分支和 live 验收。新增路径仍须复用并单独验收 lineage／总预算门禁，未通过时关闭该路径，不事后补记 lineage。

历史验收记录（非 2026-10-14 复跑）：`cargo test --locked --test http_transport --test model_call_controller_audit --test task_attempt_lineage --test prepared_provider_request --test resolved_prompt --test resolved_provider_model_adapter --test provider_adapter --test provider_model_adapter`，49 passed、0 failed；随后 all-targets/all-features test、clippy 和 build 均退出 0。当前基线复跑见末尾；2026-12-28 Chat Markdown/源码提案与后续 clean HEAD 协议探测及 Messages 复验 live 见上；resolved-provider/live fallback、Messages/Responses 原生工具/SSE、跨进程恢复和完整 coding loop 仍未验收。

正式依据：Scope「10. 多模型接入最小垂直切片」；TODO P2／P12；Validation V13 及「最小验收命令」。

## 包 3：模型提出动作 → PolicyGate → 工具／修改 → 验证 → 下一模型步

已有：

- [model_adapter.rs](../src/model_adapter.rs) 保留旧的 continue_observation／complete_loop／request_human 与摘要兼容接口，并新增可选的 `ModelResponseWithAction`；[provider_model_adapter.rs](../src/provider_model_adapter.rs) 对 action 做严格 JSON、路径、shell 和敏感字段校验。
- [loop_controller.rs](../src/loop_controller.rs) 新增 `run_model_step_with_action`：模型响应中的有限只读 action 会经过 `PolicyGate → ReadOnlyToolExecutor → verification`，并记录 `model_action_started`／`model_action_failed`／`model_action_verified` 事件；旧 `run_model_step` 不执行 action，保持兼容。
- [loop_controller.rs](../src/loop_controller.rs) 已有模型步骤、policy 检查、固定 argv 的只读 `git_status` / `git_diff` 执行，以及事件／trace／side-effect 记录。
- resolved action 与只读工具的持久化审计只保留安全元数据；原始 stdout、stderr、query、路径结果不再进入 EventLog、TraceStore 或 SideEffectLedger。`CommandPoller::poll_many` 和 controller 批量提交接口已限制每个 tick 的命令数，但尚未接入常驻后台 worker。
- [workspace_edit.rs](../src/workspace_edit.rs)、[tool_executor.rs](../src/tool_executor.rs)、[main.rs](../src/main.rs) 已有受审批的 Markdown 精确修改、链接验证、checkpoint metadata 和成功／失败 RunSummary；`WorkspaceToolExecutor` 仅允许注册的 Markdown edit recipe，必须显式 approval，且 PolicyGate 对 baseline profile 返回 `RequireHumanApproval`；[drift_guard.rs](../src/drift_guard.rs) 已有静态对齐／偏离检查。
- 2026-12-28: 干净 HEAD 真实 Chat 调用通过 bounded `provider-markdown` 提出并执行一次 README append；PolicyGate、checkpoint、side-effect ledger、链接验证和成功收尾均通过，模型 usage/verification 进入 `ModelCallRecord`；一次调用，未启用 retry/fallback/feedback。见 live 文档。
- 2026-12-28: 干净 HEAD `provider-source-proposal` 在合成 `src/greeting.rs` 提出精确单行补丁（2 次成功调用、0 失败，`status=proposed`）；随后代理作为隔离工作区的可信 operator 离线审查并批准，独立 loop/task 的 `apply-source-set` 成功（`source_binding=verified_model_proposal`、`verification_result.status=passed`），带完整 source manifest 的 `verify-source` 返回 `verified`、`bytes_verified=true`、`tests_run=false`、验证序号 41。见 [LIVE_SOURCE_PROPOSAL_2026_12_28.md](LIVE_SOURCE_PROPOSAL_2026_12_28.md)。

剩余：

- resolved provider 的 opt-in 路径已接入 `run_resolved_model_step_with_action`：fake provider 响应经 `PolicyGate → ReadOnlyToolExecutor → verification`，最终 `ModelCallRecord` 写入实际 `tool_call_count`、`verification_status` 和错误分类；旧 resolved 入口遇到 action 会 fail-closed。2026-12-28 真实 Chat 的受控 Markdown、源码提案/独立 operator 审查及同一 TaskRun 源码反馈路径已有 live 证据；通用源码/Bash、通用文件写入、完整 artifact 持久化和跨进程恢复仍待完成。
- 扩展文件读／写／edit、Bash 等副作用工具；当前 bounded Markdown runner 已接入模型动作 controller 的 PolicyGate、checkpoint／side-effect ledger、写后验证和失败证据，并在 2026-12-28 有一次干净 HEAD 真实 Chat 成功证据；后续 clean HEAD 在途取消和 Responses/Messages 探测属于纯观察 `loop provider` 证据，不是 bounded Markdown 证据；失败不自动恢复；通用模型驱动多步写入、通用源码编辑与 Bash live 验收仍待完成。通用工具仍必须有 PolicyGate、checkpoint／side-effect ledger、写后验证和失败恢复边界。模型说 complete 不得替代真实验证。
- 将 goal alignment／drift 检查及 ToolCallRecord／VerificationResult 的适用关联接入实际链；限制模型、工具、步骤、重试和无进展，不允许无限自循环。当前只读工具的 raw output 脱敏已接线，`ToolCallOutput::redacted_for_model()` 提供显式的模型交接脱敏边界；多步只读 `run_resolved_model_loop()` 已强制通过该边界构造下一步 observation，全链路审计脱敏验收及通用文件写入／Bash 的副作用验证与恢复仍待完成。
- 写后修正的跨进程故障验收、双调用真实服务验收和通用/跨进程真实任务产物复验仍待完成；bounded Markdown 的 verify-markdown 已覆盖单次干净 HEAD 写入。

可复现验收证据：现有入口为 `cargo test --test loop_controller --test tool_policy --test tool_executor --test workspace_edit --test dev_vertical_slice --test drift_guard`。新增受控闭环验收须让模型提出一次限定文件修改，验证器检查实际产物后将结果回传，最终 summary 可反查各步骤、policy、工具、diff boundary、验证及副作用。另覆盖越界／未注册／未审批的零副作用路径、验证失败后不伪报成功和预算耗尽停止。2026-12-28 已记录一次真实 Chat 模型提出并执行限定 Markdown append、通过链接验证的证据，以及一次真实源码提案+独立 operator 隔离审查/apply/字节验证；这仍不是同一 TaskRun/Attempt 源码闭环、通用文件写入/Bash 或任意源码开发验收。

正式依据：Contracts「八、Verification、Artifact 与 Evidence」「九、错误、失败和恢复」；Scope「2. 软件开发智能体垂直切片」及「第一阶段成功标准」；TODO P4–P10／P13；Validation V3／V6–V10／V14。

## 包 4：用户可运行入口、preflight、状态／取消与真实开发任务 E2E

已有：

- 2026-12-28: 干净 HEAD 归档 release 二进制在 Chat 中转完成一次真实受控 Markdown append（退出 0、验证序号 15、输入 647/输出 313/reasoning 115/上报 960、无失败）；工作树二进制另完成一次纯观察在途 stdin cancel（安全边界应用、loop/task 取消、模型用量 307/95/67/402 保留）。后续 clean HEAD 批次完成 Chat 在途取消、Responses 受限纯观察 live 成功及 Messages 适配器安全拒绝；完整证据见 [LIVE_CANCEL_AND_PROTOCOL_REVALIDATION_2026_12_28.md](LIVE_CANCEL_AND_PROTOCOL_REVALIDATION_2026_12_28.md)。在途取消不中止 HTTP 请求。
- 2026-12-28: 只读统一状态快照 `steerbox status <config.json> [--loop <loop_run_id>]` 已交付；聚合 loops/task/plan、活动命令和有效审批，不写 store、不消费审批、不授权控制；详细字段、过滤、错误脱敏和快照边界见 [RUNTIME_STATUS.md](RUNTIME_STATUS.md)。
- 2026-12-28: 一次追加授权的 clean HEAD 源码提案 live 运行成功（2 次调用、1 次未用），随后在隔离合成工作区完成 operator 审查、独立 loop/task 的 apply 和字节验证；测试未运行、非同一 TaskRun/Attempt、非通用源码/Bash。见 [LIVE_SOURCE_PROPOSAL_2026_12_28.md](LIVE_SOURCE_PROPOSAL_2026_12_28.md)。
- `loop preflight-markdown` 已接线现有 library 纯预检：双协议绑定、1..256 个显式授权文件、十一条审计/状态目的地及 CLI 独立的 runtime/workspace 双向隔离；固定输出明确 `execution=disabled`，无凭据解析、历史正文读取、模型/工具运行或运行文件创建。17 项新测试与既有37项通过，规格/质量审核通过；全量/提交/合入复验见验证计划及外置收据。合同见 `BOUNDED_MARKDOWN_PREFLIGHT_CLI.md`；不关闭下述执行、状态/取消及 live 待办。
- [main.rs](../src/main.rs) 已有 runtime init、config validate、event、execution list/show/page、board、loop readonly/fixture/provider/provider-readonly/provider-markdown、两种 preflight 和 dev markdown；只读 provider CLI 不等于模型驱动编辑。单动作 Markdown 执行 CLI 已通过合成验收，并在 2026-12-28 完成干净 HEAD 真实 Chat append（受控 Markdown 单任务）；仍不等于通用受限 Agent E2E。
- [stream_reporter.rs](../src/stream_reporter.rs) 已接入 readonly／fixture CLI 的生命周期反馈；[execution_query.rs](../src/execution_query.rs) 是 metadata-only detached 历史投影，不是后台 live worker。
- inbox/controller 已支持 pause／resume／cancel 安全边界应用；`ReadCommandReader` 和 Unix `UnixCommandReader` 已把非阻塞 `Read`／stdin/pipe 接到 `CommandPoller` 的 reader 边界，并保留注入式测试路径。`command listen` 将独立进程的真实 stdin 接到持久化 inbox；纯观察 `loop provider` 可用 `--stdin-commands once` 在进程内读取 stdin，调用期间桥线程并发读取并由 controller 在安全边界分类/应用，不能打断在途请求。`provider-markdown` 也已接入进程内 stdin；常驻后台 loop 仍未接线；一次性 `--stdin-commands once` 已由 2026-12-28 真实在途取消证据覆盖（安全边界应用，不中止在途 HTTP；取得该取消证据的是带未提交 approval_clock 加法的工作树二进制）。
- `466c45f` 将进度通知移至命令回执与应用审计之后。若仅通知失败，控制器仍返回 `ProgressReport`，已生效命令的回执保留为 `Applied`。检查任务最终状态时另查运行历史。可用 `cargo test --offline --locked --test loop_controller applied_commands_survive_loop_progress_failure_without_replay` 复验。

剩余：

- 现有受限 CLI 中 `loop provider`／`loop provider-readonly` 已有历史 live，`provider-markdown` 有 2026-12-28 live，`provider-source-proposal` 有 2026-12-28 live 提案并完成独立 operator 审查/apply/字节验证；`examples/relay-profile.json` 是合成示例且 live 使用另一份 relay profile；仍缺能自主选择只读、受控编辑、源码提案等路径的通用受限 Agent 入口；同一 TaskRun/Attempt 源码反馈闭环已有 2026-12-28 真实 Chat relay 单文件合成任务 live（见顶部）。源码提案预检默认不检查 credentials/transport/history；可选 `--check-credential once` 只在本机检查 `env:NAME` 可用性，不验证值/余额、不进入授权摘要；凭据值检查仍由独立 `config check-credential` 负责，transport/live 验证仍未实现。
- 一次性运行已提供 execution 查询、inbox/cancel、安全边界状态和只读统一 `status` 快照，并有一次 live cancel 证据；常驻进程内的实时状态/取消、待安全边界与副作用不确定状态的持续查询、status 到 live worker 的接线及接口返回值仍待完成；取消不能被误报为立即完成或清零预算。
- 接通内部工具／模型阶段的即时反馈；当前 provider `stream()` 取得完整正文后解析事件，不应称为网络增量 streaming。响应灵敏度通过实测记录反馈和取消延迟，不虚构已达到的性能值。
- 干净 HEAD 受控 Markdown 成功、工作树纯观察在途取消、历史失败记录，以及源码提案 + 独立 operator 审查/apply/字节验证（合成工作区、`tests_run=false`）已覆盖一个受控开发任务切片；同 TaskRun/Attempt 源码反馈闭环已于 2026-12-28 完成单文件合成任务 live（见顶部）；下一步是通用源码/Bash 任务（含编译/测试授权和失败/取消）的可复盘 E2E，以及第二次源码提案。

可复现验收证据：现有入口为 `cargo test --test runtime_cli --test execution_query --test stream_reporter --test user_command_inbox`，证明现有切片边界。最终验收必须提供用户能直接复跑的配置／preflight／run／status／cancel 命令、退出码与产物位置，并反查 event、state、trace、checkpoint、side-effect、route、prompt、model call 与 summary。2026-12-28 的 `provider-markdown` 正向调用、`loop provider --stdin-commands once` 取消和 `provider-source-proposal` + 离线审查/apply/verify 已提供真实链路样例（见 live 文档）；`loop fixture`、历史查询及预定义 `dev markdown` 不等于真实 Agent E2E，同一 TaskRun 源码闭环、通用 Agent、其他协议/fallback/账单/常驻控制仍待验收。

正式依据：Scope「当前可执行切片」「12. User steering 与有限 Loop」；TODO P6／P13／P14 及「完成定义」；Validation V11／V13／V14／V18／V19 及「验证通过标准」。

## 包 5：TaskRun／Attempt、目标／计划修订与 controller 恢复

已有：

- [domain.rs](../src/domain.rs) 已有 Task 状态迁移、GoalContract、LoopRun、LoopBudget 和 NoProgressTracker；[board_projection.rs](../src/board_projection.rs) 可重建最小只读 board。
- [user_command_inbox.rs](../src/user_command_inbox.rs) 提供持久化、command_id 幂等和冲突拒绝；controller 目前应用 pause／resume／cancel，其余命令未实现的分支会拒绝。
- [state_store.rs](../src/state_store.rs) 可重建／持久化／reopen loop/step projection；[audit_store.rs](../src/audit_store.rs) 的 checkpoint 是覆盖范围 metadata，不是完整 controller/process snapshot。严格只读计划修订投影见 [plan_revision_projection.rs](../src/plan_revision_projection.rs)；它服务执行摘要与 WorkingMemory 的防误报/只读元数据投影，不作为恢复/续跑合同。
- 私有 `RecoveryState` 现捕获可选 plan 元数据（schema_version、plan_id、plan_revision、goal_revision、stage、object_version），`RecoveryInput::assess` 用严格 plan 投影对账并拒绝缺失/不一致/非法历史；不保存 plan body，仍没有 resumed-controller constructor、不重放计划、不授权 resume，`resume_authorized=false`。
- 2026-12-28 新增正式 `goal_revision_created` task_run 事件与 StateStore 重放：仅非 repair observation controller 生成；事件通过 `causation_id` 绑定内部 `goal_revised_and_plan_replaced`，并核对 goal/plan revision 链、plan_id 连续和内部 payload 字段；StateStore 成功时消费一次 goal revision 预算、更新 heartbeat 和 object_version。正式事件缺失/内部前缀/字段不一致 fail-closed；旧日志不推断或回填。实现与合同见 [PHASE_1_CONTRACTS.md](PHASE_1_CONTRACTS.md) `goal_revision_created` 段和验证计划；该切片当时不包含 controller resume、跨进程恢复、独立 `plan_invalidated` 事件或输出对象版本单调性历史校验；后续已补正式 goal revision object version 单调性（见 2026-12-28 小节）及独立 `plan_invalidated`（见顶部 2026-12-29 小节）。
- 2026-12-28 修订 evidence/预算对账：观察型 controller 在正式事件后立即提交 `task_run_evidence`，使用 refs-count 本地 ID，避免下一次边界重复；追加失败不提交控制状态并阻断 token 预算。RecoveryInput 在存在 plan 时核对 `goal_revisions_used <= max_goal_revisions`、goal/plan revision 均等于 used+1；无 plan 的旧记录兼容。该检查不依赖 StateStore TaskRun 投影、不改变 `resume_authorized`；故本切片当时不包含 `plan_invalidated`，后续 2026-12-29 已补独立 `plan_invalidated`，controller resume 或跨进程恢复仍未实现。
- [workspace_snapshot.rs](../src/workspace_snapshot.rs) 新增 Unix-only 单个既有 UTF-8 Markdown 文件的 capture/显式 restore primitive，并已由 bounded Markdown controller opt in 接线。仅配置 `with_snapshot_store(...)` 时 mutation 前 capture；restore 由 controller 的唯一授权入口显式调用，不是自动 rollback。底层 storage primitive 不接收 approval 布尔值，也不自行决定策略。正文不超过 1 MiB，private record 不超过 6 MiB + 64 KiB，store 在 workspace 外且检查 effective owner/私有权限；正文不进入公共 metadata/错误或自动模型/事件上下文。controller restore 要求 PolicyGate、`ApprovalScope::Once`、controller-run binding、project/goal/canonical workspace/scope/path 绑定、record 完整性和预期当前 content hash 匹配；已检测到的人类后续修改拒绝覆盖。snapshot hash 是 `SHA256(file bytes)`，旧 controller checkpoint 是 `SHA256(relative_path + NUL + file bytes)`，不可混用。权限不是加密/同用户隔离，hash 不是认证；仅保留 Unix permission mode，不保留 inode/owner/ACL/xattrs，不抗恶意并发或保证完整 crash transaction，replacement 后 sync 错误须检查当前文件。

- controller opt-in focused 验收：`tests/controller_snapshot_integration.rs` 17 passed；另有 `workspace_snapshot` 42 项、`loop_controller` 37 项、`workspace_edit_audit_gates` 14 项 focused 回归。覆盖 capture 前失败、公开 root、未配置兼容、非法 hash 不落事件、pre-mutation audit 失败不注册 binding、verification failure 不自动 restore、Paused/terminal 拒绝、authorized restore 的失败边界、snapshot preflight failure 不消费 Once approval、过期 Once approval 的 blocked 审计，以及 post-restore audit failure 的 `side_effect_uncertain` 语义。该证据不扩展为完整 rollback、TaskRun/Attempt、进程/跨进程或外部副作用恢复。
- `restore_workspace_snapshot_with_authorization(...)` 现为唯一 controller restore 入口：使用专用 `restore_workspace_snapshot` ToolProfile，经 `PolicyGate`、metadata-only `ApprovalStore` action fingerprint/consume 和 `SideEffectLedger` 的 `planned → started → completed/failed` 生命周期后才执行 snapshot restore primitive；只读 snapshot preflight 在 mutation 前完成并强制 `ApprovalScope::Once`，损坏/过期/绑定或当前 hash 不匹配时不会消费审批；mutation 前审计写入失败也不会消费审批。审批消费后发生 physical restore 失败不回滚审批；恢复后的审计失败返回 typed `WorkspaceSnapshotAuditUncertain`，不自动 rollback/replay。底层 `WorkspaceSnapshotStore` 仍保留独立低层存储 primitive，但不再接受任何 `approved: bool` 兼容入口；controller 不再暴露 `approved: bool` restore API。

剩余：

- 补齐单 Portfolio／Project／Task／TaskRun／Attempt 及依赖身份；已有初始 Attempt controller 绑定、完成/失败写回，以及 routed fixture/model-adapter 和 resolved-provider local contract fallback 的新 Attempt、父链和共享累计预算。retry/resume/fork、resolved-provider fallback 的生产接线与 live 验收、完整依赖/evidence 投影及跨进程恢复仍待完成。
- 新增 fallback 路径必须复用并单独验收 lineage/总预算门禁，未通过时关闭该路径；不能以包 5 其它修订/恢复尚未交付为理由推迟门禁或新建 controller 补额度。
- 正式 goal revision 预算/心跳/对象版本重放、观察修订后立即提交 `task_run_evidence` 与 RecoveryInput plan revision/预算对账已由 2026-12-28 切片覆盖；独立 `plan_invalidated` 已由 2026-12-29 切片覆盖；相关 steer 创建 GoalRevision、使旧 PlanRevision 失效后重新规划、controller resume 和跨进程恢复仍待实现；无关请求进入独立 Task。补齐 object_version 冲突、审批／接管及 InterruptRequest 的 side_effect_uncertain 分支。
- 从事件和已记录边界恢复 controller 的目标、计划、策略修订、预算消耗及无进展历史；执行恢复前协调 workspace／checkpoint／外部副作用，无法确认时等待人工，不自动重放。

可复现验收证据：现有入口为 `cargo test --test domain_contracts --test board_projection --test user_command_inbox --test state_store --test loop_strategy_controls --test strategy_audit_failure`。新增验收需中断／重启进程后创建正确的新 Attempt，确认目标和计划版本、已耗预算、重复动作历史和已执行副作用未被清零或重做；同一 command 重试不产生第二次修改，版本冲突拒绝。StateStore reopen、同实例恢复审计路径或 start_with_strategy 新建运行均不能替代这项验收。

正式依据：Contracts「四、核心对象关系」「七、命令、幂等与并发」「九、错误、失败和恢复」；Scope「11. Portfolio、Task 与 BoardProjection 最小切片」「12. User steering 与有限 Loop」；TODO P2／P3／P6／P7／P12.1；Validation V2.1／V7／V11／V15–V17／V20。

## 包 6：项目范围 recipe／memory／wiki 候选与验证回链

已有：

- [tool_registry.rs](../src/tool_registry.rs) 已保留 `recipe_ref`；controller 的失败事件内嵌 LessonCandidate，其 source_event_ids 精确引用实际持久化失败事件，已有回归。成功 `tool_call_completed` 事件现在携带与请求/失败一致的 `step_id`/`tool_call_id`；`recipe_candidate` 在显式 ID 存在时按调用 identity 区分后续独立成功，并保留旧日志无字段的兼容路径。新增只读 CLI `steerbox execution recipe-candidate` 查询已持久化失败的 pending_review 候选；无写入、无注册、无晋升。
- [MEMORY_SCOPE_AND_LIFECYCLE_CONTRACTS.md](MEMORY_SCOPE_AND_LIFECYCLE_CONTRACTS.md)、[RAG_WIKI_KNOWLEDGE_COMPILATION.md](RAG_WIKI_KNOWLEDGE_COMPILATION.md) 已规定 scope、来源、生命周期、promotion 和派生知识边界；设计存在不等于运行时已实现。
- `MemoryCandidate`/`MemoryCatalog` 的来源、confidence/lifecycle 和 scope 查询、`MemoryStore` JSONL 及锁内 `read_catalog()` 已有测试。controller 显式检索要求当前 project 与指定 goal/task 匹配，并记录 requested/filtered/used；used 仅表示返回 metadata，事件不复制摘要/source payload，Paused/terminal 或审计错误不返回结果，不自动注入 prompt、promotion 或授权。
- `record_memory_promotion_decision` 已收紧 promotion 决策审计：只允许 project target，且 policy ref 必须唯一指向当前运行中工具为 `promote_project_memory` 的真实同作用域 policy decision；accept/supersede 要求 allow 或 require_human_approval。事件仍为 metadata-only、`materialized=false`，不消费审批、不创建 MemoryRecord。
- Wiki schema 子集和 source byte-readback -> 项目 `WikiPageCandidate` 的事件接线已通过本轮离线定向测试：证据包绑定完整指纹，来源被撤销、workspace 漂移、审计锁不可用、候选事件被篡改及候选早于 loop completion 均拒绝；独立运行的 `@loop:` 事件引用可回放。候选只证明批准的变更字节已回读，未运行目标功能测试，也不代表来源认证、PolicyGate、wiki-first 检索、低风险自动发布或完整 memory/wiki 闭环。
- WorkingMemory 当前计划元数据（阶段、目标/计划修订版本、对象版本及终态/验证序号）已通过严格只读计划投影接入；视图不返回 ID、正文或项目候选，非法计划历史 fail-closed。该扩展不构成本地 recipe/promotion、默认 wiki-first 或完整持续 WorkingMemory 闭环。
- 2026-12-28 增加 host-only `MemoryStore::revoke_project_memory` / `expire_project_memory`：校验激活状态、项目作用域、时间边界，追加既有 `memory_revoked` / `memory_expired` metadata 事件，不消费审批或写正文；读取不自动追加过期事件，失效后检索隐藏但接受历史仍可重建。
- 2026-12-29 更新 host-only `memory_adopted` 生产：`record_project_memory_adoption` 保留 `model_input` 检索链/`model_call_started` consumer/PolicyGate/active record 校验，并新增基线只读 `local_recipe` 采用：要求 `tool_call_completed` 的完整 payload、latest 同 scope `tool_call_requested` 的 identity 绑定、请求前 step/tool policy allow 与最新 block 优先、当前 Goal 允许/禁止语义与附加 `ToolCallRecordStore` 的 completed 记录，并把已验证 payload step 复制到事件；缺失/错配 provenance 均 fail-closed。事件不含摘要，不注入 prompt、不授予权限。2026-12-29 后续 observed-only effect 切片已支持 `local_recipe` 历史采用；compared/baseline 与 verified custom recipe/registry 仍未支持。
- 显式可信宿主 Wiki 检索已接入 controller：调用方提供已授权 scope、已发布页面快照和来源状态，host-only `retrieve_project_wiki` 经 PolicyGate 后先记录含授权 scope 的 run-bound `wiki_retrieval_requested`，再复用 `query_project_wiki`。它不是默认检索路径，不自动发布、promotion 或 prompt 注入；控制器路径的 wiki 复核/失效事件已绑定 loop/task_run/attempt 与 retrieval/policy 引用，直接查询仍保持项目范围无运行绑定。
- 2026-12-29 新增受信 `WikiPublicationStore` 与 `WikiPublicationStoreHost`：append-only 快照存储校验完整 Published/Published project 快照与 revision 链、拒绝重复/覆盖/缺链/乱序和畸形/不安全记录，并把当前 publications 提供给既有 `query_project_wiki`；授权、来源状态和时钟仍由 authority host 提供。不自动发布、不生成 revision、不消费发布审批、不写 EventLog 发布审计。
- 2026-12-29 新增 host-only `record_project_wiki_revision_published`：仅对 store 当前精确快照追加 metadata-only `wiki_revision_published` 审计事件，deterministic ID、精确重放、冲突/重复/快照竞态 fail-closed；不修改 store、不生成/发布 revision、不消费审批、不建立默认 wiki-first 或低风险自动发布。
- 2026-12-29 新增 host-only `generate_project_wiki_revision`：从唯一精确匹配的 source-readback candidate 生成确定性 Draft/Pending 草稿并写 metadata-only `wiki_revision_generated` 事件；candidate event 时间（>= candidate.created_at 且 <= as_of）、生成事件序号严格晚于 candidate event、canonical 重放、来源撤销和冲突均 fail-closed；不写发布 store、不发布/审批、不建立默认 wiki-first 或自动发布。
- 2026-12-29 新增 host-only `record_project_wiki_revision_rejected`：仅对已生成 Draft/Pending 草稿和关闭 reason_code 追加 metadata-only `wiki_revision_rejected`，要求唯一 canonical generated event 先于拒绝、as_of 不早于生成时间、精确重放和冲突/重复 fail-closed；不写 store、不产生 published、不消费审批、不自动发布、不授权读取/来源。
- 2026-12-29 新增 `project_wiki_publish_capability` 与 host-only `publish_project_wiki_revision`：exact generated Draft/Pending + 只读一次审批记录 -> Published/Passed/Published store 快照 + 既有 `wiki_revision_published` 审计；store 缺失 append、相等跳过、不同拒绝，store/audit 部分状态可重试且不再次消费审批；不建立低风险自动发布、默认 wiki-first、发布策略门禁或授权。

剩余：

- 实现 baseline recipes 及 `ToolUseErrorEvent → LessonCandidate → verified local recipe` 的候选链；tool call 能关联 recipe ID，提升有验证、版本和回滚引用，不自动修改全局 policy。
- 在显式 revoke/expire、来源撤销、`model_input` 与基线只读 `local_recipe` 采用及 observed-only（含 `local_recipe`）效果生产已补的基础上，继续补齐 compared/完整 memory effect、版本替代/再验证、来源自动检测、工作内容、PolicyGate、发布与检索激活的完整闭环；检索不应自动改变信任或访问权限。
- 在受信快照 store、显式查询、发布审计、source-readback 草稿生成/拒绝审计和显式一次审批发布基础上，补齐默认 wiki-first 优先路径、发布策略门禁（若有）、完整 published/rejected 生命周期、多 pack/RAG 策略驱动生成与低风险项目页自动发布事件闭环；高风险、global、cross-project 只产生候选，不自动提升。

可复现验收入口：`cargo test --test memory --test memory_store --test loop_controller --test tool_policy` 覆盖候选 metadata、catalog 加载、scoped retrieval 审计和失败来源/registry 边界。完整验收仍需从失败生成并验证 local recipe，从验证形成项目 memory/wiki 候选并反查 EvidencePack，验收 PolicyGate、expiry/revalidation 和 promotion 事件；当前不能称为 memory/wiki 完整通过。

正式依据：Contracts「十三、Memory Contract 边界」；Scope「9. Baseline Tool Recipes」；TODO P3 Memory／Wiki 与 P11；Validation V12；上述 Memory 与 RAG/Wiki 补充规范。

## 验收记录与范围保护

2026-10-12 master 历史复跑记录：`loop_controller` 31 项、`runtime_cli` 11 项、`stream_reporter` 12 项、`tool_executor` 11 项、`tool_policy` 7 项、`workspace_edit` 11 项、`model_router` 11 项通过；当时新增 checkpoint/SideEffectLedger assertions、缺失链接验证失败门禁和 deterministic route explanation，focused clippy、rustfmt 和 `git diff --check` 通过。此为历史现场，不代表 2026-10-14 当前状态；当时未审核 acceptance、before-state hash 和 fallback 的判断已被后续实现/验收取代。当前仍未验收 live provider/live fallback、完整恢复、并行多模型、代理/中转、prompt cache、Bash 或常驻 worker；resolved-provider local contract fallback 已在 `564db6d` 中通过 focused tests，但不等于 live provider 验收。

每包交接记录应给出代码基线、实际执行命令、结果／退出码、产物位置与证据引用、已验证范围及未通过项。全量测试通过是回归证据，不能替代真实 provider、真实任务或跨进程恢复的专门验收。

2026-10-14 `e754d07` 基线重新执行了 `CARGO_TARGET_DIR=/tmp/steerbox-phase1-target CARGO_BUILD_JOBS=2 cargo test --locked --offline --tests --quiet`（507 passed、0 failed）和 `cargo clippy --locked --offline --lib --bins --tests -- -D warnings`（退出码 0）。这是本地/fake/localhost 回归，不包括 live provider 或完整 Phase 1 验收；后续源码变化须重新执行。项目原有 `target/` 目录仍存在，本轮构建输出在 `/tmp`，没有删除用户既有产物。

同日 bounded Markdown controller 前置门禁修补由 master 测试先行验收：修补前 `workspace_edit_audit_gates` 为 4 passed/10 failed，失败证实缺审计或停态仍会修改文件；修补后 14 passed，连同 `loop_controller` 37 项与 `loop_approval` 4 项通过。最终 master 全量 `cargo test --locked --offline --tests --quiet` 为 51 targets、521 passed、0 failed；`cargo clippy --locked --offline --lib --bins --tests -- -D warnings`、`cargo build --locked --offline --lib --bins`、`cargo fmt --all -- --check`、`git diff --check` 均退出 0。编译/测试统一使用上述 `/tmp` target 和 jobs=2。代码及测试经独立审核，修补只覆盖 mutation 前拒绝，不提供 post-mutation rollback 或完整 Phase 1 验收。

本轮 `5a51851` 基线后的 snapshot focused 验收由 master 提供：`workspace_snapshot` 42 项、`workspace_edit` 11 项，合计 53 passed。复现命令：`CARGO_TARGET_DIR=/tmp/steerbox-phase1-target CARGO_BUILD_JOBS=2 cargo test --locked --offline --test workspace_snapshot --test workspace_edit`。新增覆盖 restore 错误分类、当前目标 hardlink、store 祖先被替换为 symlink，以及 foreign-owner store/record 拒绝；master 确认本次 effective UID 为 0，ownership 测试实际执行且 chown 仅涉及 TempDir。replacement 后 sync 故障仍未登记独立注入测试，不能据此声称完整恢复或 Phase 1 完成。

本轮 snapshot 全量回归由 master 实际完成：使用 `/tmp/steerbox-phase1-target`、jobs=2，`cargo test --locked --offline` 退出 0，日志 `/tmp/steerbox-phase1-snapshot-full-20261014.log` 汇总为 563 passed、0 failed、0 ignored；53 段 test-result 包含 0 项 doctest 段，不等于 53 个测试 targets。`cargo clippy --locked --offline --lib --bins --tests -- -D warnings`、lib/bin build、`cargo fmt --all -- --check` 和 `git diff --check` 均由 master 确认退出 0。此为本切片回归证据，不覆盖 controller snapshot 接线、实际 live provider、跨进程恢复或完整 Phase 1；后续源码变化必须重新验收。

2026-10-15 provider foreground runner 切片由 master 重新验收：`CARGO_TARGET_DIR=/tmp/steerbox-phase1-provider-review CARGO_BUILD_JOBS=2 cargo test --locked --offline --test provider_foreground_runner --test loop_controller` 通过（6 + 37）；同一 target 下 `cargo test --locked --offline --tests --quiet` 全量离线回归退出 0，`cargo clippy --locked --offline --lib --bins --tests -- -D warnings`、`cargo fmt --all -- --check` 和 `git diff --check` 均退出 0。该证据覆盖 bounded library runner、resolved controller wiring、错误审计脱敏和本地/fake 回归；不覆盖真实 credential resolver、live provider、真实模型驱动编辑或完整 Phase 1。

2026-12-18 Wiki schema 与 source-readback candidate 切片由 master 实际复验：定向 `cargo test --locked --offline --target-dir /tmp/steerbox-phase1-20261218 -j 1 --lib --test wiki_contracts --test source_patch_apply_cli -q` 通过（314 + 16 + 76）；全量 `cargo test --locked --offline --target-dir /tmp/steerbox-phase1-20261218 -j 1 --tests --quiet --no-fail-fast` 全部测试通过。全目标 `cargo clippy --locked --offline --target-dir /tmp/steerbox-phase1-20261218 -j 2 --all-targets -- -D warnings`、`cargo fmt --all -- --check`、`git diff --check` 通过。

首次全量测试中 `model_fixed_and_comment_run_isolated_build_and_test_once` 在测试目录检查处失败（`test_dir=false`），该用例单独复跑、同目标 16 项及全量复跑均通过。另有一次模型调用存储锁测试报 `WouldBlock`、两项发布历史测试间歇失败，单项复跑均通过。上述失败的共同原因未确认。`-j 1` 仅限制构建并发，本次全量未指定 `--test-threads=1`。

候选从完成的 source byte-readback 和当前工作区字节生成，校验撤销、事件 ID 别名、时间顺序、幂等回放、来源摘要和独立运行 scoped ID；追加/同步确认不确定时返回独立错误，要求重试前核对事件日志。此验证不代表功能测试运行、通用来源认证、PolicyGate/expiry/revalidation、wiki retrieval、自动发布、live provider 或完整 Phase 1。

2026-10-16 bounded Markdown protocol coverage：`CARGO_TARGET_DIR=/tmp/steerbox-phase1-target cargo test --locked --offline --test provider_markdown_runner` 通过（11 项），新增 Anthropic injected transport 的 provider-specific wire 与受限 Markdown 写入验证；同一轮全量 `cargo test --locked --offline --tests --quiet` 重跑通过，首次全量运行中出现的 `approval_contract::once_approval_expires_before_consumption` 时序失败随后单测重跑和全量重跑均通过，未归因于本改动。该证据仍不覆盖 live Anthropic、真实 credential 或真实模型驱动编辑。

2026-10-15 recovery focused 验收：`CARGO_TARGET_DIR=/tmp/steerbox-recovery-audit CARGO_BUILD_JOBS=2 cargo test --locked --offline --test state_store` 通过（6 项），并新增 `CARGO_TARGET_DIR=/tmp/steerbox-phase1-target cargo test --locked --offline --test event_log_recovery`（1 项）验证 EventLog 关闭后重新打开、保留历史并从下一序号追加。该证据仍仅覆盖顺序 reopen 与同进程 StateStore 持久化，不覆盖多进程追加安全、崩溃尾部修复、controller resume 或统一长程恢复。

同日持久化收紧：EventLog 将事件正文与换行合并为一次 `write_all` 后 `sync_data`；StateStore 使用独占临时文件、`sync_all` 后 rename，并在 Unix 上同步父目录。此举缩小 partial-tail／rename durability 窗口，但不提供跨进程锁、崩溃尾部修复或 controller resume 保证。

这六包不新增 SQLite 迁移、多 agent、TUI/Web、分布式 worker、向量／图数据库或无审批自动进化的交付要求。现有 JSONL／JSON 切片应先闭合规范要求，存储迁移不能替代真实模型闭环。CCG 和其他参考项目仅提供可核查的设计线索，不作为已证明最优的性能 benchmark，也不改变 Phase 1 正式范围。

2026-10-17 受控命令 recipe 增量由 master 验收：新增 baseline `git_diff`，仅接受 `{"scope":"workspace"}`，固定执行 `git diff --no-ext-diff --no-color --`，不接受 shell 字符串或额外 argv；沿用 workspace 校验、5 秒超时和 16 KiB stdout/stderr 上限。`tool_executor` focused 14 项、`tool_policy` 2 项、`tool_capability_display` 12 项通过；`cargo test --locked --offline --all-targets --quiet`、`cargo clippy --locked --offline --all-targets -- -D warnings`、`cargo fmt --all -- --check`、`git diff --check` 均通过。该切片扩大的是受控只读 recipe，不是任意 Bash、文件写入、live provider 或完整 coding loop。

历史记录（2026-10-17）模型交接脱敏边界增量：`ToolCallOutput::redacted_for_model()` 对 summary 与结构化 result 使用本地 `Redactor` 生成副本；超限或脱敏错误直接返回错误，不静默转发原始结果。`tool_executor` focused 16 项通过，覆盖正常敏感字段脱敏与超限 fail-closed。该 API 尚未替代未来多步 loop 的强制接线，也不宣称完成全链路 DLP 或 live provider 验收。

2026-10-18 event history 分页增量：`event list <config.json> [offset limit]` 在提供分页参数时使用 `EventLog::read_page`，只加载请求页；不提供参数仍保留兼容的全量读取。`runtime_cli` 14 项、`cargo test --locked --offline --all-targets --quiet` 和 `cargo clippy --locked --offline --all-targets -- -D warnings` 均通过。该分页是 detached history 查询，不是 live cursor、后台 worker 或跨进程恢复。

2026-10-18 file-write verification recipe 增量：baseline 新增只读 `file_write_verification`，只接受 workspace 内 `path` 与 `sha256:<64 hex>`，最多读取 2 MiB 计算 SHA-256，返回 expected/actual hash 与 `verified`，不返回文件正文；模型 action 映射、非法 hash、越界路径和不泄露正文均有回归。`tool_executor` 18 项、`tool_policy` 12 项、`tool_capability_display` 12 项通过；全量 all-targets、clippy、fmt 和 diff 检查通过。该 recipe 仅验证已有受控写入结果，不扩展为通用 file write、Bash 或 live provider。

2026-10-18 模型工具结果交接增量：controller 新增 `run_model_step_with_tool_output()` 与 `run_model_step_with_tool_results()`，在 legacy `ModelAdapter` 下一次调用前对 action/verification 的 `ToolCallOutput` 分别执行本地规则脱敏，并对组合 JSON observation 施加 64 KiB 总大小门禁；脱敏失败、序列化失败或超限均在 adapter 调用前 fail-closed。`loop_controller` 41 项、全量 all-targets、clippy 和 `git diff --check` 均通过。本切片仍不是完整多步 coding loop：resolved provider 路径尚未强制接入该 handoff，`ResolvedPromptPack` 尚未提供不可变下一步派生，启发式 Redactor 也不是完整 DLP；因此不能据此声明全链路模型出站安全或 Phase 1 完成。

历史记录（2026-10-18）resolved handoff 增量：`ResolvedPromptPack::next_step()` 以不可变方式保留 system/developer/provider/model 绑定、objective 和 context package，只替换 user observation，并重新计算 `rendered_messages_hash` 与 `prompt_pack_id`；controller 新增 `run_resolved_model_step_with_tool_results()`，先对 action/verification 结果脱敏和做 64 KiB 总大小门禁，再派生新 pack 后调用 resolved adapter。OpenAI-compatible capture transport、超限 fail-closed、旧 pack 不变和 pack identity 更新均有 focused 回归；`resolved_prompt` 21 项、`model_call_controller_audit` 21 项通过，clippy 通过。本入口仍是“已执行结果 → 下一次 resolved 调用”的受控桥接，不是自动多步 loop；现有单步 resolved action 执行路径仍未自动串接下一步，也不覆盖 live provider 验收或完整 DLP。

2026-10-18 bounded resolved loop 增量：新增只读 `run_resolved_model_loop()`。它复用每次 resolved step 的 `prepare_step_action`、预算、UserCommandInbox 安全边界、no-progress 检查、PolicyGate、ToolExecutor、verification 和 ModelCallStore；只有 `ContinueObservation + 已验证只读 action` 才会生成脱敏 observation、派生新 prompt pack 并继续下一次 provider 调用；`CompleteLoop`、`RequestHuman` 或无 action 的 `ContinueObservation` 都停止，不空转。action/tool 标识符现在限制为短安全 ID，handoff 入口校验 prior request 与 pack/controller 身份一致，bounded loop 入口也执行同一 lineage 校验；每轮 step ID 按固定基线递增生成，不嵌套重复；sequence capture、pack identity 递增、unsafe identifier fail-closed 和第二次调用前边界均有回归。该 loop 仍只覆盖只读动作，不包含 workspace-edit 自动 loop、live provider、Anthropic capture、完整 resume/fork 或完整 DLP。

2026-10-18 bounded loop 生命周期收口：`ResolvedModelLoopOutcome` 新增结构化 `stop_reason`，对 `CompleteLoop`、`RequestHuman` 和“无 action 的 ContinueObservation”写入 metadata-only `resolved_loop_stopped` 事件；预算达到 `max_iterations` 时保留既有 `BudgetExhausted(Steps)` 返回语义，并追加 `resolved_loop_stopped(reason=budget_exhausted)`，不把本次 bounded invocation 假装成完整 loop 终态。新增 focused 回归覆盖三类正常停止、停止事件和 provider 调用次数；loop 仍保持只读边界，未实现 workspace-edit 自动 loop、自动恢复、live provider 或跨进程 resume/fork。

2026-10-18 workspace recovery signal 增量：workspace-edit 的两条 verification failure 路径在 checkpoint 写入后追加 metadata-only `workspace_recovery_required` 事件，包含 `restore_required`、`uncertain`、相对路径及 snapshot/side-effect 引用；不自动 rollback，不改变现有显式授权 restore 边界，不写入文件正文、原始 tool output 或敏感参数。新增 `SideEffectAuditStatus::Uncertain`：兼容解析 `uncertain`／`side_effect_uncertain`，并禁止该状态自动执行；restore 后审计追加失败改为 typed `WorkspaceSnapshotAuditUncertain`。`audit_store` 与 snapshot integration focused 回归通过。该切片仍不是跨进程恢复、自动补偿、自动 replay 或完整人工处理状态机。

2026-10-18 workspace mutation progress 增量：受控 workspace-edit 在 mutation 前后增加 `ProgressSubject::Tool` 的 `Started/Completed` 生命周期，固定 subject id 为 `{step_id}:workspace_write`，固定摘要不包含路径、正文、参数或原始错误；mutation 执行失败时发送 `Failed`，verification 仍沿用独立只读工具进度。当前 snapshot integration focused 为 17 项通过；这只是 UI/后台可观测性，不改变 checkpoint、approval、恢复或自动 rollback 边界。

2026-10-19 ToolCallRecord runtime 与存储安全加固增量：`ToolCallRecordStore` 以 metadata-only JSONL 持久化受控只读工具和 bounded workspace-edit 的 `started`、成功的 `completed`、失败的 `failed` 生命周期；记录只包含固定 11 个 metadata 字段，summary 经过本地 fail-closed 脱敏，不保存 raw output、arguments 或原始错误正文。分页 `limit` 受 `MAX_TOOL_CALL_PAGE_SIZE = 1024` 硬上限保护；静态 symlink/非 regular 路径拒绝之外，Unix 打开使用 `O_NOFOLLOW|O_NONBLOCK`，并基于已打开文件描述符校验 regular、当前 owner 与 owner-only 权限；主 JSONL 与 `.lock` sidecar 均显式创建为 `0600`，读写通过 advisory lock 串行化，覆盖并发追加不产生半行的回归。只读工具先追加 `tool_call_requested`，使用该 EventLog append 返回的 sequence 生成 `{loop_run_id}:tool:{request_sequence}:{step_id}:{tool_id}` 运行内 `tool_call_id`；bounded workspace-edit 则使用 `model_action_started` 的 EventLog sequence 生成同格式 identity。每个 mutation 调用的 started/completed/failed 复用同一 ID；verification 继续作为独立只读工具调用，使用自己的 sequence 和 identity；同一 step 重复调用因 sequence 不同而获得不同 ID。identity 组成字段复用现有安全 ID 规则（ASCII 字母数字及 `-_.:`，单字段最多 128 字节），最终 `tool_call_id` 另受 512 字节上限保护；非法 identity 在 policy、checkpoint 或请求事件前 fail-closed。该 identity 仍不是跨进程全局 UUID、恢复键或 correlation/causation 替代物。focused 验收为 `tool_call_store` 14 项、`tool_call_store_runtime` 4 项；`loop_controller` focused 另覆盖 workspace-edit mutation/verification 生命周期及非法 identity 回归。新增只读 CLI `tool-call page <config.json> <offset> <limit>`，通过 RuntimeConfig 派生同目录 `tool-calls.jsonl` 并复用 store 的 metadata-only 脱敏和 1024 页大小上限；当前路径的父目录仍依赖受信配置，尚未实现 private-root/父目录链约束或 Windows 等价 ACL/reparse-point 防护；该切片不等于通用 ToolExecutor、Bash、live provider、跨进程恢复或完整 DLP。

2026-10-18 bounded resolved loop 零迭代边界：`max_iterations == 0` 现在先执行 request/pack/controller lineage 校验，再写入 metadata-only `resolved_loop_budget_exhausted` 与 `resolved_loop_stopped(reason=budget_exhausted, iterations=0)`，随后返回既有 `BudgetExhausted(Steps)`；不会调用 provider，也不把未校验请求的事件写入日志。model-call controller audit 28 项通过；该修补仍不扩展为多进程恢复、workspace-edit 自动 loop 或 live provider 验收。

2026-10-18 bounded resolved loop 用户进度增量：`RequestHuman` 与“无已验证 action”停止分支现在向现有 `ProgressSink` 发送 metadata-only `ProgressSubject::Loop + ProgressStatus::Progress`，subject id 使用 loop id，摘要固定为 `bounded resolved loop stopped: request human` 或 `bounded resolved loop stopped: no verified action`；不重复 `CompleteLoop` 已有的 Loop/Completed，不把 budget exhaustion 伪报为 Failed。model-call controller audit 29 项通过；这只是用户可见停止提示，不改变 EventLog、loop status 或 provider/live 验收边界。

2026-10-19 provider runner ToolCallRecord 接线增量：OpenAI-compatible foreground、Anthropic foreground 和 bounded Markdown runner 均从 `events.jsonl` 同目录派生并接入 metadata-only `tool-calls.jsonl`；bounded Markdown focused 回归现在断言 mutation 的 `started/completed`、verification 的独立 `started/completed`，以及 verification 失败时的 `started/failed` 和 identity 分离。`provider_foreground_runner` 8 项、`provider_markdown_runner` 11 项通过；这仍是注入式 fixture/local transport 验收，不是 live provider、真实多步 coding loop、CLI 默认接线或完整 Phase 1 验收。

前述“2026-10-19 ToolCallRecord runtime 与存储安全加固增量”为历史切片，不能作当前父链结论；其 NOFOLLOW|NONBLOCK 表述须收窄：
旧源码仅在非 create 打开时添加 NONBLOCK，append/lock 的 create 打开并非全部具备。
2026-11-22 T1 才统一接安全 helper 的非阻塞打开及父链约束；T1 当前状态见本文开头。
这仍不建立 runtime private-root confinement 或 Windows 等价 ACL/reparse-point 防护。

2026-10-18 memory candidate recording 增量：controller 新增显式 `record_memory_candidate`，先校验当前 project/goal/task scope 与 EventLog source-event identity，再 append caller-owned `MemoryStore`，成功后写入 `memory_candidate_write_requested`/`memory_candidate_written`，存储失败写入固定错误分类的 `memory_candidate_write_failed`（best-effort）。事件只保留 candidate identity、scope/confidence/lifecycle、source count 和 provenance kind，不写 claim summary、source payload 或敏感正文；不实现 promotion、MemoryRecord、PolicyGate 授权、prompt 注入或跨存储原子事务。loop_controller 44 项通过；该切片关闭 candidate 写入回链，不代表 memory/promotion 完整完成。

2026-10-18 promotion decision audit 增量：新增 `MemoryPromotionDecision` 与 controller `record_memory_promotion_decision`，只在当前 scope/source 校验、policy decision ref、decision basis 脱敏和 accept/supersede validation refs 门禁通过后写入 metadata-only `memory_promotion_decision_recorded`。事件保存 decision、scope、candidate/policy/approver 引用计数及脱敏 basis hash，明确 `materialized=false`；不改变 MemoryStore candidate 状态、不创建 MemoryRecord、不授权、不注入 prompt，也不实现 rollback/supersede 状态迁移。loop_controller 45 项、全量 all-targets、clippy、fmt 和 diff 门禁通过；promotion/materialization 仍未完成。

2026-10-31 决策拒绝分类前置：两协议 parser 新增无正文 typed 拒绝诊断，明确区分语法/结构/空摘要/动作合同/脱敏失败；公开 Rust 解析错误契约改变，无旧错误 shim。分类只表示首先拒绝，不授权升级；controller 仍写原 `response_unmappable` 失败类别、`failed/insufficient_evidence` 质量，回归验证一次 send/一次 Attempt、无 fallback 且审计无正文。Anthropic 安全组合测试在需求预审后补齐。master 在独立 `/tmp/steerbox-decision-master-20261031-target`、jobs=2 下对最终冻结版本执行全量 `cargo test --locked --offline --tests --quiet`、严格 lib/bin/tests clippy（`-D warnings`）、lib/bin build、fmt/diff，均退出 0。主仓组合集成后，再在该主仓自己的 `/tmp/steerbox-profile-integrated-20261031-target` 重跑相同全量门禁，全部退出 0；独立集成检查确认保留 profile 接线、原工具 CLI 及未跟踪报告。解析失败后的 usage/hash 保留、token/成本预算、自动升级闭环及 live provider 均不属于该交付。
