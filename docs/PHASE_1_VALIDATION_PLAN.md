# Phase 1 Validation Plan

## 2026-12-30 持久 inbox 严格只读检查验证

隔离 tmpfs `/temp` 下执行 `cargo test --locked --offline --test user_command_inbox -- --test-threads=1`：
37 passed；新增覆盖缺失/空/正常多行、重复与冲突身份、未封口、1 MiB 行上限返回 Limit、严格状态规则与
宽松 writer 的已知差异。严格 Clippy、rustfmt、diff check 通过；未跑全量套件、未调用模型。该检查是
只读诊断，不验证锁竞争/metadata 竞态（实现会 fail-closed 为 Unavailable），不授予恢复/派发授权。

## 2026-12-30 provider timeout 只读推荐预览验证

隔离 tmpfs `/temp` 下执行 `cargo test --locked --offline --bin steerbox -- --test-threads=1`：209 passed；
新增 `timeout_recommendations` 单测覆盖 30 个慢样本触发增加、快样本不增加、29 个样本不足、未配置
固定 timeout 四类结果；严格 Clippy、rustfmt、diff check 通过。只读运行于最终两 cycle 项目返回
6 样本、p95/p99=27981ms、`fixed_timeout_not_configured`。命令不修改运行超时、不重试、不联网、
不调用模型；未实现运行时自适应 resolver 或全局 metadata store。

## 2026-12-30 provider 可靠性只读报告验证

隔离 tmpfs `/temp` 下执行 `cargo test --locked --offline --bin steerbox -- --test-threads=1`：208 passed；
针对新增聚合函数的 2 项单测通过，严格 Clippy、rustfmt、diff check 通过。手工只读运行
`model-call reliability` 于最终两 cycle 项目，得到 6 成功/0 失败、p50=6778ms、p90=p95=p99=max=27981ms，
并保留读数为 6 个延迟样本的边界。测试覆盖百分位、未测量延迟、失败 stage/class 计数、重复 ID
及私密/不安全标识拒绝。未运行全量套件或真实付费模型；报告不是供应商官方 timeout，也不自动
调整 timeout 或重试。

## 2026-12-30 per-profile provider timeout 配置验证

隔离 tmpfs `/temp` 下运行 `config_provider_binding`（16 passed）、`source_patch_apply_cli`（91）、
`source_proposal_preflight_cli`（15）、lib（486 passed/1 ignored，含工作树预先存在的
approval_clock 测试）和 bin（206）；严格 Clippy、rustfmt、diff check 通过。验证可选
`timeout_ms` 的解析/序列化、缺省有效值、0 与 300001ms 边界拒绝，以及既有 source/provider
回归。未验证真实中转延迟、HTTP status、只读可靠性分位报告、自适应 resolver 或
`--total-timeout-ms` 的跨入口统一；未调用真实付费模型。

## 2026-12-29 v2 记忆显式失效入口验证

隔离 tmpfs `/temp` 下执行：`cargo test --locked --offline --test memory_store -- --test-threads=1`：
71 passed（含新增 v2 revoke/expire）；lib 486 passed/1 ignored（工作树含预先存在的未提交
approval_clock 4 项）；bin 206 passed。新增验证当前 active v2 版本选择、版本化事件 ID/payload、
causation/项目绑定、失效后默认检索隐藏、历史 v2 reconstructive replay、重复失效 Replay 及 v1 回归。
严格 Clippy、rustfmt 和 diff check 通过；未执行真实付费模型或网络验证。
干净 worktree（`db13e4d`）全量串行：141 个目标全部 `ok`，lib 482 passed/1 ignored、bin 206。

## 2026-12-29 Wiki-first 判定入口验证

隔离 tmpfs `/temp` 下执行 `cargo test --locked --offline -j 1 --test wiki_contracts -- --test-threads=1 --quiet`：64 passed。覆盖当前 Wiki、无命中、过期、低置信度、撤销、scope/PolicyGate 拒绝、冲突和审计正文不泄露；既有发布审批及发布重放测试通过。`cargo clippy --locked --offline -j 1 --lib --bin steerbox --test wiki_contracts -- -D warnings`、`cargo fmt --all -- --check` 与 diff 检查通过。该切片尚无自动 memory fallback、自动发布或默认运行流程接线；查询重放/幂等未建立。lib/bin 全量包含 loopback 用例，按本任务禁止网络约束不执行；本次不将历史全量记录视为当前验证。

## 2026-12-29 常驻控制宿主限定切片

纯注入状态机测试入口：`cargo test --locked --offline -j 1 --test resident_control -- --test-threads=1`，14 项通过。测试覆盖边界前禁止派发、在途暂停/取消、取消与故障交错、部分读取后的取消与失败、操作失败/不确定、EOF/读取失败、终止请求、身份不匹配及用量回退结算；不启动 socket 或模型。测试成功只证明内存状态机，不验证 OS signal、持久命令消费、重启恢复、live worker、streaming 或 status 接线。全量套件含网络相关测试时不可作为本次无网络验收运行。


## 2026-12-29 同根两 cycle 真实模型验收（P1-P4）

提交 `c763335` release 二进制（SHA-256 `c794ef25974dd6f82c5acc5e5dd08501dcd826e264bdeb508a5e4396a4b87035`）在真实 `relay` / `deepseek-v4.1-flash-1017` 上完成单文件两 cycle 链（project `live-two-cycle-20261229-125951`）：`src/greeting.rs` 最终 `Hey`，6 次成功 model call、0 failure，1 个 task_started/1 个 task_succeeded/6 Attempts/6 Loops，`verify-source-in-task-cycles` 为 `verified`/`succeeded`/`cycles_verified=2`。此前三次独立 live 尝试因 timeout/transport 失败并保留现场。详见 [LIVE_SAME_ROOT_TWO_CYCLE_SOURCE_2026_12_29.md](LIVE_SAME_ROOT_TWO_CYCLE_SOURCE_2026_12_29.md)；不证明模型身份、账单、功能测试或远程安装。

## 2026-12-29 memory version HEAD 干净全量测试（P1-P4/P6）

干净 worktree（`d1b14af`）中执行 `cargo test --locked --offline --tests --quiet --no-fail-fast -- --test-threads=1`
（隔离 tmpfs `/temp`）：退出码 0，141 个测试目标全部 `ok`；lib 482 passed/1 ignored、bin 206 passed、
memory_store 69 passed。本记录覆盖 memory version 切片及既有回归；默认并行下的时序/隔离失败仍以
串行结果为证据。此前 lib 486 计数包含工作树中未提交 `src/approval_clock.rs` 的 4 个测试。

## 2026-12-29 项目记忆 v1→v2 版本链首个切片（P6）

验证 `ProjectMemoryVersionPromotion` + `prepare_project_promotion_version` /
`promote_project_candidate_version` / `activate_project_memory_version` /
`reconstruct_project_memory_version`：v2 candidate/review/policy/一次性 approval/publication 独立；
capability 绑定 memory_id/object_version/父版本号/精确父 publication/activation 引用/candidate 指纹/
review 序号/validation digest；v2 事件 ID 和 payload 固定；父版本必须当前唯一 active 且版本号严格
+1；单条 v2 activation 事件同时激活 v2、绑定父/新 publication/activation 与摘要并标记 v1
superseded；重建递归验证父链、精确引用、父 activation canonical 类型/全部 payload 且父激活早于
子 policy/intent；默认 active_record 仅选最高 active 版本，历史 v1 reconstruct、旧 v1 adoption
replay/effect validation 保持；父 publication 的类型、payload 和由父 candidate/review/policy 链重建的
canonical 事件也必须匹配，promote 在消费子审批前完整验证父 approval 链；缺失/跳号/回退/错误父版本/
跨项目/审批复用/来源撤销/父 activation 或 publication 篡改/重复激活 fail-closed。

父来源时间语义：撤销早于子 publication 阻断 v2 历史重建；撤销晚于子 publication 不重写历史；
prepare/promotion 和 activation 在当前操作前观察到父来源撤销时阻断（包括 publication 后、activation
前）。父 freshness/expiry/环境变化阻断父版本默认检索但不自动使父激活历史失效，独立验证的新版本可
继续；显式父 revoke/expire/superseded 事件阻断。

测试：`memory_store` 69 passed（v1→v2 正例、独立审批、默认检索 v2、环境不匹配返回空、历史 v1/v2
重建、重开、缺失父版本、复用 v1 审批、跨项目、父来源撤销 promotion/activation 边界及 publication
后历史保留、错误父引用、篡改父 activation payload/type、篡改父 memory_promoted type/payload 且无
v2 审批消费/追加、父显式失效早于子 publication/activation、父来源撤销重排至已有 v2 activation 前
使检索失败、目标来源撤销早于 v2 publication 被历史重建/激活拒绝、rollback/重复激活、同版本再次
promotion 因父版本非 active/规范版本事件存在而失败（未单独构造 fork/异内容 fixture）、旧 v1 adoption
replay/effect 历史校验，以及全部既有 v1 测试）；
lib 486 passed/1 ignored、bin 206 passed；严格 Clippy、rustfmt、diff check 通过。

边界：v2 显式 revoke/expire API 未交付；完整验收集中于 v1→v2，递归 v3+ 规则已实现但未单独验收；
分叉/同版本异内容未作为独立 fixture 验收；v2 新 adoption/effect 未单独验收（复用 active_record，
测试覆盖 v2 默认检索、v1 历史 adoption/effect）；自动来源发现、compared/baseline effect、跨项目
共享、后台再验证和完整 P6 registry/promotion 未完成。

## 2026-12-29 Wiki 发布显式一次审批（P6 窄切片）

验证 `project_wiki_publish_capability` 对完整 canonical publication 的确定性 sha256 绑定；
`publish_project_wiki_revision` 复用 exact generated Draft/Pending candidate/generation 校验，只读
`ApprovalStore::inspect` 要求唯一 request ID 记录、project/tool (`publish_project_wiki_revision`)/
capability 匹配、status Consumed、scope Once 且 `created_at <= resolved_at <= as_of < expires_at`，
不再次消费；构造 Published/Passed/Published `v1` 快照（`updated_at=as_of`，保留 revision 内容/
created_at）并通过 `WikiPage::validate`。任何 store append 前 preflight sealed EventLog/现有
`wiki_revision_published` audit：要求 sealed/snapshot 一致、确定性 event ID、无冲突/重复/event-id
碰撞/changed publication，且既有 published audit 的 `sequence_no` 严格晚于 generated event；空 store +
冲突 audit 或 unsealed log 保持 store 字节不变；published-before-generated 在 store 变更前拒绝。之后 store 缺失
append、等于跳过、不同拒绝，最后调用既有 `record_project_wiki_revision_published`。partial retry 必须
使用完全相同的 `as_of`，store-only/audit-only 任一方向变化均在 store 变更前拒绝；匹配同一 as_of 的
audit-only 可 append store 后 replay audit；store/audit 冲突 fail-closed，审批不再次消费。不建立低风险
自动发布、默认 wiki-first、多 EvidencePack/策略驱动生成、发布策略门禁（若有）、发布 candidate 工作流
或政策/授权授予。

测试覆盖：positive approval+store+audit+replay、store-only/audit-only 同 as_of partial replay、空
store+冲突 audit/unsealed log 保持 store 不变、store-only/audit-only 改 as_of 双方向拒绝、缺失/
错误 project/tool/capability/scope/status/expired/future-resolved 审批、篡改 draft/candidate、早
as_of、store 冲突、audit 冲突、published-before-generated 顺序拒绝、无自动/授权/default wiki-first
副作用和无正文泄露；既有 store/query/revision/rejection/controller 测试保持通过。

验证（`unshare -m` 挂载 tmpfs `/temp` 运行）：`wiki_contracts` 62 passed；lib 486 passed/
1 ignored（工作树包含预先存在的未提交 `src/approval_clock.rs` 4 个测试；干净提交为 482 passed/1 ignored）；bin 206 passed；changed targets 严格 Clippy、rustfmt 通过；未调用付费模型。

边界：发布策略门禁（若有）、低风险自动发布、默认 wiki-first、多 EvidencePack/策略驱动生成、完整
published/rejected 生命周期和发布 candidate 工作流仍开放。

## 2026-12-29 最终 HEAD 的发布包回归（P1-P4）

对 `f8cb06a625ca4a8237e05d9581a76fd7ff08f6b5` 执行 `scripts/verify_local_install.sh --release-package
--authorize-build once --authorize-tests once`：退出码 0，`release_package=passed`、`local_install=passed`、
`credentials_disabled=failed recorded_failures=1 workspace=unchanged`；package_sha256=
`b0739ac5a01941ed68500be55d91533de7416a5e2873ff4b6af7d3124cb06b76`，binary_sha256=
`840f64a97fdd60a3552027a18fba067a772f2b08700e693a173da3c064ae5eba`；无网络、无真实凭据、无付费模型。

## 2026-12-29 干净提交全量测试串行回归（P1-P4）

干净 worktree（`db54b10` + `recovery_inspect_cli` state fixture 的 `project_id` 修正）中执行
`cargo test --locked --offline --tests --quiet --no-fail-fast -- --test-threads=1`（隔离 tmpfs `/temp`）：
退出码 0，141 个测试目标全部 `ok`；lib 482 passed/1 ignored、bin 206 passed。此前的 484/486 lib 计数包含
当时未提交 `src/approval_clock.rs` 的 4 个测试；默认并行下 2 个 empty_sum control 与 1 个 controller
snapshot 测试出现时序/隔离失败，串行重跑通过，本记录仅采用串行结果。

## 2026-12-29 当前提交的隔离发布包回归（P1-P4）

执行 `scripts/verify_local_install.sh --release-package --authorize-build once --authorize-tests once`，
commit `30c299a72e04188b612d620eb8f6475b9007d1bf`；退出码 0，`release_package=passed`、
`local_install=passed`、`credentials_disabled=failed recorded_failures=1 workspace=unchanged`；
package_sha256=`afe56b938f45447088348d6c0f8377eea7c49c9a80aa3102996ff9064d59c820`，binary_sha256=
`22c8288143f3e21d0c5bb5c88ce80adb6695d3c81b73b4e1452404cf7a6a23d2`；无网络、无真实凭据、无付费模型。

## 2026-12-29 当前提交的隔离安装回归（P1-P4）

执行 `scripts/verify_local_install.sh --committed --authorize-build once --authorize-tests once`，基于
commit `db45d751c44a39b1b99c59d0f1ff00a56d0f8e77` 的 archive 快照；退出码 0，
`install_source=committed sha=db45d751...`、`local_install=passed`、`credentials_disabled=failed
recorded_failures=1 workspace=unchanged`。不联网（仅回环测试），不调用付费模型，不覆盖真实远程安装或
两 cycle live。

## 2026-12-29 Wiki Revision 拒绝审计（P6 窄切片）

验证 host-only `wiki::record_project_wiki_revision_rejected(publication, reason_code, log, as_of)`：
输入已生成 Draft/Pending v1 publication 且通过 `WikiPage::validate`；reason_code 只在关闭集合内；
要求唯一 canonical、payload 匹配的 `wiki_revision_generated`（同 project/page/revision/candidate/
object_version/parent）及唯一精确 payload 的 candidate event，generated causation 指向该 candidate，
candidate 序号早于 generated 且 candidate.created_at <= occurred_at <= generated occurred_at；以
generated occurred_at 重建完整 Draft publication 并逐字段比较传入 publication（含 title/claims/
content_ref/生成器标签/evidence pack contents/fingerprint/IDs/version/parent/scope/confidence/时间戳/
状态）；生成事件先于拒绝且 `as_of` 不早于生成时间。追加确定性 metadata-only
`wiki_revision_rejected`（payload 仅 candidate/page/revision IDs、object_version、parent/
evidence_pack_ids、source_refs、reason_code，无正文）；精确重放要求 canonical envelope、既有拒绝
事件序号严格大于生成事件且 occurred_at 合法不早于生成时间，冲突/重复 fail-closed。不写发布 store、
不产生 `wiki_revision_published`、不消费审批、不自动发布、不建立默认 wiki-first、不授权读取/来源。

测试覆盖：生成→拒绝+重放、缺失/篡改/重复/错序 candidate/generated、早时间、非法状态/ID/reason、
重复/冲突拒绝事件、title/claims/evidence pack/timestamps/content_ref/generator 字段篡改、无 store/
query/approval/authorization 副作用和无正文泄露；既有 store/query/revocation/controller 测试保持
通过。

验证（`unshare -m` 挂载 tmpfs `/temp` 运行）：`wiki_contracts` 53 passed；lib 486 passed/
1 ignored；bin 206 passed；changed targets 严格 Clippy、rustfmt 通过；未调用付费模型。

边界：发布审批、低风险自动发布、默认 wiki-first、多 EvidencePack/策略驱动生成、完整 published/
rejected 生命周期和发布 candidate 仍开放。

## 2026-12-29 Wiki Revision 草稿生成（P6 窄切片）

验证 `wiki::generate_project_wiki_revision(candidate, log, as_of)`：要求唯一精确匹配的
source-readback `wiki_page_candidate_created`，Project/单 EvidencePack/claims/source_refs 合法且
来源未撤销；当前 marker 字段限定 `candidate_state="new"`、`validation_plan="source_readback_v1"`、
`freshness_status="verified_at_creation"`、`risk_class="high"` 及合法 Wiki candidate_id；candidate
event 的 `occurred_at` 必须合法且 `candidate.created_at <= occurred_at <= as_of`。确定性生成
Draft/Pending v1 page/revision（parent None、固定 generator/prompt 标签）并通过 `WikiPage::validate`，
追加 metadata-only `wiki_revision_generated`（无 page/claim/source 正文，确定性 ID/字段）。精确重放
必须匹配 canonical envelope、既有 occurred_at 合法不早于候选时间，且既有事件 `sequence_no` 严格大于
candidate event；冲突/重复、缺失/篡改/撤销、错误 marker/project、早时间或生成事件早于候选事件均
fail-closed；写入不确定 fail-closed。仅草稿生成与生成审计：不写发布 store、不产生
`wiki_revision_published`、不消费审批、不自动发布、不建立默认 wiki-first；该切片本身不产生
`wiki_revision_rejected`，后续拒绝审计切片已补，见顶部；多 EvidencePack/策略驱动生成、发布审批、
完整 published/rejected 生命周期和低风险自动发布仍开放。
candidate marker 字段是可信宿主候选元数据声明，不是授权/审批/来源真实性证明。

测试覆盖：草稿 roundtrip/replay、无 body/claim/excerpt 泄露、缺失/篡改/重复 candidate、无效
证据/claims、错误 project/marker、早 as_of、candidate event 早于 candidate.created_at、revoked
source、generated event 早于 candidate event、冲突/重复生成事件，以及 draft-only 无 store/query/
发布事件；既有 store/query/revocation/controller 测试保持通过。

验证（`unshare -m` 挂载 tmpfs `/temp` 运行）：`wiki_contracts` 47 passed；lib 486 passed/
1 ignored；bin 206 passed；changed targets 严格 Clippy、rustfmt 通过；未调用付费模型。

## 2026-12-29 同根两 cycle 独立校验硬化（P1-P4）

在既有 `verify_source_in_task_cycles` 上补齐 proposal 阶段事件基数/配对：lifecycle 事件各一次、model call 与 quality/model step 使用计数、tool request/completed/consumed 计数；proposal `policy_decision` 与 `tool_call_requested` 精确配对（step/tool、aggregate、allow、request 之前）并拒绝额外 policy。验证 continuation budget 与 Attempt 4 前 TaskRun budget 一致、最终 root evidence 引用 final feedback model completion，并覆盖两 cycle 修改不同 target path 的 before-version 重建。仍不重算 continuation 完整授权摘要，动态 evidence/quality 不做固定逐条配对。

验证：`source_patch_apply_cli` 91 passed、`source_proposal_preflight_cli` 15 passed、lib 486 passed/1 ignored、bin 206 passed；changed targets 严格 Clippy、rustfmt、diff check 通过；未调用付费模型。

## 2026-12-29 显式可信 Wiki 修订发布审计（P6 窄切片）

验证 `wiki::record_project_wiki_revision_published(publication, store, log, as_of)`：要求
publication 为 Project Published/Published 且通过 `WikiPage::validate`；要求 store 当前
project/page 快照与 publication 完全相等，拒绝缺失、旧版本、不同内容、领先/歧义快照和
`as_of < page.updated_at`；按 scoped-writer/capacity/snapshot 模式追加 metadata-only
`wiki_revision_published`，deterministic project/page/revision event ID；精确重放须与 canonical
expected envelope 的确定性字段一致（仅忽略 sequence_no/recorded_at 与合法 occurred_at），既有
occurred_at 必须合法且不早于 page.updated_at；额外 scope、producer/redaction 差异或早时间按冲突
fail-closed，重复/冲突事件 fail-closed。payload 仅含 project/page/revision/object_version/
parent revision/evidence_pack_ids/source_refs，无 page/claim/source 正文；不修改 store、不生成/
发布 revision、不消费审批、不建立默认 wiki-first 或低风险自动发布。

测试覆盖：有效 store+audit+replay、缺失/不同/旧/领先 store 拒绝、无效/draft/早时间拒绝、
冲突/重复事件拒绝、非 canonical replay（goal/task_run/producer/redaction/early occurred_at）
拒绝、no body/claim/source leakage、store 不变、无 authorization/source 读取及无自动发布/
authorization/source 变更；既有 store/query/revocation/controller 测试保持通过。

验证（`unshare -m` 挂载 tmpfs `/temp` 运行）：`wiki_contracts` 41 passed；lib 484 passed/
1 ignored；bin 206 passed；changed targets 严格 Clippy、rustfmt 通过；未调用付费模型。

边界：默认 wiki-first、低风险自动发布、revision 自动生成、发布审批和完整 publication 生命周期
仍未完成；store append 与 EventLog audit 是独立操作，不承诺跨 store 原子事务。

## 2026-12-29 受信 Wiki 发布快照存储与只读 host 适配（P6 窄切片）

验证 `wiki::WikiPublicationStore`：`open` 只预检查叶路径；append/read/current 获取锁并使用安全
owner-only 单链接 pinned-parent I/O；只接受 Project Published/Published 完整快照并调用
`WikiPage::validate`；首条 object_version=1/parent=None，后续 previous+1/parent=previous.revision_id；
拒绝重复 revision/object_version（revision_id 当前全局唯一）、覆盖、缺链/乱序、畸形/未知字段、
不安全文件和非换行终止记录；full history 与每页 latest 可读。验证 `WikiPublicationStoreHost` 在
构造时快照 store current publications，父目录为可信私有 host 目录，`authorized_scope`/`now_utc`/
`source` 委托 authority host，复用 `query_project_wiki`；验证授权缺失、来源撤销、过期、低置信度
仍按原规则处理且不读取 authority publications。

测试覆盖：store roundtrip+host query、revision 链正负例、重复/跳号/覆盖/乱序、畸形/未知字段、
不安全权限/符号链接、非法 append 无半条记录、换行终止/未终止空白尾部、空行/仅空白行及 append 不改写、
authorization/source/expiry/low-confidence；未自动发布、未生成 revision、未消费发布审批、未写任何
EventLog 发布审计事件。

验证（`unshare -m` 挂载 tmpfs `/temp` 运行）：`wiki_contracts` 36 passed；lib 484 passed/
1 ignored；bin 206 passed；changed targets 严格 Clippy、rustfmt 通过；未调用付费模型。

边界：该 store/read-host 切片本身不建立默认 wiki-first、低风险自动发布、revision 自动生成/
发布审批或 EventLog 发布审计；2026-12-29 后续显式 host publication audit 切片已补当前快照的
`wiki_revision_published` 审计，见顶部。append 物理损坏尾部按读取错误 fail-closed，不自动修复。

## 2026-12-29 项目记忆 local_recipe observed-only 效果（P6 窄切片）

验证 `ReadOnlyLoopController::record_project_memory_effect` 对 `local_recipe` 历史采用的
observed-only/count 效果：复用 adoption recording 的严格 provenance helper，要求完整
`tool_call_completed` payload、latest 同 scope/attempt `tool_call_requested` 的
`tool_call_identity` 绑定、请求前 latest step/tool `policy_decision` allow 与 aggregate identity、
当前 Goal `allowed_tools`/`forbidden_tools`、附加 `ToolCallRecordStore` completed 记录、完整
检索链、retrieval-used 摘要匹配和 adoption policy allow；adoption 事件 step 必须匹配已验证 payload
step；并强制所有 in-scope adoption 的 `(consumer_event_ref, memory_id, object_version)` 到唯一
`adoption_id`。`model_input` 历史校验保持原行为；`compared`/baseline 固定 unsupported，无
prompt/记忆变更。

测试覆盖：真实 `git_status` producer 的 local_recipe adoption observed effect、model_input+
local_recipe 混合 adoption group、同键 replay 与 baseline unsupported；负例覆盖重复
(adoption) 幂等键（两个 adoption ID 共享 consumer/memory/version）、effect-time Goal allowed/
forbidden 违反、adoption step 不匹配、缺失/拒绝 adopt_project_memory policy、forged/missing/
mismatched consumer、missing attached store/record、wrong recipe/scope/policy，以及历史采用在
effect validation 失败时拒绝且不追加 `memory_effect_evaluated`；均保留 `model_input` 回归。

验证（`unshare -m` 挂载 tmpfs `/temp` 运行）：`memory_store` 58 passed；lib 484 passed/
1 ignored；bin 206 passed；changed targets 严格 Clippy、rustfmt 通过；未调用付费模型。

信任边界：校验只证明可信宿主 EventLog、当前 Goal、policy 与附加 ToolCallRecordStore 相互一致，
不能独立证明工具实际执行或 recipe 实际使用记忆。custom verified recipe candidate/registry 或
recipe promotion、`compared`/baseline effect、版本替代/再验证、来源自动检测、默认 wiki-first/
自动发布、promotion materialization 和 WorkingMemory 持续闭环仍未交付（受信 Wiki 快照存储已由
后续 2026-12-29 切片补齐，见顶部）。

## 2026-12-29 项目记忆 local_recipe 基线只读采用（P6 窄切片）

验证 `ReadOnlyLoopController::record_project_memory_adoption` 的 `LocalRecipe` 分支：consumer
必须是同一 project/goal/task_run/loop/attempt 中、`memory_retrieval_used` 之后提交且唯一命中的
`tool_call_completed`；payload `step_id`/`tool_call_id`/`tool_id`/`recipe_ref` 非空，
`executed=true`、`output_redacted=true`；同一 scope/attempt 中完成事件之前解析**最新**匹配的
`tool_call_requested`（payload `step_id`/`tool_id`/`recipe_ref` 相等；同一 step/tool/recipe 可
重复调用），且完成事件 `tool_call_id == tool_call_identity(loop_run,
that_request.sequence, step_id, tool_id)`；若更晚匹配 request 与 completion identity 不一致则
拒绝。请求之前同 project/goal/task_run/loop 的最新 step/tool `policy_decision`
（`aggregate_type=policy`、`aggregate_id=tool_id`）必须为 `allow`，最新 block 优先；控制器当前
Goal 的 `forbidden_tools`/`allowed_tools` 必须允许该工具；控制器须附加 `ToolCallRecordStore` 且
存在 project/goal/task_run/loop/step/tool/tool_call_id 全匹配的 `completed` 记录。只接受
`ToolRegistry::baseline()` 中 `SideEffectClass::None` 的基线只读 recipe；写 recipe 被排除。
校验通过且 consumer envelope `step_id` 为 `None` 时，`memory_adopted` 复制已验证 payload 的
`step_id`。保持 `memory_adopted` schema、检索链、active record 时效/摘要、
`adopt_project_memory` PolicyGate 与幂等键不变，`model_input` 路径不要求 ToolCallRecordStore。

测试覆盖：positive baseline recipe 采用（真实 producer 顺序两次同 step/tool 调用后采用第二次
completion，历史保留早期同 step request）、`consumer_kind=local_recipe` payload、事件 step 复制、
同键重放不追加、同 consumer 异 adoption_id 与同 adoption_id 异 consumer 拒绝；负例覆盖缺失/
错误 step/tool/recipe/tool_call_id/executed/output_redacted、mismatched identity、缺失 request、
later-request identity 不匹配、缺失/拒绝/晚于 request 的 policy、latest policy block、错误
project/goal/aggregate policy、缺失/只有 started 的 ToolCallRecord、未附加 store、
`model_call_started` 冒充、错误 scope/attempt/loop/task、未注册/错配/写 recipe、当前 Goal
forbidden/not-allowed、检索前事件、policy deny、已撤销/过期 active record；均无
`memory_adopted` 追加；保留 `model_input` 回归。

验证（`unshare -m` 挂载 tmpfs `/temp` 运行）：`memory_store` 54 passed；lib 484 passed/
1 ignored；bin 206 passed；changed targets 严格 Clippy、rustfmt 通过；未调用付费模型。

信任边界：校验只证明可信宿主 EventLog、当前 Goal、policy 与附加 ToolCallRecordStore 相互一致，
不能独立证明工具实际执行或 recipe 实际使用记忆。该 adoption 切片本身未扩展效果；2026-12-29
后续 observed-only local_recipe effect 切片已补，见顶部。verified custom recipe candidate/registry
或 recipe promotion、`compared` 效果、版本替代/再验证、来源自动检测、默认 wiki-first/自动发布、
promotion materialization 和 WorkingMemory 持续闭环仍未交付（受信 Wiki 快照存储已由后续
2026-12-29 切片补齐，见顶部）。

## 2026-12-29 同根两 cycle 独立只读源码复验（同任务反馈切片 6）

验证 `verify_source_in_task_cycles` / `dev verify-source-in-task-cycles`：固定事件/审批句柄与锁、
metadata 前后比较、无写入/审批消费/模型调用；要求 root Succeeded、6 Attempts/6 Loops、唯一
`task_run_started`/最终 `task_run_succeeded`；验证两个 proposal source、两个 approval digest/记录、
两条 apply 链/policy/step/verification/evidence、cycle1 held feedback Attempt 3、proposal2
continuation Attempt 4、cycle2 apply Attempt 5 与 final feedback Attempt 6；由最终 manifest 重建
cycle1/cycle2 before versions 并校验最终 workspace 字节。测试覆盖完整两 cycle API+CLI 成功与无写入
快照、跨 cycle receipt/selector 交换、缺失/替换 receipt、审批/事件/claim/model/evidence/parent/Loop/
额外事件篡改、版本/当前字节漂移；阶段白名单/根身份/Aggregate 绑定/未知 Loop/root 写入事件篡改覆盖两个 cycle 的 proposal/apply
loop 与 root 作用域；feedback 未知事件、heartbeat、额外 quality/evidence、重复允许类型与未知 Loop
篡改覆盖 held/final feedback；单 cycle verifier 原测试和 live 证据保持通过。

验证：`source_patch_apply_cli` 90 passed、`source_proposal_preflight_cli` 15 passed、lib 484
passed/1 ignored、bin 206 passed；changed targets 严格 Clippy、rustfmt、diff check 通过；无付费模型
调用。

## 2026-12-29 同根两 cycle 源码继续（同任务反馈切片 5）

验证 `--retain-task twice` 预留两 cycle 预算并保持 once 摘要/预检不变；feedback `--continue-task once`
仅允许两 cycle root 的首 cycle，并要求反馈后剩余 attempts/steps/model/tool 预算足够下一 cycle（不足
时预检与执行 fail-closed）；成功保持 root Running、Attempt 3 `succeeded`/`not_run`；source proposal
`--continue-task <parent_attempt>` 在同一 root 启动 Attempt 4/新 Loop、无第二 `task_run_started`、
同原点、唯一 ID/剩余预算，并校验确定性 Attempt/Loop lineage 与 held feedback 的 claim、单模型调用、
attempt_finished evidence、与 verifier 同步的 forbidden event 集、model call aggregate、apply
authorized before/after/path/workspace 绑定及 apply Attempt evidence；continuation 预检只读事件历史、不创建 store/lock，报告
`continuation_history_checked=true`。cycle 2 apply Attempt 5 / feedback Attempt 6 仅使用新循环审批；旧 cycle 已 Consumed 审批可共存但不复用，
审批占用只按新目标 loop/request 判断；默认最终 feedback 完成 root，链恰好 1 个
`task_run_started`、1 个 `task_run_succeeded`、6 Attempts/6 Loops。注入 transport 的成功链、cycle/
步骤/模型/工具预算不足、lineage/claim/evidence 篡改、preflight 快照与 wrong parent/root/loop、旧审批
复用、未继续第二 cycle 等负例覆盖。`verify_source_in_task` 仍只支持单 cycle，两 cycle root 被
fail-closed 拒绝，不宣称多 cycle 验证。

验证：`source_patch_apply_cli` 88 passed、`source_proposal_preflight_cli` 15 passed、lib 484
passed/1 ignored、bin 206 passed；changed targets 严格 Clippy、rustfmt、diff check 通过；无付费模型
调用。单 cycle live 证据链仍可由只读 verifier 离线复验成功。

## 2026-12-29 独立 plan_invalidated 正式事件（P5）

新增闭合 metadata-only task_run 生命周期事实 `plan_invalidated`：仅非 repair observation controller 在
`revise_plan_objective` 与 `goal_revision_created` 同次生成；信封绑定 project/goal/task/task_run/attempt/
loop 与 `redaction_class=metadata_only`，`causation_id` 指向内部 `goal_revised_and_plan_replaced`，
`occurred_at` 与同次 `goal_revision_created` 一致；payload 闭合为 `schema_version=1`、
`invalidated_goal_revision`、`plan_id`、`invalidated_plan_revision`、`replacement_goal_revision`、
`replacement_plan_revision`，不带目标/计划正文。StateStore 校验当前 Running Attempt、唯一/有序 event_id、
正确 scope、与最近源 `goal_revision_created` 及内部计划事件的旧/新 goal/plan revision 和 plan_id 一致、
causation 命中同 task_run/loop/attempt 且更早的内部事件、不重复失效同一旧 plan revision；缺失源事件、
错误 predecessor、重复/乱序、终端/非当前 Attempt、foreign scope 或伪造内部字段均拒绝。成功后作为
生命周期事实恰好增加一次 TaskRun object_version，不消耗 goal revision 预算、不独立刷新 heartbeat；
成功观察路径 RecoveryInput `InputsMatchOnly`，失败前缀 `InconsistentState` 且不授权 resume。保留旧日志
无 `plan_invalidated` 兼容；严格 plan 投影和 RecoveryInput 代码无需修改，仍通过 StateStore 重建核对。

验证（可写 `/temp` 的隔离 mount namespace）：`cargo test --lib loop_controller::observation` 8 passed、
`state_store` 20 passed、`task_run_state` 41 passed、`plan_revision_projection` 9 passed、
`recovery_input` 60 passed、`loop_controller` 72 passed；`cargo test --lib` 484 passed/1 ignored、
`cargo test --bins` 206 passed；changed targets 严格 Clippy、`cargo fmt --check`、`git diff --check`
通过。仍不关闭 controller resume、跨进程恢复或完整 P5。

## 2026-12-29 同 TaskRun 独立只读源码复验（同任务反馈切片 4）

`verify_source_in_task` / `dev verify-source-in-task` 以只读锁持有事件/审批账本及锁文件，重建
StateStore，允许 root Running（两 Completed Loop）或 feedback 后 Succeeded（第三 Completed
feedback Loop 与 Attempt 3），但独立验证 apply Attempt/Loop、闭合 apply 回执、调用方 selector
独立推导的 proposal source、重算 same-root approval digest、apply claim/source chain/policy/step/
loop/attempt evidence、唯一 Consumed/Once 审批和当前工作区字节；无写入、无审批消费、无模型调用。
Succeeded 分支同时验证 feedback 阶段：唯一 `source_feedback` claim、feedback Attempt 3
attempt_started、唯一一次 complete_loop/no-action 模型调用、无 tool call、step/loop/attempt evidence
与唯一 root `task_run_succeeded`（最终 evidence 含 apply verification）；失败 fail-closed；成功返回
verified 回执与 IDs/摘要/verification 事件序列。
验证：`source_patch_apply_cli` 85 passed（root Running 与 Succeeded 正例、CLI、无写入与 selector/auth/
approval/capability/result/current bytes/origin/claim/verification/policy/step/extra loop/missing
approval 及 feedback claim/model call/tool/evidence/root-success 负例），`source_proposal_preflight_cli` 14 passed，bin 206 passed，lib 483 passed/1 ignored；
changed targets 严格 Clippy、rustfmt、diff check 通过。现有 live apply/feedback 证据链在恢复
runtime 上离线复验成功并保存到 `.steerbox/p44-live-same-task/evidence/verify-in-task.json`；
无付费模型调用。

操作手册：[SAME_ROOT_SOURCE_DEVELOPMENT_RUNBOOK.md](SAME_ROOT_SOURCE_DEVELOPMENT_RUNBOOK.md)。
提交 `b73ef2b` 上执行 `bash scripts/verify_local_install.sh --committed` 退出 0，
`local_install=passed`（隔离 `/tmp`+tmpfs `/temp`，不调用真实模型，日志
`.steerbox/p46-install-verify.log`）。

## 2026-12-28 同 TaskRun 源码反馈首次真实 LLM 验收

干净提交 `0cf85745...` 的二进制在隔离合成工作区通过第三方 `relay` /
`deepseek-v4.1-flash-1017` 完成：init/config validate/check-credential →
provider-source-proposal --retain-task once（2 次成功）→ review/apply-source-set-in-task
（apply + byte verification）→ preflight/provider-source-feedback（1 次成功，complete_loop/no action）。
root TaskRun `task-propose` 1 个 task_run_started、1 个 task_run_succeeded，3 个 Attempts
（proposal waiting_human / apply succeeded passed / feedback succeeded not_run）与 3 个 Completed Loop。
3 次成功模型调用 input 3156/output 872/reasoning 460/reported 4028，feedback 无工具、无源码正文。
授权上限 6 次；此前 2 次错误模型组凭据尝试在 provider invocation 失败（无成功模型调用；第二个失败
runtime 保留，第一个未保留），即使计入仍不超过上限。凭据值未记录，扫描未发现泄露。详细证据见
[LIVE_SAME_ROOT_SOURCE_FEEDBACK_2026_12_28.md](LIVE_SAME_ROOT_SOURCE_FEEDBACK_2026_12_28.md)。
结论：同 TaskRun 提案→apply→feedback 的真实 LLM 单文件合成任务路径打通；独立 same-root verify
由随后只读复验关闭（见上节）；第二次提案、生产续跑、功能测试、真实人工审批、通用源码/Bash、
fallback/账单与完整 P1-P4/Phase 1 仍未验收。

## 2026-12-28 同 TaskRun 无工具模型反馈子 Attempt（同任务反馈切片 3）

`preflight-source-feedback` / `provider-source-feedback` 使用闭合 apply result 元数据，在 retained
root TaskRun 下创建 feedback child Attempt/loop，不写新 `task_run_started`；prompt 无源码正文、无工具，
只接受一次 `complete_loop` 无 action。成功时 feedback Attempt `succeeded`/`not_run`，root TaskRun
写入 `task_run_succeeded`，累计 evidence 保留 apply verification；失败或预算/取消/action 拒绝不伪造成功。
硬化目标校验要求 root 准确拥有 proposal + 确定性 apply 两个 Completed Loop（start Attempt/
project/goal/task_run 匹配）、唯一 apply `source_apply` claim 绑定完整身份、apply evidence 含
verification event、`SourceFeedback` 校验 verification_result 身份字段、reported token budget 与
config 精确一致且 `check_send` 拒绝 blocked/exhausted/settled；`completion_matches` 要求最终
Attempt/TaskRun evidence 含 apply verification event。apply result 闭合字段同时校验
`verification_result` 与 proposal_source。
验证（隔离 `/tmp`+tmpfs `/temp`）：`source_patch_apply_cli` 83 passed（同根 proposal/apply/feedback
三 Attempt、累计 evidence、错误 root/parent/stale receipt/loop/claim/evidence/verification identity、
action/non-complete/provider/cancel）；`source_proposal_preflight_cli` 14 passed；bin 206 passed
（loopback HTTP CLI preflight/provider 成功、授权/credential/action/provider/cancel/token 负例）；
lib 483 passed/1 ignored（含 token budget match/mismatch/exhaustion helper tests 与 SourceFeedback
synthetic identity tests）；changed targets 严格 Clippy、rustfmt、diff check 通过。未调用付费模型。
独立 same-root verify 见切片 4；第二次源码提案、生产续跑和 live 付费验收仍未完成。

## 2026-12-28 同 TaskRun 源码 apply 子 Attempt（同任务反馈切片 2）

`review_scoped_in_task` / `apply_scoped_in_task` 及对应 CLI 只接受唯一
Running root TaskRun 和当前 WaitingHuman proposal parent Attempt；selector 绑定 root/parent。
apply 新建唯一 apply Loop 和下一个 child Attempt（reason=resume、parent link），沿用 origin
Project/Goal/Task，不写新 `task_run_started`；先持久追加 attempt/loop claim，再消费一次性审批。
审批摘要绑定 root/parent/child/apply loop/approval request/selector/source set/before-after/workspace
root/proposal source；apply 前后重验 proposal source、`workspace_ref`，并检查未使用的
event/approval/model/tool/checkpoint/side-effect/trace 标识。拒绝错误 root/parent/selector/workspace、
陈旧字节、已用审批、已有 apply Loop/child Attempt 或部分前缀时，不写入也不消费审批。成功时验证
事件归 child Attempt，child Attempt 以 `succeeded`/verification `passed`/evidence refs 结束，root
TaskRun 保持 `Running`，不写 `task_run_succeeded`；回执返回既有 apply result/`model_feedback` 与
same-root IDs。既有新 run apply API/测试保持不变；后续切片已实现模型反馈与独立只读 same-root
verify（需重新计算 same-root 审批摘要并复核完整发布链），生产续跑入口仍延后。
验证：`source_patch_apply_cli` 83 passed（含端到端 retained proposal/review/apply 与错误
身份、selector、workspace、陈旧字节、审批复用/重复 apply、child Attempt 前缀拒绝）；lib 481 passed/1 ignored、bin 200 passed；changed targets 严格 Clippy、rustfmt、diff check 通过。未调用付费模型；不关闭通用
源码/Bash、live 跨供应商、P5 恢复或完整 P1–P4/Phase 1。

## 2026-12-28 源码提案 held TaskRun 交接基础（P1-P4 同任务反馈前置）

`--retain-task once` 将 source proposal 的 TaskRun 保留为 Running、Attempt 收尾为
`waiting_human`/verification `not_run`，proposal Loop 完成但不写任务终态；授权摘要和预检绑定
`workspace_ref` 与预留继续预算；执行输出从 StateStore 重建校验。StateStore 支持顺序 Loop
lineage：单活跃 Loop、前序终态、当前 Attempt 终态或 child Attempt、loop_started 显式 Attempt
匹配当前 Attempt、Loop 与 TaskRun origin 的 Project/Goal/Portfolio 一致、P13 保留 loop 规则
保留；合同已更新。该基础切片不包含 held TaskRun 下 apply/feedback、审批消费、源码写入、自动续跑
或恢复；后续切片已实现 apply 子 Attempt，独立 same-root verify 与 feedback 仍未关闭。
验证：`task_run_state` 41、`state_store` 17、`readonly_provider_loop` 46、
`source_proposal_preflight_cli` 14、`source_patch_apply_cli` 79、`recovery_report_cli` 70、
lib 481 passed/1 ignored、bin 200；changed targets 严格 Clippy、rustfmt、diff check 通过。
未调用真实收费模型；不关闭通用源码/Bash、live 跨供应商、P5 恢复或完整 P1–P4/Phase 1。

## 2026-12-28 最终交叉回归与剩余门禁

新增交叉回归：已有匹配 `verification_revoked` 时 memory source revocation 返回 Replay，
撤销事件本身作为源被拒绝，失败前后审批/记忆/事件日志字节不变；`memory_source_revoked`
经 memory producer 写入后被 Wiki query 消费，隐藏发布页并记录 `source_revoked` stale 审计。
验证：`memory_store` 50 passed、`wiki_contracts` 30 passed、lib 481 passed/1 ignored、bin 199
passed；lib/bin 与相关测试目标严格 Clippy、rustfmt、diff check 通过。没有新增 live、真实账单、
自动来源检测、受信 Wiki 存储/默认 wiki-first、compared effect、local_recipe、版本替代或
P1–P4 联合验收能力，Phase 1 仍未完成。

## 2026-12-28 项目 Wiki 页面显式撤销生产者（P6）

`wiki::revoke_project_wiki_page` 接受宿主提供的完整项目 `WikiPublication`，要求
`lifecycle_state=Published` 并验证 page/revision/packs 与 project scope、`as_of >=
updated_at`，以 writer 文件身份绑定的有界日志读取为基线，追加 metadata-only
`wiki_page_revoked`（page/project、revision/object_version/reason；event ID 以 project+page
派生），同一项目/页面重复调用返回既有序列且不追加（页面级）。不消费审批、不修改
发布文件、不发布 revision、不建立默认 wiki-first；现有 query 在下一次读取时隐藏该页并记录
`page_revoked` stale 审计，历史保留。仍不关闭 release 存储/快照、revision 发布、自动
revalidation、低风险自动发布或完整 P6。
验证：`wiki_contracts` 29 passed、lib 481 passed/1 ignored、bin 199 passed；lib/bin 与
`wiki_contracts` 目标严格 Clippy、rustfmt、diff check 通过。

## 2026-12-28 项目来源撤销生产者（P6）

`MemoryStore::revoke_project_memory_source` 追加显式 `memory_source_revoked`：源事件需在本
项目唯一存在、不是撤销事件、`as_of` 不早于源时间；已有匹配撤销或重复调用 Replay，缺失/跨
项目/过早 fail-closed。事件 metadata-only、项目绑定、aggregate/payload/causation 均指向源，
不消费审批、不写记忆或 wiki 文件、不授权。既有 memory/wiki 读取把引用该源的证据视为失效，
历史重建保留；不实现来源内容变化自动检测或 revalidation。
验证：`memory_store` 49 passed（含新增源撤销回归）；lib 481 passed/1 ignored、bin 199
passed；lib/bin 与 `memory_store` 目标严格 Clippy、rustfmt、diff check 通过。不关闭
`compared`/完整 memory effect、local_recipe 采用、版本替代/再验证、来源变化自动检测、
Wiki/recipe 或完整 P6。

## 2026-12-28 项目记忆观测效果生产者（P6）

新增 host-only 冻结指标规约与观测效果生产者。冻结规约追加
`memory_effect_metric_spec_frozen`（版本化、sha256 digest、`count` 单位、方向/阈值、相对
最新采用的窗口、封闭 outcome allowlist、最小观测数）；同项目同 id/version 不可变，同内容
重放、异内容/跨运行冲突拒绝，且规约必须先于每个被评估采用事件。评估重新校验采用事件的
检索/consumer/policy 链与完整运行身份，拒绝跨运行 outcome、窗口外/采用前/非 allowlist 事件；
窗口未闭合、结果集不完整或观测数不足记 `inconclusive` 及固定原因码，完整证据产出
`observed`、`observed_value` 及 favorable/neutral/harmful，`attribution_scope` 由采用数量
派生。幂等键绑定运行身份、采用集合、规约与 baseline；同键同内容重放，同键异内容或同
`evaluation_id` 异键拒绝；非空 `baseline_ref`/`compared` 固定 unsupported。不新增模型工具，
不注入 prompt，不写记忆、不授权，也不追加检索/采用/策略事件。

`as_of` 由可信宿主提供，API 不读取真实墙钟；窗口闭合按该声明时间判断，提前评估会永久占用
该幂等键。同一项目内相同 `evaluation_id`（即使另一 loop/task_run/attempt）拒绝。
验证：`memory_store` 48 passed（新增 8 项）；lib 481 passed/1 ignored、bin 199 passed；
lib/bin 与 `memory_store` 目标严格 Clippy、rustfmt、diff check 通过。不关闭 `compared`、基线/
差值、任意单位/任意指标值、allowlist 外事件、跨运行/attempt、`local_recipe`、版本替代/再验证、
Wiki/recipe 或完整 P6。

## 2026-12-28 受限 Markdown 显式供应商失败 fallback（P1-P4 切片）

`loop provider-markdown` / `preflight-markdown` 增加单备用模型 `--fallback-model`。合成/本机
验证覆盖：retryable provider failure 后在同一 TaskRun 内建立 parent-linked Fallback Attempt，
共享预算和 120 秒期限，保留主失败记录，备用成功完成一次 Markdown 写入+验证；主失败后
action 已解析、action 拒绝、写入后验证失败、request_human、pending cancel/pause、token 门禁
或备用失败时不再发送；跨协议 Chat→Anthropic 与 Messages→Responses；append、source 披露、
CLI 执行接线、构造顺序互斥与 mutation-free 预检。备用模型只允许一个，不实现自动/多候选
fallback；原文授权覆盖主模型和显式备用端点，需操作者核对两端。
验证：`provider_markdown_runner` 66、`provider_markdown_cli` 26、`provider_markdown_gates`
15、`provider_fallback_run` 7、`provider_fallback_cli` 6、`model_call_controller_audit` 139、
lib 481 passed/1 ignored、bin 199；lib/bin 与 changed test targets 严格 Clippy、rustfmt、
diff check 通过。未调用真实收费 provider；不关闭 live 跨供应商、实际账单、同一 TaskRun 源码
反馈、通用源码/Bash、原生工具/SSE、完整恢复或完整 P1-P4/Phase 1。

## 2026-12-28 项目记忆采用审计生产者（P6）

在 `model_input` 消费边界新增 host-only `ReadOnlyLoopController::record_project_memory_adoption`：
校验同 loop/task/attempt 的检索 requested/filtered(hit)/used 链与其 policy allow、committed
`model_call_started` consumer 及 run 身份/顺序、active record 当前时效、环境与内容摘要，并对
`adopt_project_memory` 记录新的 PolicyGate 决定后追加 metadata-only `memory_adopted`。幂等键
绑定运行身份、consumer 与记忆版本：同键同内容重放，同键不同 adoption_id/证据或同
adoption_id 不同键拒绝；缺 consumer/检索、错序、错 attempt、本地 recipe 类型、policy 拒绝和
after-retrieval 撤销均拒绝。API 只记录宿主声明，不证明实际模型使用或授权。
验证：`memory_store` 40 passed、lib 481 passed/1 ignored、bin 194 passed；lib/bin 与
`memory_store` 目标严格 Clippy、rustfmt、diff check 通过。仍不关闭 `memory_effect_evaluated`、
`local_recipe` 采用、版本替代/再验证、Wiki/recipe 或完整 P6。

## 2026-12-28 项目记忆显式失效生产者（P6）

`MemoryStore::revoke_project_memory` 与 `expire_project_memory` 作为 host-only API 追加
既有 `memory_revoked` / `memory_expired` 事件。它们要求激活且未失效的记录、正确的项目作用域、
`as_of` 不早于 publication/activation；expiry 还要求 `expires_at` 存在且时间到达边界；revoke
拒绝已在 `as_of` 到达 `expires_at` 的记录（stale 可撤销）。事件 payload 仅包含 `memory_id` 与
`object_version:1`，`occurred_at` 取可信 `as_of`、`recorded_at` 为实际写入时间；不消费审批、
不写入正文、不自动触发；读取不产生失效事件。测试覆盖撤销后检索隐藏、历史重建保留、重复撤销/过期、未激活、错误项目、时间
早于 activation、expiry 边界前拒绝/边界成功/无期限拒绝，以及事件无原文泄露。
验证：`memory_store` 37 passed、lib 481 passed/1 ignored、bin 194 passed；lib/bin 与
`memory_store` 目标严格 Clippy、rustfmt、diff check 通过。该切片当时不关闭 memory
adoption/effect、版本替代、来源变化自动失效、Wiki/recipe 或完整 P6；后续 `model_input`
adoption 生产已补，见上节，effect/local_recipe/版本替代等仍开放。

## 2026-12-28 正式 goal revision object version 单调性校验（P5）

StateStore 按 TaskRun 校验正式 `goal_revision_created` 的版本历史：首条正式修订的
`goal_object_version` 与 `plan_object_version` 都必须大于 1，之后每条的这两个字段都必须严格
大于上一条正式修订；不要求正式修订间连续 +1（计划阶段推进由计划投影单独校验），不共享跨
TaskRun 历史，也不从旧日志推断或回填。新增测试覆盖首条版本 1 拒绝、后续不递增拒绝、版本跳跃
接受和两个 TaskRun 的隔离。验证：`state_store` 17、`task_run_state` 36、
`plan_revision_projection` 9、`recovery_input` 60、lib 481 passed/1 ignored、bin 194 passed；
lib/bin 与改动测试目标严格 Clippy、rustfmt、diff check 通过。独立 `plan_invalidated` 已由
2026-12-29 切片补齐；仍不关闭 controller resume、跨进程恢复或完整 P5。

## 2026-12-28 f74d6fb 安装脚本复验

隔离 `/tmp` 与 `/temp` 下运行 `bash scripts/verify_local_install.sh --committed`；安装源为
`f74d6fbc38c06e4dc1d6a067abd7b799d572be2b`（当时 HEAD）的 git archive，退出 0，`local_install=passed`。
覆盖安装版初始化/配置、三协议 loopback Markdown 追加成功/失败、draft correction、在途取消、
写后验证失败、源 apply/verify 和凭据禁用失败；未使用真实外部模型/凭据。本次未启用
`--authorize-build once --authorize-tests once` 校准分支，因此不覆盖 P13 真实构建/测试校准、
远程安装或真实收费 provider。证据：`.steerbox/p33-install-verify.log`。

## 2026-12-28 Messages 受限纯观察 live 复验（新授权上限 2 次，使用 1 次）

在干净构建的 `2e0ec83` release 二进制上，使用同一 `relay` / `deepseek-v4.1-flash-1017` /
`anthropic-messages` / 根端点配置完成单次纯观察调用（含在途 cancel）。配置/初始化/凭据/
preflight 通过；`model_call_completed=true`、`finish_reason=end_turn`、无失败记录，输入 306 /
输出 93 / 延迟 3682ms；cancel 为 `applied`，loop/TaskRun 取消，无 completed/succeeded；
运行退出 1，探针 success=true。上一轮 `79f287b` 在同一配置以 `UnsafeTermination` 失败；
旧失败未保留 stop_reason/content block 类型，故 reasoning block 修复的因果归因仍是推断。
这关闭了此配置的 Messages 受限纯观察 live，不关闭 Messages 原生工具/SSE/续接、真实的跨供应商
fallback、实际账单、通用源码/Bash 或同一 TaskRun/Attempt 反馈。新授权上限 2 次（第二次仅用于
首次失败且离线修复后的复验），首次成功，使用 1 次，条件第二次未触发且不可挪用；累计授权
上限 11 次 / 使用 9 次 / 未用 2 次。证据见
[LIVE_MESSAGES_RETEST_2026_12_28.md](LIVE_MESSAGES_RETEST_2026_12_28.md)。

## 2026-12-28 Anthropic 拒绝诊断与 reasoning block 支持（离线）

针对上一轮 Messages 失败，Anthropic adapter 离线支持 `thinking` / `redacted_thinking` block
与恰好一个 text decision block 共存；`tool_use`、未知/重复 block 与非批准 stop reason 仍
拒绝。Anthropic 生成拒绝的 resolved failure 现在保留安全 `finish_reason`（已知 stop reason
白名单，未知值记 `other`，不保留 provider 正文），以便下一次获准调用区分终止值与内容结构。
静态 `safe_finish_reason` 分类在 resolved 响应拒绝与 Anthropic wire 拒绝路径共用。新增
reasoning block 成功、重复 text、未知 image block、无 text/空白 text 拒绝和 safe finish_reason
回归。验证：`anthropic_adapter` 18、`resolved_provider_model_adapter` 18、
`model_call_controller_audit` 139、lib 481 passed/1 ignored、bin 194 passed；lib/bin 与改动测试
目标严格 Clippy、rustfmt、diff check 通过。该离线切片当时未新增付费调用（当时累计 9 次授权/
8 次使用/1 次未用）；后续独立的 Messages 复验见上节并已成功，本离线切片本身不替代该 live
证据。

## 2026-12-28 clean HEAD 在途取消与 Responses/Messages live 探测（3 次授权已用）

使用干净归档构建的 `79f287b37946f268ed4a5c9ea86c620955a6b494` release 二进制
（`sha256:59da0f0f...`）完成最多 3 次付费调用授权下的三次单次调用，3 次全部使用。同一
二进制在隔离 `/temp` 完成离线安装/初始化/配置/状态检查。调用均无重试、fallback、反馈或
工作区写入；凭据仅从 env 读取，三份证据均 `credential_ok=true`。

1. Chat 纯观察 + 在途 stdin cancel：`model_completed_present_at_send=false` 时发送 cancel，
   命令 `status=applied`，产生 `loop_cancelled`/`task_run_cancelled`，无
   `loop_completed`/`task_run_succeeded`；模型输入 307/输出 103/reasoning 80/上报 410。
   关闭 clean HEAD 在途取消证据缺口（安全边界应用，不中断 HTTP）。
2. Responses：显式 `openai-responses` 和 `/v1` 端点，一次纯观察调用
   `model_call_completed` 成功并取消；输入 306/输出 116/reasoning 94/上报 422，无失败或
   Chat 降级。仅限受限纯观察路径。
3. Messages：显式 `anthropic-messages` 和根端点，一次调用到达 provider 并记录输入 306/
   输出 74，但以 `UnsafeTermination` 安全失败；`failure_stage=provider_response`、
   `failure_class=response_unmappable`，stderr 为 `provider termination cannot authorize
   a decision`；未落盘 raw response/stop_reason/content-block 类型，cancel 为 `classified`，
   loop/TaskRun 失败。当时 Messages live 验收仍开放；后续独立复验成功，见上节。

本轮后累计 9 次授权/8 次使用/1 次未用（剩余 1 次仅限源码提案批次）。实际账单未核对，
真实跨供应商 fallback、通用源码/Bash、同一 TaskRun/Attempt 源码反馈及完整 Phase 1 仍未
关闭。完整证据见
[LIVE_CANCEL_AND_PROTOCOL_REVALIDATION_2026_12_28.md](LIVE_CANCEL_AND_PROTOCOL_REVALIDATION_2026_12_28.md)。

## 2026-12-28 失败工具 recipe candidate 只读 CLI

新增 `steerbox execution recipe-candidate <config.json> <goal_id> <task_id> <loop_run_id> <task_run_id> <source_event_id>`。
从配置 `project_ref` 构造 scope，调用现有密封历史投影，输出 metadata-only pending_review
`RecipeCandidate` JSON；不复制工具参数、输出、错误正文或源码。CLI 仅读取配置与完整事件日志，
不写事件/状态/配置，不注册、执行或晋升 recipe；参数非法、scope 不匹配、缺失 source event、
旧记录缺少 task 身份和损坏日志均固定失败。新增 CLI 回归覆盖成功字段、事件文件/目录不变、无路径
或原文泄露、缺失事件、scope 不匹配和多余参数。`recipe_candidate` 测试由 23 增至 25 项通过。该
入口不关闭 verified local recipe、registry、版本/回滚或 promotion 缺口。

## 2026-12-28 P13 只读终态前缀分类

`inspect-empty-sum-recheck` 报告新增 `terminal_prefix` 字段，按固定三道终态事件 ID 的顺序、
事件类型、task 身份及连续序号报告 `none` / `evidence_only` / `evidence_and_attempt` /
`closed`；任意跳序、重复或类型/身份不符使检查拒绝给出正向报告。`task_closed=false` 仍表示
只读命令未执行收尾，`closed` 仅表示终态事实已持久存在，不授权重试或恢复。已关闭修复的读取
使用只读历史 Running 视图核对发布/回读，不写回状态。单元测试覆盖四种合法前缀和缺口、重复、
错误类型；忽略的 `offline_repair_through_recheck_test_once` 在本地单调 UTC 投影下通过一次，
关闭后 `inspect-empty-sum-recheck` 返回 `terminal_prefix="closed"`、`task_closed=false`，事件
文件未被修改。验证（隔离 `/temp`）：lib 481 passed/1 ignored、bin 194、
`empty_sum_reproduce_cli` 29 passed/4 ignored、严格 Clippy 与改动文件 rustfmt 通过。该切片不修改
闭包生产者、审批、状态机、真实模型修复或 live provider 验收。

## 2026-12-28 源码反馈历史绑定当前工作区

`preflight-source-proposal --after-verification ... --require-verification-history once` 现在除核对
feedback 链外，还要求链中的 `workspace_root_hash` 等于本次请求工作区的 canonical/dev/inode root；
同一相对路径和源码摘要、但来自另一工作区的历史被固定拒绝。`SourceFeedback::matches_history` 保持
原接口用于只读历史检查，预检入口改用新的 `matches_history_in_workspace`。CLI 测试改为写入实际工作区
root 的事件链，并新增另一工作区同文件摘要的拒绝回归；`source_proposal_preflight_cli` 12 项通过。
该绑定不重读源码字节、不验证审批、不构造 controller，也不关闭同一 TaskRun/Attempt 反馈闭环。

## 2026-12-28 源码提案预检凭据可用性

`preflight-source-proposal` 新增 opt-in `--check-credential once`。预检在 profile/endpoint/
`env:NAME` 形态校验后调用 `EnvironmentCredentialResolver` 只检查本机环境变量是否可用；成功
输出 `credentials_checked=true`，失败固定 `steerbox: source proposal credential unavailable`；
不构造 transport、不联网、不验证远端凭据真实性/余额（仅 env 引用与本地值可用性，空值/控制字符
仍被拒绝）、不进入 `authorization_sha256`。默认仍为
`credentials_checked=false`；运行入口拒绝该 flag；非法值、重复 flag 和预检外使用固定拒绝。
`source_proposal_preflight_cli` 现为 12 项通过（新增无 flag、缺环境变量、有环境变量、摘要不变、
非法/重复、运行拒绝及无网络/无写入断言）；`provider_readonly_cli` 17 项、`source_proposal_cli`
5 项通过。该检查不代表凭据真实性、余额、transport 或 P1-P4 live 验收。

## 2026-12-28 真实源码提案与隔离 apply/verify

用户追加授权最多 3 次真实调用；一次干净 HEAD `5f9f196` 的
`provider-source-proposal` 使用 2 次并成功，1 次授权未用。Chat relay 模型先读取合成
`src/greeting.rs` 再提出 `"Hello"`→`"Hi"` 的唯一补丁；模型用量输入 2591/输出 493/
reasoning 178/上报合计 3084，无失败；提案前后工作区未变。代理作为隔离合成工作区的可信
operator 离线审查并批准后，独立 loop/task 的 `apply-source-set` 返回 `applied` /
`verified_model_proposal` / `verification_result.status=passed`；带完整 source manifest 的
`verify-source` 返回 `verified`、`bytes_verified=true`、`tests_run=false`、验证序号 41；
`--after-verification --require-verification-history once` 预检返回 `history_checked=true`。
证据见 [LIVE_SOURCE_PROPOSAL_2026_12_28.md](LIVE_SOURCE_PROPOSAL_2026_12_28.md)。

这建立了真实模型源码提案及独立 operator 审查/apply/字节验证和反馈 provenance 链；不建立
同一 TaskRun/Attempt 反馈闭环，不运行功能测试，不证明通用源码/Bash、Responses/Messages
live、真实 fallback 或账单。剩余 1 次授权调用未使用，未再调用收费模型。

## 2026-12-28 修订 evidence 边界与计划预算对账

观察型 controller 在 `goal_revision_created` 成功追加后立即提交既有 `task_run_evidence`
边界，使用 refs-count 事件 ID；成功路径的内部计划事件、正式事实和 evidence 三次追加分别落盘，
TaskRun object_version 增加两次，下一次 observation 边界不重复写入。evidence 追加失败返回
EventLog 错误，不提交 controller 的 goal/plan/budget/heartbeat/object_version，并阻断已报告
token 预算；内部+正式前缀由 RecoveryInput 报告为 InconsistentState。新增单元测试覆盖立即
快照一致、evidence ID/refs、object_version 与不重复边界，以及冲突前缀失败。

RecoveryInput 在存在 plan 元数据时新增只读对账：`goal_revisions_used <= max_goal_revisions`
且 goal revision、plan revision 均等于 `goal_revisions_used + 1`；没有 plan 的旧记录保持
兼容。即使历史没有 `task_run_started`/StateStore TaskRun 投影，篡改预算也会被拒绝。该检查
不改变 `resume_authorized`，不写事件；不满足时 verdict 为 `InconsistentState`。测试覆盖正向修订与 `goal_revisions_used=0/2`、
`max_goal_revisions=0` 篡改。

验证（隔离可写 `/temp` + `TMPDIR=/temp`）：`cargo test --lib -- --test-threads=1`
**480 passed / 1 ignored**；`recovery_input` 60、`loop_controller` 72、
`model_call_controller_audit` 139、`plan_revision_projection` 9、`state_store` 15、
`working_memory` 8 通过；改动 Rust 文件 rustfmt 检查和严格 Clippy 通过。不实现
当时仍缺 `plan_invalidated`、controller resume、跨进程恢复或 object version 单调性历史校验；
后续已补充正式 goal revision object version 单调性，见顶部；仍未宣称全量 `cargo test` 或
完整 P5 通过。

## 2026-12-28 只读统一状态快照

新增 `steerbox status <config.json> [--loop <loop_run_id>]` 和 `runtime_status` 模块。输出
schema_version=1，聚合 loops、StateStore task、严格 plan 投影、活动命令和有效审批；`--loop`
同时过滤三类数据，未知 loop、项目不匹配、非法 plan、缺失/损坏来源均固定报错且不修复。
commands/approvals 缺失为空且不创建；事件日志缺失报错，空事件文件只得到空 loops（commands/approvals
仍独立读取）；输出不含 command
payload/actor_ref、approval summary/capability、路径或凭据；错误 Display 固定分类，source 链
不得输出到不可信界面。查询零写入、非原子 detached 快照、不证明进程存活、不授权控制；
wall-clock 审批有效性不校验批准时钟 anchor。完整字段与语义见
[RUNTIME_STATUS.md](RUNTIME_STATUS.md)。

验证：`cargo test --test runtime_status` 15 passed（隔离可写 `/temp` + `TMPDIR=/temp`）；
`cargo test --lib runtime_status` 1 passed；同一隔离环境 `cargo test --lib -- --test-threads=1`
为 479 passed / 1 ignored；`cargo fmt --check`、严格 Clippy 通过。该切片不替代常驻控制循环或
live 状态验收。

## 2026-12-28 正式 goal_revision_created 与 StateStore 重放

新增正式 task_run `goal_revision_created` 事件，仅非 repair observation controller 在
`revise_plan_objective` 中产生；内部 `goal_revised_and_plan_replaced` 仍为计划读模型。StateStore
按当前 Running Attempt、goal/plan revision 链（首次 2/parent=1，之后 +1，plan_id 不变）、预算、
metadata_only、causation 指向内部事件、内部 payload 字段一致等条件重放，恰好消费一次预算并更新
heartbeat 与 object_version。正式事件追加失败保留内部事件/evidence 前缀，RecoveryInput 报告
InconsistentState 且 resume_authorized=false。合同见 [PHASE_1_CONTRACTS.md](PHASE_1_CONTRACTS.md)。

验证：`cargo test --lib -- --test-threads=1`（后续 evidence/预算切片后）480 passed / 1 ignored
（隔离可写 `/temp`）；定向
`state_store` 15、`task_run_state` 36、`recovery_input` 60、`loop_controller` 72、
`model_call_controller_audit` 139、`plan_revision_projection` 9、`working_memory` 8、
`task_attempt_lineage` 5 通过；`cargo fmt --check`、严格 Clippy 通过。后台全量 `cargo test` 在
隔离 `TMPDIR=/temp` 环境中因既有 P13 `empty_sum_model_source_cli` approval-clock/candidate 用例
`unexpected_probe_stderr_is_incomplete_without_a_verdict_or_replay` 的 `created_in_future` 失败而未绿
（`.steerbox/goal-revision-empty-sum-test.log`、`.steerbox/goal-revision-empty-sum-retry.log`），
不归属本次 goal revision 差分，也不据此宣称全量回归通过。该切片不实现 controller resume、跨进程
当时缺 controller resume、跨进程恢复、独立 `plan_invalidated` 事件或 object version 单调性
历史校验；后续已补正式 goal revision object version 单调性（见顶部），并已让 observation 的
attempt evidence_refs 立即提交且增加 RecoveryInput plan revision/预算对账；旧日志无正式事件时
不推断/回填。

## 2026-12-28 真实中转 Markdown 与在途取消复验

用户授权最多 3 次真实调用，实际使用 3 次。干净 HEAD `218beec` 归档构建的 release 二进制
（SHA-256 `97bbb460...`）一次受控 Markdown append 成功：验证序号 15，`verify-markdown`
verified、content hash 匹配、0 缺失链接，模型用量 647/313/115/960，无失败或缺口；README
仅追加 `## Phase 1 Acceptance`。另两次使用同一 HEAD 加未提交 `approval_clock` 增量的工作树
二进制：一次 Markdown 成功（643/303/158/946）；一次纯观察在 `model_call_started` 后约 2ms
发送 stdin cancel，在安全边界应用，loop/task 取消且未完成，模型成功记录 307/95/67/402，
无失败。取消不中止在途 HTTP 请求；影响 release 构建的源码差异为未接线的审批时钟加法，干净
HEAD 的结果以第三次 Markdown 为准。证据在
`.steerbox/p14-live-20261228-current/evidence-markdown-clean/` 与 `evidence-cancel/`；
完整记录见 [LIVE_P14_REVALIDATION_2026_12_28.md](LIVE_P14_REVALIDATION_2026_12_28.md)。

三次调用合计输入 1,597/输出 711/reasoning 340/上报 2,308；本地账本未定价，实际中转账单尚未
核对。在该批次时 Responses/Messages live、真实 fallback、源码任务/反馈闭环与完整 P1-P4
联合验收仍开放；后续协议探测与 Messages 复验见顶部，真实 fallback 等仍开放。

## 2026-12-28 源码验证反馈历史 provenance

`provider-source-proposal`/`preflight-source-proposal` 可选
`--require-verification-history once`（必须配合 `--after-verification`）。启用时读取同一配置的
EventLog，并要求 request project 与 `config.project_ref` 一致；检查绑定 `source_bytes_verified` 的
ID/序号/project/loop/task_run/attempt/path/after 摘要/`tests_run=false`/`tool_id=edit_source`/
`verification_result.status=passed`，以及唯一、正序号严格递增的 `source_patch_authorized`
（before/after/root）与 `source_patch_started`/`file_change_recorded`（tool_id=edit_source），并要求
`workspace_root_hash` 等于当前请求工作区的 canonical/dev/inode root；不解析完整 VerificationResult。失败固定拒绝。成功时 preflight 的 `history_checked=true`，授权摘要包含历史
校验标记；不启用时保持 `history_checked=false` 的原行为。

```bash
cargo test --lib source_patch::source_feedback_tests   # 3 passed
cargo test --test source_proposal_preflight_cli         # 12 passed
```

新增单元/命令行/真实 apply-source 回归覆盖合法 provenance 链、项目/摘要/工具/结果/序号/attempt
篡改、authorized 缺失或零序号、started/verified 工具伪造、缺失事件、重复 event、顺序错误、不同工作区
但相同源码摘要、无 feedback 或 flag 非法值/重复时拒绝和授权摘要变化。该检查不重读工作区源码字节、
不验证审批、不解析完整
VerificationResult、不联网、不批准写入或执行；不解决同一 TaskRun/Attempt 的源码反馈闭环，也不替代
P1-P4 live 验收。

## 2026-12-28 当前提交本地归档安装复核

```bash
# 在 /temp 可写的隔离 mount namespace 中执行
bash scripts/verify_local_install.sh --committed
```

针对提交 `3f985c26835123df77b50beffb598d88a30b1c8e`：脚本从归档源码隔离构建安装，退出码 0，
最终输出 `credentials_disabled=failed recorded_failures=1 workspace=unchanged` 和
`local_install=passed`。安装版回环测试覆盖三协议 Markdown append 成功、写后断链失败不重试、
部分拒绝脱敏和高风险路由审批；未使用真实 provider、付费调用或工作区写入。该检查不替代 P1-P4
真实 provider、实际账单、live fallback 或真实开发任务联合验收，也未改变上轮工具 success
identity 或恢复限制。

## 2026-12-28 成功工具事件 identity

`tool_call_completed` 现在写入与 `tool_call_requested`/`tool_call_failed` 一致的 `step_id` 和
`tool_call_id`，不含参数、stdout/stderr 或正文。旧日志缺少字段仍可读取；`recipe_candidate`
在显式 `tool_call_id` 存在时按调用 identity 忽略后续独立成功，缺少字段时保持 event-ID/
next-request 兼容判断。成功事件伪造成失败调用的 ID 仍被拒绝。

```bash
cargo test --test recipe_candidate   # 25 passed
cargo test --test loop_controller    # 72 passed
```

新增/更新测试断言成功事件与请求派生 identity 一致、无中间后续请求时不同显式 ID 的独立成功/
失败不误伤候选、非字符串显式 ID fail-closed、后续独立重试不误伤、伪造同一调用仍拒绝以及旧
事件无字段歧义/兼容路径。该切片不建立 verified local recipe、recipe registry、版本/回滚或
promotion；不改变 StateStore、wiki 或 promotion 语义，recovery 对新日志会执行已有的显式
tool_call_id 一致性检查，旧日志缺字段仍兼容。

## 2026-12-28 恢复快照计划元数据

`RecoveryState` 捕获可选 plan 元数据（schema_version、plan_id、plan_revision、goal_revision、
stage、object_version），`RecoveryInput::assess` 使用严格只读 `plan_revision_projection` 对账。
缺失 plan 字段的旧记录可反序列化，但当日志已有 plan 时报告 `InconsistentState`；快照注入 plan
而日志无 plan、字段被篡改、未知字段或非法值均拒绝。此切片不保存 plan body、不构造 controller、
不重放、不派发新 Attempt，`resume_authorized`/`complete_recovery_coverage` 仍为 false。

```bash
cargo test --test recovery_input   # 60 passed
```

新增回归覆盖实际 controller 计划（启动、Executing、目标修订后 plan revision 2/goal revision 2/
Planning/object_version 3）的捕获与持久化、恢复访问器、篡改/缺失 plan 的对账失败、旧记录无 plan
字段和日志无 plan 时注入快照 plan、未知 plan 字段；lib 另覆盖非法 plan 字段校验。StateStore 过去不重放 plan revision 对
TaskRun/goal_revisions_used 的影响；2026-12-28 已新增正式 `goal_revision_created` 事实，并重放
goal revision 预算、heartbeat 和 object_version（见顶部新章节）；随后修订 evidence 立即提交及
RecoveryInput 的 plan revision/预算对账也已补齐（见顶部最新章节）。独立 `plan_invalidated` 事件
已由 2026-12-29 切片补齐；controller 恢复和跨进程 resume 仍未完成。

## 2026-12-28 Memory promotion decision policy 锚定

`record_memory_promotion_decision` 只接受 project target；`policy_decision_ref` 必须唯一指向
当前日志中真实的同作用域 `policy_decision` 事件（正确 project/goal/task_run/loop、工具
`promote_project_memory`）。accept/supersede 要求策略决定为 allow 或 require_human_approval；
对这些决定，block/warn/require_checkpoint、跨作用域、错误工具、缺失、重复、非 policy、坏
schema 或无法解析的 decision 均在 append 前拒绝；reject/defer 只要求合法同作用域 promotion
policy 事件，block/warn 可用于支撑决定。事件仍写 metadata-only、`materialized=false`，不创建
MemoryRecord、不消费审批、不验证 validation_refs 的事件存在性。

```bash
cargo test --test loop_controller   # 72 passed
```

positive 测试已改用真实 policy 事件，并覆盖 accept/supersede/reject/defer 成功路径；负例覆盖
goal/task to_scope、缺失/重复/非 policy/坏 schema/坏 decision、跨作用域 policy、错误工具和
accept 的 block/warn/require_checkpoint，断言完整事件数和 decision 事件数不增加且 MemoryStore
不变。本切片不构成 promotion materialization、wiki 发布或完整 P6 验收。

## 2026-12-28 显式可信宿主 Wiki 检索

新增 `ReadOnlyLoopController::retrieve_project_wiki`：宿主提供授权 scope、已发布页面快照和
当前来源状态；控制器校验当前 project/goal/task 兼容后，以 host-only 只读工具
`retrieve_project_wiki` 通过 PolicyGate 并记录策略决定，再调用既有 `query_project_wiki`
返回 citations/claims 或 `None`。策略拒绝前不读取出版物，拒绝后不写 wiki 事件；非法 topic/
retrieval_id、自身 project/goal/task 身份、project/goal/task 不一致或 `task_id Some + goal_id None`
的 scope 在策略前拒绝；授权 scope 只读取并克隆一次后传入查询。策略事件绑定当前 loop/task_run；
策略允许后先追加 run-bound `wiki_retrieval_requested`（记录授权 project/goal/task scope 与
retrieval/policy 引用），再执行查询；控制器路径的 wiki 复核/失效事件绑定 loop/task_run/attempt
并带 retrieval/policy 引用，信封 goal/task 使用当前控制器身份并另存 page_goal_id/page_task_id。
直接查询仍保持项目范围、无运行绑定。scope 无效或策略拒绝不写 request/wiki 事件；request
追加失败则不查询，先前 policy allow 事件可能保留（fail-closed 审计部分失败窗口）。

```bash
cargo test --test wiki_contracts   # 26 passed
```

新增测试验证允许策略下返回 citation 与按序的 policy/request/wiki 事件、request 记录授权
scope、foreign/missing/task-only scope 拒绝且 publications 未被读取、scope 只读取一次、策略拒绝
仅留下 policy decision 且不写 request/wiki、非法 topic/retrieval_id 拒绝、project-wide scope
不泄露 goal/task 绑定页面并记录空 scope request，以及控制器路径的 wiki 事件携带
loop/task_run/attempt 和 retrieval/policy 引用；项目级页面经恢复评估不报告 InconsistentState；
host-only 工具不在 baseline。该入口不建立默认 wiki-first、
可信发布目录/存储、promotion、低风险自动发布或 prompt 注入；这些包 6 验收仍未完成。

## 2026-12-28 WorkingMemory 计划元数据

`WorkingMemory::plan()` 经严格只读 `plan_revision_projection` 暴露当前计划的
`plan_revision`、`goal_revision`、`stage`、`object_version`、终态/验证序号。投影失败使
WorkingMemory 不可用；计划属于 TaskRun，允许 fallback 的 attempt 切换。视图不包含 plan/goal/
loop ID、目标正文、步骤摘要或项目候选，不自动注入 prompt，原步骤窗口不变；计划终态/验证序号
只是原始元数据，不代表验证通过、恢复或授权；视图本身不追加事件
或写 StateStore，`working_memory()` 仍先执行 `prepare_action()`，待处理人工命令按原流程写审计。

```bash
cargo test --test working_memory   # 8 passed
```

测试用真实 controller 启动计划、推进到 `Executing`、执行 `revise_plan_objective` 后断言
plan revision 2/goal revision 2/Planning，并检查 Debug 输出不泄露 ID、目标或正文；同时覆盖
无计划视图、非法计划历史/末条计划事件截断 fail-closed、跨 fallback attempt 接受及终态/验证
序号映射。该扩展不关闭默认 wiki-first、可信发布目录、memory/wiki promotion 或 WorkingMemory
持续闭环验收。

## 2026-12-28 严格只读 goal/plan revision 投影

新增 `plan_revision_projection::project_plan_revision`：对完整事件历史与显式
project/goal/loop/task scope 做严格只读投影，校验作用域/loop aggregate、schema、每个计划
事件非空 attempt、严格递增序号、初始计划版本、目标/计划修订父子链、阶段转移和终态后事件；
终态事件必须有 `from_stage`/`object_version`。计划属于 TaskRun，fallback 的改变 attempt
不会使历史失效，attempt 不作为授权/归属依据。终态验证序号仅作为投影值，由摘要再核对已引用
事件。没有计划事件返回 `Ok(None)`；其余矛盾返回明确错误。`provider_markdown_summary` 按此
投影决定计划阶段，非法历史返回 `InconsistentHistory`，不再把最后一条计划事件直接当成功阶段。
`ReadOnlyLoopController::begin_plan_execution` 同时拒绝非 revision 1、带 parent 或非初始
goal revision 的新计划，生产者与投影的起始版本约束保持一致。

```bash
cargo test --test plan_revision_projection   # 9 passed
cargo test --test execution_query             # 48 passed
```

测试包含真实 controller 生成的计划与 `revise_plan_objective` 事件、完整阶段链、跨
fallback attempt 的历史、错作用域/序号、非法转移、终态字段缺失/终态后事件及“无效计划历史
不报告成功”。该模块不写事件或
StateStore、不改变预算/审计/授权，也不构成 controller 恢复、跨进程 resume 或正式修订事件
合同；这些 P5 验收仍未完成。

## 2026-12-28 当前提交离线安装复核

对 `ba0751e` 的 Git archive 安装版本执行离线安装验收：

```bash
unshare -m bash -c 'mount -t tmpfs tmpfs /temp && mkdir -p /temp/steerbox && bash scripts/verify_local_install.sh --committed'
# install_source=committed sha=ba0751e613dae94aa8bbe4eb4054940ec3a08381
# local_install=passed
```

脚本退出 0；安装实现、初始化与防覆盖、profile/预检、取消与 takeover 发送前零调用、安装版
Markdown draft 写入、loopback 在途取消、写后失败保留、三协议 append-only 取消/成功/断链、
源码 apply/set、受限路由审批和禁用凭据失败等检查均通过。该运行不解析真实凭据、不调用
外部模型、不验证实际账单或 live P1-P4；stdin 新选项由 bin 级定向测试覆盖，不包含在本脚本
的专门检查中。

主沙箱的 `/temp` 默认只读，第一次尝试在完成安装后于 `/temp` 临时目录创建处失败；改用与
测试相同的隔离 tmpfs `/temp` 后完整重跑通过。该环境失败不计为产品回归。

## 2026-12-28 provider-markdown 进程内 stdin

`loop provider-markdown` 新增 `--stdin-commands once` 并复用 `StdinCommandBridge` 与相同的
启动首轮 poll/安全边界/失败语义；预检和无效值拒绝。新增测试用注入 reader 与 Markdown CLI
执行路径验证：首条预排队 `Cancel` 在任何 Markdown 模型发送前提交，结果以安全字符串报告
`cause=cancelled`，没有 transport 调用、`README.md` 未变、命令为 `Applied`、事件无
`model_call_started`；并验证执行解析接受而预检解析拒绝该标志。

```bash
cargo test --bin steerbox stdin_queued_cancel_is_applied_before_markdown_model_call
cargo test --bin steerbox            # 194 passed
```

桥的核心失败、回退取消和重试污染防护仍由 provider CLI 的 `stdin_` 五项测试覆盖；
Markdown 授权、路径、checkpoint、验证和一次写入范围未改变。

## 2026-12-28 前台观察进程内 stdin

`loop provider --stdin-commands once` 启动 stdin 命令桥并同步执行一次首轮 poll：首轮 poll
返回的第一条预排队命令可在首个模型发送前提交，其余预排队命令由工作线程继续读取，可能与首个
发送竞争；调用期间桥线程继续读取，controller 通过 `observe_during_call` 分类，
并在调用后的安全边界应用，不能打断在途 HTTP。非法 JSON 行被拒绝并继续；读取 I/O 失败、
超长行或 EOF 残缺行标记桥失败；若 loop 尚未开始不提交取消，避免污染同身份重试；已开始时
尝试提交取消；首轮 poll 后、`loop_started` 写入前的窄窗口内不提交取消，若 provider 随后继续
启动则可能完成调用并由 bridge failure 返回错误。桥失败让本次调用返回错误，但不自行重试模型。
`preflight-provider` 拒绝该执行选项，解析拒绝缺失、非 `once` 或重复的标志。

```bash
cargo test --bin steerbox stdin_    # 5 passed
cargo test --bin steerbox           # 194 passed
cargo test --test user_command_inbox # 34 passed
```

当前五项测试验证：预排队取消零模型调用、调用期间读取失败后一次模型调用被取消、loop 未开始
时读取失败不留下取消且同身份重试成功、残缺 stdin 行在 provider 运行前失败、标志解析/预检拒绝。
上述五项测试首先覆盖纯观察 `loop provider`；`provider-markdown` 的进程内 stdin 接线
见上一节，常驻控制面和 live E2E 仍未验收。

## 2026-12-28 真实 OS stdin 命令桥与共享标志修复

`steerbox command listen <config.json>` 通过 `UnixCommandReader::stdin` 和 `CommandPoller`
读取真实子进程 stdin 的 `UserCommand` JSONL，提交持久化 inbox 并输出 metadata-only 摘要；
EOF 退出，坏 JSON/非法命令/额外参数拒绝。它不把 stdin 嵌入 provider 进程，也不替代后台 worker。

`UnixCommandReader` 的 Linux `stdin()` 改为以独立文件描述读取，避免调用方终端遗留
`O_NONBLOCK`；`from_fd` 在 drop 时恢复原共享文件状态标志，并增加管道标志回归。

```bash
cargo test --test command_listen_cli      # 2 passed
cargo test --test user_command_inbox       # 34 passed
cargo test --test runtime_cli              # 33 passed
```

本切片只验证独立进程 stdin 到持久化 inbox 的桥接和标志安全；它不接入 provider 进程内
stdin（后续切片见上文），live provider 中断实测及完整包 4 E2E 仍未验收。

## 2026-12-28 源码验证反馈输入

源码 apply/verify 输出现在带闭合 `model_feedback` 元数据对象。新增库类型校验与
metadata-only observation，以及 `loop preflight-source-proposal` /
`provider-source-proposal --after-verification <apply-or-verify-result.json>`。预检会读取该 JSON，
要求反馈路径在本次源码清单中且 `after_sha256` 等于当前源码摘要，然后替换 observation 并
计入 `authorization_sha256`；默认不查历史，显式 `--require-verification-history once` 才校验事件
provenance。不解析凭据、不写历史、不联网、不批准写入、不运行测试。

命令与结果：

```bash
cargo test --lib source_patch::source_feedback_tests          # 3 passed
cargo test --test source_patch_apply_cli                     # 78 passed
cargo test --test source_proposal_preflight_cli              # 12 passed
cargo test --bin steerbox provider_readonly_cli              # 17 passed
```

反馈单元测试覆盖正常 observation、闭合键集、无源码正文、未知字段、空/越界/控制字符路径、
非法或相等摘要、错误状态、`tests_run=true`、验证序号为零、所有必填字段缺失、非 `updated`
`state_projection` 拒绝。预检测试验证反馈改变来源授权摘要、陈旧 after 摘要、非授权路径、坏 JSON、
超限文件和缺失文件被拒绝，旧授权不能用于带反馈的执行且状态不变。2026-12-28 的干净 HEAD
源码提案 live 及独立 operator 审查/apply/字节验证见 [LIVE_SOURCE_PROPOSAL_2026_12_28.md](LIVE_SOURCE_PROPOSAL_2026_12_28.md)；
同一 TaskRun/Attempt 的模型源码反馈闭环、自动功能测试与通用源码任务仍未实现或验收；本记录不代表
P1-P4 联合验收完成。

## 2026-12-28 恢复检查重复事件身份拒绝

`recovery_inspector` 的有界事件扫描新增 `invalid_event_id` 拒绝：空或重复的
`event_id` 在第一条坏记录处停止，后续不进入投影比较，`recovery rebuild-state`
因此也不会用带重复身份的日志重建或改写状态。覆盖命令：

```bash
cargo test --test recovery_inspect_cli
cargo test --test recovery_rebuild_cli
cargo test --test recovery_inspect_audits_cli
```

分别通过 22、18、8 项；`cargo fmt --check` 与
`cargo clippy --lib --bins -- -D warnings` 通过。新增用例验证重复身份与空白
身份都产生固定的 `invalid_event_id` 诊断、保留已封口前缀计数；`rebuild-state`
在事件身份非法或 State 与事件历史不一致时失败且不重写历史。该结果只覆盖事件身份门禁，
不关闭统一 current-state 更新、缺失/损坏历史下的跨账本恢复或完整 JSONL/JSON
恢复验收。

## 2026-12-28 P13 终态证据与任务收尾离线验收

实现提交 `d0fbb06`。先于同一源码目录运行 `cargo build --bin steerbox`，确保库测试
使用的相邻 CLI 与当前源码一致，再执行：

```bash
cargo test --lib offline_repair_through_recheck_test_once -- --ignored --test-threads=1
```

一次完整复跑通过，耗时 52.05 秒。测试使用合成中转，不调用真实付费模型；它在两个隔离
构建目录执行修前、修后构建与测试，核对已消费审批、模型账本、发布、回执与工作区字节，
然后通过真实 CLI 写入三条终态事件：

- 第 22 号 `task_run_repair_verified`，第 23 号 `attempt_finished(succeeded)`，
  第 24 号 `task_run_succeeded`；父失败 Attempt、`repair_verified`、预算与 80 个已报告
  token 保持不变。
- evidence-only 和 evidence+attempt_finished 前缀均可重建为未完成 TaskRun，不会被
  当成成功；成功后的第二次关闭被拒绝且不再追加事件。
- 待处理 Pause、被占用的审批锁、命令历史锁和模型成功账本锁，都会在追加前拒绝关闭；
  关闭成功前后模型账本、审批文件、proposal 与工作区源文件摘要不变。
- 错误 correlation、错误 loop 绑定、缺失或重复 attempt 终态序列均被 StateStore 拒绝。
  关闭报告明确给出 `actual_cost="unknown"` 和与预先 settlement 一致的本地金额；
  该金额不是供应商发票。

本地配套门禁：`cargo test --lib -- --test-threads=1` 为 471 passed / 1 ignored；
`cargo test --test empty_sum_reproduce_cli` 为 29 passed / 4 ignored；
`cargo test --lib state_store::task_run::closure_tests` 为 1 passed；
`cargo test --lib loop_controller::empty_sum::testing::inspection::parent::preflight::control::tests:: -- --test-threads=1`
为 10 passed；`cargo fmt --check` 与 `cargo clippy --lib --bins -- -D warnings` 通过。
本沙箱并行全量曾出现 3 项无关的 control 测试不稳定，但定向 10 项与单线程全量均通过。

注意：该 ignored 联合测试依赖同 profile 的匹配 CLI，且在本沙箱的若干次尝试中于更早的
审批/构建阶段间歇失败；上述 52.05 秒结果是一次完整成功复跑。它不包含真实 provider
live 调用、跨主机恢复或完整 P1-P4/Phase 1 验收。

## 2026-12-28 受控 Markdown 追加真实闭环（Chat，限定范围）

从提交 `3bc6723` 的 `git archive HEAD` 归档，在 `.steerbox/p14-live-20261228/src` 中用
`cargo install --locked --offline --debug --path . --root ... --bin steerbox` 安装调试版
（二进制 SHA-256 `sha256:05a3705c47216a9f8ac7a4a8c2a277d563079b139316bb07f87f2e538d0ebd3e`）。
新初始化项目 `p14live-20261227-165614-fd2387a2`，模板沿用
`/temp/steerbox/llm-check-20261123/config.json` 的单个中转 profile
（`deepseek-v4.1-flash-1017`，`openai-compatible-chat`），并设置 `reported_token_limit=4096`。
`config check-credential` 返回 `{"credential":"ready","network_used":false}`，
`loop preflight-markdown` 通过；随后只执行一次
`loop provider-markdown ... --workspace <isolated-workspace> --path README.md --authorize-markdown once --append-only once --credential-source env`。
未启用重试、fallback、反馈、修正、修复或外部网络探测。

CLI 退出 0，stdout 末尾为 `decision=CompleteLoop loop_status=Completed scope=markdown`。
`model-calls.jsonl` 记录一条成功调用：`model_call_id=call-live-md-loop-20261227-165614-fd2387a2-step-1`，
`resolved_prompt_pack_id=prompt-pack:sha256:cd290e31ddd9bf0b92e420d62d8c4ca3ee7e5130a9573553b24562234d06a01d`，
`finish_reason=stop`，input 639 / output 264 / reasoning 126 / reported total 903 Tokens，
`verification_status=passed`，无 `model-calls.failures.jsonl` 行。`model-call coverage` 对
`live-md-task-20261227-165614-fd2387a2` 报告 1 次已启动、1 次匹配成功、0 失败、0 未决缺口。
`execution summary` 为 `status=success, loop_status=completed, verification_status=passed`，
验证序号 15；`execution verify-markdown` 返回 `verified=true`、`history_status=success`、
`artifact_status=matches_checkpoint`、`content_hash_matches=true`、`missing_local_links=0`。
事件序列覆盖 task/attempt/loop/model/action/tool/verification/checkpoint/effect 全链路，
第 23 号事件为 `task_run_succeeded`，第 22 号为 `attempt_finished(succeeded)`。
工作区仅 `README.md` 追加一行，Git 状态为 `M README.md`，前后文件摘要分别为
`sha256:e8da78ddb5e1a3d78a6f3c20bf199a03139c2d9df0a9e8310a01174abb915bc7` 和
`sha256:528972151e643f63076751918c55ee3dd065445a8218650f39aad00dd8d8b079`。
命令输出、事件、状态、模型账本、工具记录、trace/checkpoint/effect 与工作区 diff 位于
`.steerbox/p14-live-20261228/evidence-markdown/`；已检查输出和审计文件不含认证值。实际费用
尚未与外部账单对账，模型调用在本地用量报告中为 `unpriced_calls=1`。

该次真实任务限 Chat 协议和受控 append-only Markdown 写入，不能代表 Responses/Messages
真实服务、真实跨供应商 fallback、通用源码开发/Bash、真实在途取消或完整恢复已经验收；
完整 P1-P4 与 Phase 1 仍未关闭。

## 2026-12-28 真实 Markdown 追加响应合同拒绝

使用 `13fef8d` 归档安装的调试版二进制，在提交后新建项目
`p14live-20261227-162554-e3823ff1` 上以同一第三方中转 profile 执行一次
`loop provider-markdown ... --authorize-markdown once --append-only once --credential-source env`。
未启用 `--recover-once`、`--fallback-model`、反馈、修正、修复或重试，
`reported_token_limit=4096`，`config check-credential` 与 `loop preflight-markdown` 通过。
请求得到上游响应并记录 `finish_reason=stop`；失败账本为
`failure_stage=provider_response`、`failure_class=response_unmappable`，事件错误为
`provider decision output rejected: invalid decision envelope`。该次上报输入 525、
输出 529、reasoning 389、总 Tokens 1054；无成功 `model-calls.jsonl` 记录，无编辑，
工作区 `README.md` 哈希保持 `sha256:e8da78ddb5e1a3d78a6f3c20bf199a03139c2d9df0a9e8310a01174abb915bc7`。
`model-call coverage` 为 1 次已启动、1 次匹配失败、0 个未决缺口。命令输出、事件、
失败账本与命令摘要位于 `.steerbox/p14-live-20261227/evidence-markdown/`；输出与审计文件
已检查不含认证值。两次获准模型调用至此均已使用，实际账单仍未知。

后续提交 `4824032` 将 Markdown 顶层响应提示明确为条件化 action，并在 append 动作
schema 中使用实际 workspace/授权路径；离线 `provider_markdown_runner`、三组 CLI/门禁
回归、库测试、格式与严格 Clippy 通过。该修复随后在第三次获准调用中验证通过（见上方正向链路记录），P1-P4 联合验收
仍保持未完成。

## 2026-12-27 P1-P4 真实中转尝试（未通过）

以 `git archive HEAD` 导出提交 `13fef8d`，在 `.steerbox/p14-live-20261227/src` 中用
`cargo install --locked --offline --debug --path . --root ... --bin steerbox` 安装当前提交的
调试版，再以独立新项目 `p14live-20261227-154038-8a182f37`、模板中的单个中转 profile
（`deepseek-v4.1-flash-1017`，`openai-compatible-chat`）和 `reported_token_limit=4096` 执行。
`config check-credential` 输出 `{"credential":"ready","network_used":false}`，
`loop preflight-provider` 通过。正式 `loop provider` 只发起一次请求；模型调用记录
`model_call_failed`，`failure_stage=provider_invocation`、`failure_class=permission`
（HTTP 403），无成功 `model-calls.jsonl` 记录；未启用 `--recover-once`、`--fallback-model`、
反馈、修正或修复。当时未进入 Markdown 任务，工作区 `README.md` 摘要未变（后续见 2026-12-28 记录）。命令输出、
事件、失败账本及摘要位于 `.steerbox/p14-live-20261227/evidence/`；已检查输出和审计文件
不含本次认证值，配置与凭据副本不在证据目录中。该次仅证明到达中转并得到权限拒绝，
不证明凭据、余额或模型可用；P1-P4 联合验收仍未完成。

对同一提交执行 `bash scripts/verify_local_install.sh --committed` 的离线安装验收另行通过，
退出码 0，输出 `local_install=passed`；该结果不连接真实中转或收费模型。

## Markdown 路径漂移与在途投影

`e9104c3` 将 CLI 的运行路径和工作区分离检查传到受控 Markdown 写入边界；
本次运行已观察到路径漂移后，即使路径恢复也不执行写入。2026-12-26
离线执行 `cargo test --locked --offline -j 2 --bin steerbox markdown_path_drift -- --test-threads=1`
和 `cargo test --locked --offline -j 2 --test provider_markdown_runner -- --test-threads=1 --quiet`，
分别 4 项和 54 项通过；全目标严格 Clippy、格式与 diff 检查通过。合成测试覆盖
持续漂移、检查时漂移、漂移后恢复及反馈路径不重复发送，并核对模型账本。
路径检查与 OS 文件操作不是原子事务；该结果不证明完整崩溃恢复、全部多模型
路径或真实供应商验收。

## 审批审阅在途状态投影

`77cb29d` 将审批模型审阅接入既有的尽力启动投影；审阅进行时可看到
Running Loop 和 TaskRun，审批仍保持 Pending。2026-12-26 离线执行
`cargo test --locked --offline -j 2 --bin steerbox approval_cli::tests -- --test-threads=1`，
9 项通过。合成回归覆盖投影暂时失败后的收尾和模型失败与最终投影失败并存。
该结果不证明统一状态投影、真实模型验收或崩溃后续跑。

## 当前工作树库回归与审批故障注入

2026-12-26，在 `c5928aa` 及未提交的 P13 核验改动工作树上，
`cargo test --locked --offline -j 2 --lib -- --test-threads=1 --quiet`：
442 项通过、1 项忽略、0 项失败。此前同一工作区的库回归为 440 项通过、
1 项忽略、1 项失败：审批固定构建故障注入测试在 `DirectorySync` 场景
未得到预期的 I/O 错误；当时未记录错误类别，原因未知。新增测试断言诊断后，
该用例的单次定向复验通过，不证明此前失败原因已经解决。墙钟倒退可能触发
更早的审批拒绝，但没有当次错误类别证据，不能认定这就是根因。
新增源码事件冲突边界单测通过；格式及 diff 检查通过。这些结果不包括
默认忽略的 P13 联合验收，也不证明真实模型开发、跨进程恢复或 Phase 1 完成。

## a333d74 离线安装验收

2026-12-26，对提交 `a333d7472cecc4ef64fd5c65378d07e9817bb75f` 的归档执行
`./scripts/verify_local_install.sh --committed`，退出码 0，输出 `local_install=passed`。
安装版完成初始化、配置导入、源码预览与受控编辑；Chat、Responses、Messages 三协议
Markdown 追加测试使用本机合成回环并通过。未启用额外固定样例构建或模型来源参数。
锁定依赖 `pin-project-lite 0.2.17`、`serde 1.0.229` 及对应 `serde_core`、
`serde_derive` 有撤回警告，离线缓存支持本次构建。此结果不证明真实中转调用或实际账单。

## 当前工作树初始化回归

2026-12-26，在 `a333d74` 加本轮只读核验改动的工作树上运行
`cargo test --locked --offline -j 2 --test init_cli -- --test-threads=1`，
16 项通过。覆盖中转模板初始化、配置导入、并发与已有配置保护，以及离线预检。
这不是安装版或真实中转调用验收。
同一工作树执行 `cargo test --locked --offline -j 2 --test multi_backend_binding -- --test-threads=1`，
2 项通过，覆盖混合协议后端与指定审核模型的身份绑定；仅使用合成配置。

## P13 修前修后只读核验

在 `a333d74` 上接入只读核验期间，离线常规回归中库 433 项、原版 CLI 29 项、
恢复输入 58 项、任务状态 35 项通过；5 项默认忽略。新增合成历史核对构建和测试启动引用、
额外关联事件及回放拒绝，以及同一构建回执跨验证键的合成审批冲突；
CLI 覆盖帮助、参数和缺证据拒绝。严格 Clippy 和 diff 检查通过。
这些结果不证明只读核验正向路径：扩展后的完整联合用例尚未通过，不能沿用上一轮单次验收。
随后按新单次授权执行扩展联合用例一次，`decide-empty-sum-disclosure` 退出 1，
测试只输出 stdout 0 字节、stderr 74 字节；用例失败，未进入修后构建或只读核验。
不能据此判定拒绝原因或宣称该入口正向通过；该次授权已消费，不自动重试。
另一次独立授权的联合运行在构建匹配 CLI 后执行一次，原版测试命令退出 1，
但 stderr 未匹配预期的固定功能失败提示，断言失败（7.59 秒），尚未进入修后核验。
未记录该次 stderr 分类或回执，失败原因未知；该次授权已用完，不自动重试。
推断（中等置信度）：74 字节与当前统一的披露审批未确认提示长度一致，但长度不能
证明实际输出，也不能区分时钟、锁、历史或审批写入问题。用例已增加固定白名单分类，
未知 stderr 只报告类别和长度；该诊断尚未通过新的联合运行验证。
后续普通 CLI 双线程整组复验 19 项通过、1 项忽略、1 项失败：
`model_fixed_and_comment_run_isolated_build_and_test_once` 期望退出 0、实际退出 1，
脱敏诊断为 `test_dir=false`。原缺少不确定回执的测试本次通过。两次失败原因均未确认。
随后单独运行双版本用例，修复版测试通过，但另一次检查失败。该次测试记录完成时间
`2026-12-26 10:32:53.700765735 UTC`、检查前 `10:32:53.743262816 UTC`、
检查后 `10:32:53.190155651 UTC`，即检查期间墙钟倒退；本次结果退出 101。
这是该次时序拒绝的直接证据，不能推断之前所有失败都有相同根因。
之后同一普通单项用例在新临时样例中复验通过，耗时 19.85 秒；不改变前次失败记录。
墙钟回退还可能影响审批限时和跨进程恢复：EventLog 序号可以证明同日志追加顺序，
但 UTC 本身不能证明审批实际经过的时间。需后续设计同启动周期的单调时间、启动标识、
持久异常检测及重启后的不确定状态；不得自动延长授权或重发未确认的副作用。
当前 `recorded_at` 在事件构造时产生，不表示同步落盘完成的实际时刻。

后续在 `d705290` 加 P13 审批时间窗与只读核验的未提交工作树上串行执行
`cargo test --locked --offline -j 2 --test empty_sum_model_source_cli -- --quiet --test-threads=1`：
19 项通过、1 项忽略、1 项失败，耗时 118.15 秒。失败用例
`candidate::unexpected_probe_stderr_is_incomplete_without_a_verdict_or_replay`
在只读核验返回固定提示 `fixed verification evidence unavailable`，根因未知；
不能仅据此归因时钟，也不能将该组记录为通过。
加入脱敏诊断后的单项新运行再次失败：退出 1、stderr 类别
`verification_unavailable`、审批 `approved`、测试目录未确认存在、没有
`finalization_pending`。这些结果表明本次未观察到测试准备或消费证据，
不能唯一确定拒绝阶段或推断此前运行的状态。

## P13 同任务修后测试与重开

2026-12-26，基于 `0a1eccd` 加本次测试启动接线，先构建同版本调试 CLI，
再按独立单次授权运行下列联合用例一次。1 项通过，429 项过滤，36.81 秒，无重试。
该用例默认忽略，重新执行须单独授权。

```sh
cargo build --locked --offline -j 2 --bin steerbox
cargo test --locked --offline -j 2 --lib loop_controller::empty_sum::testing::inspection::parent::preflight::invocation::tests::joint::offline_repair_through_recheck_test_once -- --exact --ignored --test-threads=1 --nocapture
```

临时项目实际隔离编译两个版本，各执行一次检查器和五项探针。修前检查器退出 101，
空输入探针退出 42。一次内存合成中转返回修复，单独批准发布后修后检查器和全部探针退出 0。
核对六笔独立 Once 审批的身份、摘要与消费，核对修后测试时序。21 条事件重建为一个
Running 任务、两次尝试、四步、三次工具调用、一次模型调用和 80 个报告 token。
按合成价目本地计 270 纳美元，实际账单未知。重开后只读测试预检拒绝，文件快照不变。
本次未访问外网或真实模型，未确认安装版、持久成功终态或自主修复。

常规回归覆盖启动后消费前中断、消费后否决、每次执行前拒绝、重建及重复启动拒绝。

```sh
cargo test --locked --offline -j 2 --lib --test empty_sum_reproduce_cli --test task_run_state --test state_store --test recovery_input --test recovery_rebuild_cli --test recovery_report_cli --test approval_contract -- --quiet --test-threads=1
cargo test --locked --offline -j 2 --test empty_sum_model_source_cli -- --test-threads=2
```

首组 671 项通过、5 项默认忽略。第二组普通 CLI 19 项通过、1 项默认忽略、1 项失败。
`candidate::unexpected_probe_stderr_is_incomplete_without_a_verdict_or_replay` 读取回执时报文件不存在，
单独串行复验通过，15.14 秒。首次失败原因未确认，保留该异常记录。格式、严格 Clippy 和 diff 检查通过。

## P13 修后测试独立审批

2026-12-26，库内合成回执与临时审批账本验证摘要错配、产物变化、宽范围批准、
同键幂等、暂停时拒绝、重复拒绝和审批容量。人工拒绝覆盖披露、发布、构建与测试四种目标。
CLI 核对帮助、参数、缺证据拒绝与目录不变。未消费测试审批，未执行修后程序。

```sh
cargo test --locked --offline -j 2 --lib --test approval_contract --test approval_store_paths --test empty_sum_reproduce_cli --test recovery_input --test task_run_state -- --quiet --test-threads=1
```

427 + 30 + 6 + 29 + 58 + 35 共 585 项通过，6 项默认忽略。格式、严格 Clippy 和 diff 检查通过。

## P13 只读核对修后测试输入

2026-12-26，在临时副本上用合成回执和不含程序的占位字节核对测试意图。
覆盖唯一构建记录、无关后续任务、同一文件竞争发布、键和摘要错配、测试批准范围和有效期、
无回执、程序漂移及已有测试目录。预检不运行产物。CLI 覆盖帮助、参数和缺证据拒绝。
未执行从真实原版到同任务修后测试的跨进程联合验收。

```sh
cargo test --locked --offline -j 2 --lib --test empty_sum_reproduce_cli --test empty_sum_model_source_cli --test recovery_input --test approval_contract --test task_run_state -- --quiet --test-threads=1
```

分组结果为库 424、审批 30、原版 CLI 29、恢复输入 58、任务状态 35 项通过。
普通构建和测试 CLI 首轮 19 项通过，1 项失败。双候选用例在 `inspect` 退出 1。
增加测试审批时间断言并记录检查时序后，双候选单独复验通过，未定位首轮失败原因。
普通套件第二轮单线程 18 通过、2 失败，非校准错误候选在检查回执时失败，
动态产物漂移用例在构建预检失败。保留相同断言，双线程整组复验 20 通过、1 忽略。
以上各组分次通过 596 项，共 5 项默认忽略。间歇失败仍待定位。

## P13 修后构建启动与中断

2026-12-26，合成中转完成发布后在临时副本上验证。构建启动前否决不改日志。
第 20 条事件后分别在消费前和消费后阻止编译。两种现场都能从旧快照重建，
保留两次尝试、三步、两次工具和一次模型调用。重开拒绝重复构建，报告要求复核。
删除回读结果、改动策略、路径、工具、审批引用或伪造启动均被拒绝。
后续无关任务不影响前缀核验。定向复验输出两条中断分支，均未编译修复提案。

```sh
cargo test --locked --offline -j 2 --lib --test empty_sum_reproduce_cli --test empty_sum_model_source_cli --test approval_contract --test approval_store_paths --test recovery_input --test task_run_state --test recovery_report_cli --test recovery_rebuild_cli --test source_patch_apply_cli --test state_store -- --quiet --test-threads=1
cargo test --locked --offline -j 2 --lib reopened_history_requires_the_exact_preexisting_parent_and_failure -- --test-threads=1 --nocapture
```

分组累计通过 770 项，7 项默认忽略。首次普通 `empty_sum_model_source_cli` 为
19 通过、1 失败、1 忽略，参考修复版通过后注释版在 `test_preflight` 退出 1。
添加回执时间顺序断言后，单项和整组复验分别通过 1 项、20 项，安装校准仍忽略。
本机另一次 120 秒采样观测到系统时间倒退 4 次，最大约 1.31 秒。首次失败缺少
对应时间戳，根因待查。保留严格时间校验。普通套件含固定合成源码的离线隔离编译和探针，
不能代替这条同任务修复路径的实际隔离验收。格式、严格 Clippy、diff 检查通过。

## P13 修后构建申请和决定

2026-12-26，合成中转发布后核对新键、独立构建摘要和 Once 决定。覆盖重复决定不续期、
拒绝改键重领、固定输入漂移、暂停阻止批准但可拒绝。另复现其他任务仅追加启动记录，
经嵌套 repair 字段继承已保留调用时仍通过预检的问题。修复后竞争记录拒绝，无关启动保留。

```sh
cargo test --locked --offline -j 2 --lib --test empty_sum_reproduce_cli --test approval_contract --test approval_store_paths --test recovery_input --test task_run_state -- --quiet --test-threads=1
```

424 + 30 + 6 + 29 + 58 + 35 共 582 项通过，6 项默认忽略。格式、严格 Clippy 和 diff 检查通过。
申请与决定的正向路径使用库内持锁测试，CLI 已验证帮助、参数与缺少证据时拒绝。
没有消费修后构建审批、编译模型候选或运行修后测试。

## P13 修后构建预检

2026-12-26，合成中转完成单次发布后，在同一临时工作区打开既有账本。
核对九事件链、发布许可消费、结算、原版重放、提案与现存文件。截短发布历史、
逐项替换任务身份、调整策略、倒置时间、同目标竞争发布和相关尾部活动均拒绝。
无关尾部事件允许保留。重复只读预检摘要一致，未再发送、写入或消费审批。

```sh
cargo test --locked --offline -j 2 --lib --test empty_sum_reproduce_cli --test recovery_input --test source_patch_apply_cli --test task_run_state -- --quiet --test-threads=1
```

422 + 28 + 58 + 78 + 35 共 621 项通过，4 项默认忽略。格式、严格 Clippy 和 diff 检查通过。
正向覆盖库内持锁的候选核验，使用合成原版前缀及预检报告。CLI 只验证帮助、参数和
证据不足时拒绝。实际原版回执至修后预检的完整跨进程联测、修后编译和测试仍待验收。

## P13 已审批修复的单次发布

2026-12-26，复用合成中转与临时工作区，检查结算后提案、专用 Once 审批、发布启动、
消费、源码替换、写后回读及重复发布拒绝。先复现授权缺来源、异任务占用审批编号和
工具调用编号仍能写入，修复后验证无冲突时仅写一次。另测暂存后否决保留原文件，
消费记录数和字节容量边界，以及审批落盘不确定时禁止复用。

私有恢复分别核对启动前缀和完整发布后历史。验证模型、工具、检查点、审批、轨迹和
副作用记录。篡改缓存用量、工具预算或四条写入事件任一发布摘要均拒绝。
匹配仍为 PendingAudit，不允许自动继续。

```sh
cargo test --locked --offline -j 2 --lib --bin steerbox --test approval_contract --test approval_store_paths --test empty_sum_reproduce_cli --test recovery_report_cli --test recovery_input --test source_patch_apply_cli --test task_run_state --test loop_controller -- --quiet --test-threads=1
```

420 + 179 + 30 + 6 + 28 + 69 + 58 + 64 + 78 + 35 共 967 项通过，6 项默认忽略。
格式、严格 Clippy 和 diff 检查通过。正向写入走库内持锁回调，原版失败前缀为合成历史。
CLI 覆盖帮助、参数和证据拒绝。未执行隔离构建、真实模型、安装版正向发布或修后复验。

## P13 发布启动重放和冷启动核对

2026-12-26，合成历史从成功结算接入第 11 条专用启动。重开后原任务仍为第二次尝试，
累计两步、一次模型调用和一次工具调用。冷启动在有无快照时都保留 34 纳美元本地结算，
单独报告发布结果未知。拒绝失败、用量不确定、超额、竞用循环、重复启动和各项绑定错配。
额外复现另一任务的模型事件占用发布循环时状态重建错误放行，修复后覆盖领取前后两种顺序。
同内容、不同身份的工作区不能沿用原提案的发布摘要。

```sh
cargo test --locked --offline -j 2 --lib --bin steerbox --test recovery_report_cli --test task_run_state --test model_coverage_cli --test task_usage_cli --test empty_sum_reproduce_cli --test recovery_input -- --quiet --test-threads=1
```

413 + 179 + 28 + 35 + 58 + 64 + 35 + 44 共 856 项通过，4 项默认忽略。格式和严格 Clippy 通过。
仅验证启动重放和只读报告。尚未用此记录实际发布，私有恢复输入中无循环模型调用的对账也待接入。

## P13 发布审批与授权隔离

2026-12-26，合成中转在第二次尝试提供合格提案后，重开并独立核对 13 项发布摘要输入，
验证未申请时不能决定、摘要不符不写入、重复申请和批准不追加、不续期、相反决定被拒绝。
确认审批记录为 Once，期限 15 分钟，事件和源码字节不变，模型请求总数仍为一次。
通用入口不能登记、决定或消费该工具的许可。CLI 回归检查参数、帮助和缺少结算的拒绝路径。

```sh
cargo test --locked --offline -j 2 --lib --test approval_contract --test approval_store_paths --test empty_sum_reproduce_cli --test recovery_report_cli --test source_patch_apply_cli --test task_run_state -- --quiet --test-threads=1
```

413 + 30 + 6 + 28 + 59 + 78 + 35 共 649 项通过，6 项默认忽略。格式和严格 Clippy 通过。
正向决定覆盖持锁的内部核验和审批存储，未通过 CLI 重新执行完整原版构建与模型调用。
本组不验收受控发布、修后构建或测试结果。

## P13 命令行单次费用确认

2026-12-26，接线前四条 CLI 回归均返回不支持命令，接线后验证固定参数顺序、审核与构建摘要、
调用 ID、两项独立风险确认、价目完整性及本地上限。配置缺失或参数非法时无写入，不回显参数。
单独核对只有成功交付私有提案才返回成功。合成解析器覆盖三协议、匿名配置、错配、重复取值
和解析失败。模拟费用错配时未进入传输准备，准备失败时未扣账、未消费审批、未发送。

```sh
cargo test --locked --offline -j 2 --lib --bin steerbox --test empty_sum_reproduce_cli -- empty_sum::testing::inspection::parent repair_request --test-threads=1
```

21 + 1 + 4 项通过。没有使用真实凭据或收费模型，未验证成功的外部请求或实际账单。

## P13 扣账前的账本检查

2026-12-26，先在成功账本中写入一行空行，复现启动仍放行的错误。
修复后在双账本锁内复用重开检查，拒绝后审批和事件文件字节不变，合成发送次数为零。
成功和失败账本均检查缺尾换行、非法行、9,999 与 10,000 条的边界及单条 8 KiB 余量。
Messages 必须提供认证引用，Chat 和 Responses 保留无认证配置的预检兼容性。

```sh
cargo test --locked --offline -j 2 --lib empty_sum::testing::inspection::parent -- --test-threads=1
```

18 项通过。容量检查只反映发送前的快照，无法保证调用期间其他任务不会追加记录。

## P13 已结算提案只读核对

2026-12-26，合成成功调用重开后，将当前私有文件与审批、账本和原始文件重新比对。
验证当前候选摘要、无发布授权、事件字节内容及模型次数不变。分别改审核摘要、提案字节或
缓存读计数均拒绝。另测私有目录、暂存与最终文件并存、审查期间替换、CLI 参数错误
以及缺少已结算证据时无写入。完整原版复现到正向 CLI 核对尚待单独联合验收。
对账式 `usage` 和 `coverage` 共用专用历史封口检查，旧普通历史保持兼容。

```sh
cargo test --locked --offline -j 2 --lib --test empty_sum_reproduce_cli --test recovery_report_cli --test model_coverage_cli --test task_usage_cli --test source_proposal_cli --test source_patch_apply_cli -- --quiet --test-threads=1
```

404 + 21 + 59 + 35 + 44 + 5 + 78 项通过，4 项默认忽略。格式及严格 Clippy 通过。
无外网、无真实模型、无新原版隔离执行。

## P13 本地结算重建

2026-12-26，合成历史新增第 10 条结算事件。原断言仅允许 9 条，接入结算后曾失败；
现在区分发送前中断、终态后结算溢出和已结算三种情况。验证重开后重新算价，
拒绝只有费用被改写、缺少必填空值、重复结算，以及成功或失败账本任一计数或输出引用错配。
六项用量为输入、输出、报告总量、推理、缓存读和缓存写。合成 10 输入、4 输出样例中，
6 个普通输入、3 个缓存读和 1 个缓存写按冻结费率合计 34 纳美元（含输出）。
未知用量保留 1600 纳美元。实际费用仍未知。

独立算术回归先复现矛盾分量低估（78，预期 164 纳美元），再验证修复。
当输入或输出缺失、低于已知子项时，取已知缓存费用与输入估算的较高值，
用推理量作为输出下界，再与原保守总额比较。两种算法不叠加。11 项计价测试通过。

```sh
cargo test --locked --offline -j 2 --lib --test model_call_store --test model_coverage_cli --test task_run_state --test empty_sum_reproduce_cli -- --quiet --test-threads=1
cargo test --locked --offline -j 2 --test recovery_report_cli -- --quiet --test-threads=1
```

第一组 401 + 36 + 35 + 35 + 19 项通过，4 项默认忽略。第二组 59 项通过。
追加样例验证总量与分项冲突时仍可显示两本记录一致的保守费用。修复前返回空值，
修复后显示 2034 纳美元并要求复核。事件与账本不符时仍隐藏费用。
没有外部请求、授予恢复权限或执行新的隔离构建。

## P13 单次调用与私有提案

2026-12-26，Linux 合成历史与临时账本覆盖第二次 Attempt 的单次调用。
在原有父任务重开用例内使用内存中转，核对实际发送体摘要、扣账与消费先于发送、
许可沿用原截止时间、重开拒绝、工作区原文不变及私有提案与成功账本的摘要一致。
超时、模型错配、越界路径、用量缺失和超额均不交付提案。
扣账后暂停或过期时零发送；三种固定审计事件 ID 被占用时零扣账、零消费。
合成价目下正常响应估算 270 纳美元，用量缺失保留 1600，超额样例计 2150。
Chat 覆盖这条组合路径，Responses 和 Messages 在适配器层核对请求、结束原因和用量。

```sh
cargo test --locked --offline -j 2 --lib --test approval_contract --test approval_store_paths --test empty_sum_reproduce_cli --test recovery_report_cli --test task_run_state --test model_coverage_cli --test model_call_store --test model_call_controller_audit --test source_patch_apply_cli -- --quiet --test-threads=1
cargo test --locked --offline -j 2 --lib --test audit_store --test model_coverage_cli --test recovery_report_cli --test task_run_state -- --quiet --test-threads=1
```

首轮 821 项通过、6 项默认忽略。补齐专用历史末尾换行检查后，第二轮
400 + 14 + 35 + 53 + 35 项通过。覆盖事件与账本缺尾换行、同时改写两条事件为普通
Loop、路由和时间错配、成功与失败两本账的核对。普通旧日志保留原规则。
格式与严格 Clippy 通过。未执行隔离编译原版的忽略用例，未调用外部模型。
此轮没有验证真实费用、持久结算、源码发布及同任务修后复验。

## P13 本地启动与披露消费

2026-12-26，使用合成历史、真实临时事件和审批文件验证内部启动步骤。
先验证一次人工费用决定和仍有效的专用许可，再试重建、追加调用扣账、消费许可。
错配审核摘要、调用 ID、价目、低限额或未接受输入上限不确定性均拒绝。
另模拟扣账已写入而许可仍为 Approved 的中断窗口，重开后拒绝再次启动，
两份账本字节不变。审批层另注入部分写、完整写后报错、文件和目录同步失败。
无网络请求。未建立实际用户授权来源、模型送达或结算证据。

```sh
cargo test --locked --offline -j 2 --lib --test approval_contract --test approval_store_paths --test empty_sum_reproduce_cli --test recovery_report_cli --test task_run_state -- --quiet --test-threads=1
```

常规目标通过 388 + 28 + 6 + 19 + 43 + 35 项，共 519 项。
新增独立隔离用例后再跑 `empty_sum_reproduce_cli`，19 项通过，4 项默认忽略。
格式、严格 Clippy 通过。`execution::original_failure_starts_local_dispatch_once`
已编译，尚未执行。

## P13 两本模型账的结果互斥

2026-12-26，修复前定向集成测试 1 项通过、2 项失败。同一固定修复调用的成功和
失败并发追加均返回 `Ok`，先写成功再写失败也未被拒绝。改动后 `repair_outcome`
定向测试 6 项通过。覆盖相反顺序、跨任务同调用 ID、并发竞争、文件和目录同步故障、
两本账缺末尾换行、相同内容重复落盘、原样确认和普通调用兼容。仅在固定调用编号上
按成功账、失败账顺序加锁。检查不证明实际发送、结果来源或已结算。

```sh
cargo test --locked --offline -j 2 --lib --test model_call_store --test model_call_controller_audit --test recovery_report_cli --test task_run_state -- --quiet --test-threads=1
```

按上述目标顺序通过 385 + 36 + 132 + 42 + 35 项，共 630 项。格式及严格 Clippy 通过。
同轮用内置离线检查核对既有 Chat 配置，结果为 `environment_missing`、
`network_used=false`。未执行真实服务验收。

## P13 调用扣账重放

2026-12-26 追加复核。修复前 `repair_claim_rejects_cross_task_model_charge_in_both_orders`
在先预留、后由其他任务扣同一调用编号时失败。修复后两个顺序均拒绝，
不同编号和没有预留的普通任务仍可重建。仅有孤立调度字段的快照不能启动普通控制器，
拒绝前后日志字节不变。控制器审计、冷启动报告、尝试父链、状态重建分别通过
133 + 43 + 5 + 35 项，格式与严格 Clippy 通过。

```sh
cargo test --locked --offline -j 2 --test model_call_controller_audit --test task_run_state --test recovery_report_cli --test task_attempt_lineage -- --quiet --test-threads=1
```

2026-12-26，合成事件在重开后区分 `reserved` 和 `dispatch_pending`。后者只扣一步和
一次调用，使用量未结算，实际费用未知。复核父诊断、预检摘要、披露请求 ID、时间和子尝试。
重复扣账、通用结算、伪造诊断后重算摘要均被拒绝，已保存的正确投影不能覆盖无效事件。
测试只验证重建与报告，未消费审批或发送请求。

```sh
cargo test --locked --offline -j 2 --lib --test task_run_state --test empty_sum_reproduce_cli --test recovery_input -- --quiet --test-threads=1
cargo test --locked --offline -j 2 --test recovery_report_cli -- --quiet --test-threads=1
```

分别通过 383 + 35 + 19 + 58 和 42 项，共 537 项。3 项隔离测试默认忽略。
最终格式检查和库及测试目标的严格 Clippy 通过。

## P13 独立披露审批

2026-12-26，`cargo test --locked --offline -j 2 --lib -- --quiet --test-threads=1`
对应的库目标通过 383 项。另运行 `--test approval_contract --test approval_store_paths --test empty_sum_reproduce_cli`
通过 28 + 6 + 19 项，5 项按原规则忽略。格式、严格 Clippy 和 diff 检查通过。
合成记录在持锁状态下重新打开，核对一次批准、拒绝、相反决定和扩大范围被拒、
同一请求重复操作不改变账本。通用审批注册、决定、精确消费及复用均拒绝。
首次申请按当前账本容量检查申请、决定和后续消费三笔记录，在模拟 9999 行时拒绝追加，
另测字节上限。该检查不为后续操作独占空间，决定时仍须重新检查。
CLI 检查了参数、仅有构建审批时的拒绝和目录快照。缺少真实回执到披露决定的联合正向证据。
本单元不消费披露许可，不做模型调用。

## P13 报价与确认预留

2026-12-26，`--lib` 381 项通过，`empty_sum_reproduce_cli`、`model_call_store`、
`task_run_state` 分别通过 17、32、35 项，3 项隔离验收默认忽略。覆盖严格报价文件读取、
重复键、越界、链接、参数错配、缺父失败拒绝、预览不写入、确认摘要漂移拒绝和追加失败。
2026-12-26 在 `ed268ab` 上按独立单次授权执行新版 CLI 联合离线验收，
1 项通过、21 项过滤，耗时 36.52 秒。临时项目固定原版编译、检查器和五项探针之后，
使用合成中转配置验证报价、拒绝错配摘要、唯一预留和重开预检。
未重跑旧父任务，未发送请求、发布源码或验证后续披露消费。下列命令仅记录已用授权。

```sh
cargo test --locked --offline -j 2 --test empty_sum_reproduce_cli execution::original_failure_supports_reviewed_cli_reservation_once -- --exact --ignored --test-threads=1
```

同轮 `empty_sum_model_source_cli` 初次运行 19 项通过、1 项忽略、1 项失败。
`candidate::compilable_noncalibrated_candidate_can_fail_independent_functional_tests`
在 `candidate.rs:294` 未取得可解析结果，诊断为 `test_dir=false`。
原用例单独串行复跑 1 项通过，耗时 34.36 秒。完整目标串行复跑 20 项通过，1 项按原规则忽略，
耗时 133.87 秒。初次失败原因未确认。格式、严格 Clippy 和 diff 检查通过。
补充诊断后，`empty_sum_model_source_cli noncalibrated_candidate` 串行通过 2 项。
核对测试授权已消费、退出码、固定标准错误类别和回执一致性。断言失败时仅增加
流长度、错误类别、退出码和授权状态，不回显子进程输出。此结果不能确认初次失败根因。

## P13 单次修复请求离线预检

2026-12-26，基于重开后的合成六事件历史核验预留和诊断。Chat、Responses、Anthropic
分别核对固定请求字节摘要，限制输出数量，拒绝自动升级。更换中转地址时正文摘要相同，
审核摘要变化。修改模型映射或协议时两种摘要都变化。供应商、源文件或预算错配时拒绝。
单独核对示例 JSON 可通过现有提案解析器，提示只带固定源文件和五个诊断字段。
CLI 覆盖缺预留、只有构建审批和参数错误的拒绝路径，核对目录快照及固定错误输出。
未执行真实构建回执到预检成功的 CLI 联合用例，未发送请求或确认输入 token 上界。

```sh
cargo test --locked --offline -j 2 --lib --test empty_sum_reproduce_cli --test prepared_provider_request --test config_anthropic_binding --test provider_run_identity --test task_run_state --test local_run_identity --test model_call_controller_audit -- --quiet --test-threads=1
```

上述工作树复验共 611 项通过，2 项按原规则忽略。格式、严格 Clippy 和 diff 检查通过。
旧日志首事件缺 Loop 绑定的普通 Retry 先复现 `RunIdentityConflict`，修复后可重开，
仍保持原有尝试和扣账。此前一次库测试 377 项通过，`repair_claim_survives_process_exit_without_audit`
在启动测试子进程时返回 `NotFound`。上述复验 378 项库测试均通过，启动失败原因未确认。

## 中转请求输出上限

2026-12-26，`prepared_provider_request` 9 项、`provider_adapter` 20 项、
`provider_model_adapter` 14 项、`resolved_provider_model_adapter` 17 项、
`responses_protocol` 21 项通过。Chat 和 Responses 合成传输分别核对未设置、1 和 512
的请求体及实际发送字节摘要，零上限被拒绝。12 组不同上限间的冻结请求复用全部零发送。
这是适配器级证据，未验证真实中转商是否执行上限，不能将其视为实际费用保证。

同日运行 `anthropic_adapter`、`anthropic_http_transport` 和 `config_anthropic_binding`
三个离线目标，分别通过 17、4、11 项。零上限在计算摘要和调用时均被拒绝，未触发传输。
上限 1 和 512 的摘要不同，各自与合成传输捕获的请求体逐字节计算结果一致。

## P13 领取后只读回查

2026-12-26，在完整六事件历史中复现了其他任务以父任务 ID 启动 Loop 时未被拒绝的问题。
修复后，在首次写入前拒绝父尝试冲突及缺少调用 ID 的预留，日志字节不变，原预留仍可回查。
另用非标准步骤名 `1` 验证组合调用 ID 冲突时零发送、预算不变。
`cargo test --locked --offline -j 2 --lib --test model_call_controller_audit --test task_run_state --test provider_run_identity --test local_run_identity -- --quiet --test-threads=1`
通过 372 + 132 + 34 + 21 + 10 项。格式、严格 Clippy 和 diff 检查通过。

2026-12-26，在 `c449d8e` 上扩展固定原版回查。未领取时沿用顶层 `failed_parent`。
领取后，先核对首次审批申请时间、原版诊断与父事件前缀，再用完整历史重建唯一子尝试。
只对匹配的验证键输出 `repair_reservation.failed_parent`，不增加授权或改变原版结论。
合成日志重开前后字节一致。插入同名但不同运行的事件后，父失败序号和预留序号从 5、6
变为 6、8。错配的回执、金额、序号、验证键和关联活动均不能产生可信预留引用。

`cargo test --locked --offline -j 2 --lib --test empty_sum_reproduce_cli --test empty_sum_model_source_cli -- --quiet --test-threads=1`
通过 372 + 13 + 20 项，3 项按原规则忽略。格式和严格 Clippy 通过。新增的领取后 CLI
端到端断言已编译，尚未执行。该检查仅确认本地事件与原版回执，仍须独立核对模型账本和实际费用。

## 跨协议缓存计量与拒绝引用

2026-12-22：`bash scripts/verify_local_install.sh --committed` 固定在
`27e50bd2210d191fa1d0b05f15943f37d2ffa5da`，退出 0，`local_install=passed`。
临时安装、初始化、导入合成 profile 与离线凭据检查通过。测试进程驱动合成 HTTP 回环，
安装版独立查询执行记录、交付结果和用量。三个协议的六组有向切换均返回
`installed_draft_delivery=passed`。每组合成首稿命中 2 个输入 Token、修正稿明确为 0，
请求命中率 1/2，输入命中率 2/6；核对每个后端的明细，无账单时不推算实际金额。
在途取消、写后失败、追加成功与失败、拒绝脱敏各有三组通过。禁用凭据负例只记录一次失败，
工作区未变。此快照不含后续 P13 父任务命令；不是实际中转、外部账单或在线安装验收。

另用 `cargo test --locked --offline -j 2 --bin steerbox -- readonly_refusal cross_protocol_draft`
验证 12 项通过。只读失败账本的供应商或端点与已配置前台路由不一致时，不再给出审计序号。
此前中转离线检查为 `environment_missing`、`network_used=false`，未发收费请求。

## P13 单次修复预留与重建拒绝

2026-12-22：Linux 库入口 `empty_sum::reserve_repair` 在事件锁内重核父任务五事件、
失败序号、四项证据、固定输入和已有模型账本，只追加一个子尝试的 `attempt_started`；
不调用模型、不消费审批、不写源码。预留金额为输入上限乘以普通输入、缓存读、缓存写三者的
最高费率，再加输出上限乘以输出费率。保存供应商、端点、模型、价目版本、四个纳美元费率和上限。
未知或矛盾的供应商用量后续必须按保守规则结算，预留本身不代表真实账单。

本地合成回归覆盖重复领取、额度/金额不足、父序号或时间错配、证据截短、普通 Retry 降级、
Loop 绑定、预留后心跳和模型调用次数为零。预留算术 10 项、五个常规集成目标 134 项通过，
4 项忽略，严格 Clippy 通过。库测试一次并行 368 项通过，另一次并行 367 通过、1 失败：
`source_ledger_terminals_must_be_present_and_unique` 的事件 16 时间早于事件 15，
实际判定为 `InconsistentState` 而非 `PendingAudit`。单独复跑及在 `5aaed31` 串行运行
`cargo test --locked --offline -j 2 --lib -- --test-threads=1`（368 项）通过；时间倒序原因未确认。

新版父任务联合验收在 `5aaed31` 工作树获独立单次授权。一次 target 拼写错误及一次
过滤零项均未运行用例。以下精确命令实际运行 1 项，通过 1 项、过滤 14 项（29.42 秒）：

```sh
cargo test --locked --offline -j 2 --test empty_sum_reproduce_cli execution::original_failure_is_bound_to_a_preexisting_task_once -- --exact --ignored --test-threads=1
```

覆盖固定原版检查器、五项探针、旧 pending 时序、父任务记录、子尝试预算预留、重开核验和
重复记录拒绝。仅使用隔离临时项目，不联网、不调用模型、不发布源码、不重试。该次授权已用，
证据不覆盖之后的控制器冲突检查和模型账本锁改动。

后续离线回归：`cargo test --locked --offline -j 2 --lib` 和九个合成集成目标串行运行，
库 372 项通过；原版 CLI 13、事件恢复 10、模型控制器 130、模型账本 32、账本路径 21、
Provider 身份 21、冷启动报告 39、任务重建 34、写前审计 25 项通过，共 325 项，另 2 项忽略。
验证普通同形失败重试、截短父证据和子 Loop 伪装拒绝、旧句柄与自定义步骤冲突零发送、
预留期间双锁互斥、坏尾拒绝及冷启动金额不计为支出。格式、严格 Clippy 和 diff 检查通过。

同日另经独立授权，Linux 审批数据与锁文件的[降权专项](APPROVAL_STORE_IO.md)运行 1 项通过，
7 项过滤。先前未收到单独确认的运行不计入验收，其他 runtime I/O 仍待验证。

## P13 父任务写入

2026-12-22：`empty_sum::` 和 `source_patch::` 两个过滤条件合计 82 项库测试通过。
原版 CLI 13 项、模型来源 CLI 20 项、源码发布 78 项、任务重建 32 项、尝试血缘 5 项通过；
共 148 项常规集成测试通过，3 项默认忽略。遗留构建目录的拒绝回归先失败，补齐检查后通过。
启动仅在原版审批前追加两条事件，收尾重核原版失败后追加三条事件。部分历史不自动补写。

`execution::original_failure_is_bound_to_a_preexisting_task_once` 的首次过滤匹配零项，
改正后实际执行一次通过，覆盖原版五项探针、父任务投影、重开和重复记录拒绝。
旧版执行前未收到该新增用例的单独授权，不计入正式验收。未调用模型或发布修复。

## P13 修前父任务回查

2026-12-22：按 [v1 引用合同](P13_FAILURE_FEEDBACK_CONTRACT.md#pre-fix-parent-reference-v1)，
用合成事件写入并重新打开 EventLog，核对工作区、项目、任务、时间顺序、四个引用、失败计数和
剩余额度。逐段截断、错配、已有子尝试、载荷中关联的 Loop、无对应事件的初始工具调用均不返回
`failed_parent`；读前后文件字节一致。最终 `cargo test --locked --offline -j 2 --lib empty_sum::`
通过 53 项。此前同一轮 `task_run_state` 32 项、`task_attempt_lineage` 5 项和原版 CLI 常规
9 项通过。此项只读核对未涉及生产者，后续写入验证单列于上节。

## P13 固定失败只读诊断投影

2026-12-22：固定 `empty-sum-v1` 的只读 `--reproduce` 回查在完整重核测试回执后，
仅对 `functional_test_failed`、退出码 101 且空输入探针退出码 42 的原版失败生成
`empty-sum-v1:test-diagnostic:1` 投影。投影只含固定分类、版本、源码/构建意图/测试意图/
回执摘要及 `projection_sha256`，不复制测试输出或自由文本；Baseline、Published、未知结果、
不确定执行和绑定错配均不生成。该投影是只读诊断，不证明模型已观察失败，不创建 TaskRun/Attempt、
不授予模型调用、源码发布、编译测试或恢复权限。

本次 `empty_sum::` 库测试 48 项、`empty_sum_reproduce_cli` 常规测试 9 项通过。另经单次授权执行
`execution::original_empty_sum_failure_is_reproduced_once_without_publication`（默认忽略），
1 项通过，未重试。核对了检查器、五项探针、原始回执与投影摘要、只读前后快照一致、
探针/测试意图错配及额外自由文本拒绝、构建和测试重放拒绝。没有调用模型或发布修复。

更正：上述单次授权已在 2026-12-22 17:34（北京时间）使用。会话恢复后误将同一回复当作新授权，
在 `b1d5628` 工作树额外运行同一原版测试一次（1 通过、14 过滤）。未联网、未调用模型或发布源码，
额外结果不计入正式验收。后续单次执行前须按审批标识核对既往执行记录。

## 审计锁释放复验

2026-12-22：三个合成回归先复现 event log、approval store 与 tool-call store 在
持锁描述符被 clone 后，释放原守卫仍无法立即获取锁。增加共享 RAII `AuditLock`：
持锁进程退出作用域时显式解锁；fork 子进程只关闭自己的描述符，不提前解除父进程锁。
测试确认临界区内仍互斥，守卫释放后立即可获取，且残留 clone 不解除后来取得的锁。
三项回归由修复前 3 failed 变为修复后 3 passed。

定向离线矩阵覆盖 lib、CLI、approval store、event log、tool-call store、
source-patch 和 recovery report，725 项通过，0 失败、0 忽略。
审批 pending 另覆盖未来时间、过期与合成 OS 锁竞争，锁错误仍作为锁错误返回；
同目标严格 Clippy 通过。未定位此前每一次并发失败的具体原因，也不证明其他存储、
真实降权权限或跨平台锁行为已验收。

~~~bash
cargo test --locked --offline -j 2 --lib release_is_not_delayed_by_a_duplicate_descriptor
cargo test --locked --offline -j 2 --lib --bin steerbox --test approval_contract --test approval_store_compat \
  --test approval_store_paths --test approval_store_process --test event_log_paths --test event_log_recovery \
  --test tool_call_store --test tool_call_store_paths --test tool_call_store_runtime --test source_patch_apply_cli \
  --test recovery_report_cli --quiet --no-fail-fast
~~~

## 拒绝待审批动作复验

2026-12-22：新增 `reject_action` 命令。离线合成覆盖 Markdown 待审动作、暂停中的
版本冲突、错误项目/Loop/Task、已批准请求、未知目标、缺少或带额外字段的载荷、无审批账本、
CLI 入队和终态幂等。有效拒绝写入 `interrupt_requested → action_rejected → interrupt_applied →
user_command_applied`，不改变 Loop 状态、版本、预算或工作区；无效目标只写固定原因的拒绝收据。
源码发布会保留精确匹配预定审批 ID 的预排队拒绝，并在登记审批后重新检查边界；拒绝成功时
不消费一次性授权、不创建检查点、不写文件。取消和暂停仍在更早边界优先处理。
恢复核验要求审批记录为匹配身份的有效 metadata-only Rejected 快照，拒绝链缺失、错序、错引用、
旧两事件链和副作用不确定均不会授权恢复。审批末行未封口、首次审计同步失败和预算对账反例均有
独立回归。另以事件 ID 冲突分别阻断 `action_rejected`、`interrupt_applied` 和最终命令回执：
审批快照已拒绝，前两种命令仍待处理，最后一种收件箱已记应用；三种均保留原始错误、阻止下一步
执行且停止条件为 `HumanRequired`。这不是断电或磁盘故障实测。
冷启动报告另覆盖完整拒绝、缺最终回执、缺审批和错审批四种历史。即使状态投影一致也提示复核，
输出目标审批的脱敏引用，不授予恢复权限。

中途一次模型账本锁释放后取得 `WouldBlock`，重复描述符回归先失败，`93cd4a4` 后成功与失败
账本均通过。另一次源码验证回放得到 `InconsistentState`，单独复跑与下列矩阵通过；已补失败时
的合成时间线诊断。尚未捕获该次失败原因，未放宽时间顺序或审批校验。

在 `72002b9` 加本次拒绝补丁的工作树执行下列默认并发矩阵：26 个目标共 1,113 项通过，
0 失败、0 忽略；同目标严格 Clippy、全仓格式和差异检查通过。

~~~bash
cargo test --locked --offline -j 2 --lib --bin steerbox --test approval_contract --test approval_store_compat \
  --test approval_store_paths --test approval_store_process --test event_log_paths --test event_log_recovery \
  --test tool_call_store --test tool_call_store_paths --test tool_call_store_runtime --test source_patch_apply_cli \
  --test recovery_report_cli --test recovery_input --test loop_approval --test loop_controller --test runtime_cli \
  --test model_call_store --test user_command_inbox --test provider_readonly_cli --test provider_markdown_runner \
  --test interrupt_capability_test --test execution_query --test recovery_inspector --test state_store \
  --test progress_lifecycle --quiet --no-fail-fast
~~~

## 供应商拒绝引用与联合复验

2026-12-22：在上方 26 目标命令中追加 `--test loop_model_routing`。集成人工拒绝、冷启动
复核和供应商引用校验后，27 个目标共 1,142 项通过，0 失败、0 忽略；同目标严格 Clippy、
全仓格式和差异检查通过。前述 1,113 项是增加四个冷启动测试、一个引用测试和路由目标之前的结果。

只读拒绝引用另核对步骤起止、唯一失败、质量评估、Loop 失败与 Attempt 终态证据；
错配、错序或同一调用同时成功与失败时，保留原始错误，不显示 `audit_seq`。
路由审批回归要求恰好一次路由决策和一次人工询问，序号匹配且模型零发送。三协议 Markdown
回环核查获准原文确实进入请求，拒绝诊断、警告、查询和运行目录不含合成私有标记。
该矩阵未访问真实中转，不证明实际供应商计费或全链路脱敏。

## 安装版拒绝查询与无账单用量

2026-12-22：`bash scripts/verify_local_install.sh --committed` 在 `a2cb39a` 退出 0，
`local_install=passed`。三协议合成回环由测试进程驱动，安装版 `execution show` 分别核对失败状态、
事件、脱敏和目录不变，取得三个 `installed_partial_refusal_redaction=passed`。另以同版源码精确
运行一次高风险路由审批控制器测试，非安装版模型调用。未启用额外构建、测试授权或真实中转。

随后在无账单报表工作树执行以下离线检查，272 项通过，0 失败、0 忽略，同目标严格 Clippy 通过。
其中 44 项为任务用量测试；无账单时仍需完整交付清单和事件对账参数。合成缓存一命中一未命中，
按请求计 50%，按输入 Token 计 25%；有价目也不生成实付金额。该改动未包含在上述安装快照内。

~~~bash
cargo test --locked --offline -j 2 --bin steerbox --test task_usage_cli --test model_coverage_cli --test cache_usage_protocols --quiet --no-fail-fast
~~~

## 安装版人工接管

2026-12-22：在提交 `f395473` 再次执行下述安装脚本，退出 0，`local_install=passed`。
三协议回环追加与断链不重试通过；禁用凭据负例仅记录一次失败，工作区不变。未访问真实中转。

2026-12-22：使用新增接管断言的工作树脚本执行 `bash scripts/verify_local_install.sh --committed`，
程序、模板及回环测试来自 `2115a435e3d4dff262b6e2ec8329df16ed6756d1`，退出 0，`local_install=passed`。
合成中转配置导入后，预提交接管命令，受控 Markdown 运行在发送前暂停；通过快捷命令重提、
执行查询和冷启动报告核对四事件链、接管标记、未授权恢复、运行目录和工作区不变。

~~~text
takeover_before_send=applied status=paused manual_takeover=true recorded_calls=0 tool_calls=0 workspace=unchanged
~~~

三协议回环追加成功及断链失败不重试通过。`credentials_disabled=failed` 是禁用凭据时的预期负例，
仅记录一次认证失败。未执行扩展构建和测试配方，不代表系统安装、真实中转或在途请求抢占验收。

## 人工接管复验

2026-12-22：在 `3ef617b` 加人工接管补丁的工作树执行以下离线矩阵，18 个目标 968 项通过，
0 失败、0 忽略。相同目标的严格 Clippy 检查通过。

~~~bash
cargo test --offline --locked -j 2 --lib --bin steerbox --test loop_controller --test state_store \
  --test recovery_input --test recovery_report_cli --test provider_markdown_runner --test interrupt_capability_test \
  --test execution_query --test recovery_inspector --test user_command_inbox --test provider_readonly_cli \
  --test provider_inflight_cancel --test provider_foreground_runner --test working_memory --test runtime_cli \
  --test progress_lifecycle --test source_patch_apply_cli --quiet
~~~

验证运行中和暂停中接管、同批及后续恢复被拒绝、取消仍可生效、历史拒绝记录兼容。
受控 Markdown 的合成响应在编辑前接管时只结算一次，工作区状态不确定时不报告接管成功。
通过 CLI 快捷命令提交并以 JSON 重提同一意图；冷启动报告在有无 State 文件时都识别接管，
不授权执行。未验证在途外部请求抢占、交还控制权、后台调度或真实中转。

## 中断和拒绝引用复验

2026-12-22：在 `5372e05` 加拒绝引用补丁的工作树复验。控制器核对策略、目标漂移、
路由审批和升档阻断的事件序号；快照恢复不引用 Allow。策略拒绝后写回执、质量或步骤事件
失败，以及升档安全阻断后关闭失败，保留原始错误和次生错误，复合错误不打印序号。
Markdown CLI 对错序号、错误类别、调用、Attempt、步骤、聚合身份、缺质量或 Loop 失败事件、
未封口账本及投影失败均省略引用。三协议回环的原文摘要错配各仅发送一次，不纠稿、不写文件。
控制器引用来自追加回执，CLI 响应拒绝另核对模型账本，详见[输出合同](CLI_OUTPUT_FORMAT.md)。

20 个目标单线程复验通过 1,168 项。扩大并发复验曾遇到审批测试失败，以及工具账本写后
取锁 `WouldBlock` 和源码发布测试停止；单独复验通过不能证明并发问题消失。
下列默认并发矩阵随后完整复跑通过 1,240 项，0 失败、0 忽略；同目标严格 Clippy 通过。

~~~bash
cargo test --locked --offline -j 2 --lib --bin steerbox --test loop_controller --test loop_strategy_controls \
  --test loop_approval --test loop_model_routing --test model_call_controller_audit --test provider_markdown_runner \
  --test provider_foreground_upgrade --test provider_markdown_cli --test provider_readonly_cli --test readonly_provider_loop \
  --test source_patch_apply_cli --test recovery_input --test recovery_report_cli --test interrupt_capability_test \
  --test permission_ux_test --test execution_query --test progress_lifecycle --test runtime_cli \
  --test model_call_store --test controller_snapshot_integration --quiet --no-fail-fast
~~~

2026-12-21：在 `9ebeb29` 加本次中断补丁的工作树执行以下两个离线矩阵，
分别通过 936 和 109 项，无失败、无忽略。

```bash
cargo test --locked --offline -j 2 --lib --bin steerbox --test controller_snapshot_integration \
  --test recovery_input --test loop_controller --test provider_markdown_runner --test recovery_report_cli \
  --test loop_model_routing --test readonly_provider_loop --test model_call_controller_audit --quiet
cargo test --locked --offline -j 2 --test provider_foreground_upgrade --test progress_lifecycle \
  --test recovery_rebuild_cli --test runtime_cli --test provider_markdown_cli --quiet
```

- V11：暂停和取消分别核对请求、转换、应用、回执。首笔目录同步失败后不重放；
  写入冲突、快照恢复后审计故障进入人工等待。中断请求 ID 冲突且后续日志可写时，
  保留原失败与审计错误，模型用量结算一次。新链缺失、错序或错配不授权续跑。
- V26：低风险只读、路由及显式单级升档无多余人工事件，高风险和受限路由各询问一次且不发送。
  只读响应拒绝的序号须匹配当前运行和失败账本；证据错配或投影失败不提供序号。
  合成标记检查不等同真实中转或全链路凭据验收。

## 2026-12-21 默认安装复验

在 `e3de490` 执行 `bash scripts/verify_local_install.sh --committed`，退出 0，
`local_install=passed`。临时安装版通过初始化、合成凭据检查、中转 profile 导入与重复导入、
预检及本地 HTTP 回环验证。OpenAI 兼容 Chat、Responses 和 Anthropic Messages 均覆盖
Markdown 追加成功及断链失败不重试；凭据禁用时记录一次失败且工作区不变。
未运行扩展授权配方；不代表真实中转验收或系统级安装。

## CLI 进度布局验收

2026-12-21：合成只读循环的 [PTY 与管道证据](CLI_OUTPUT_FORMAT.md) 及定向回归 165 项通过。

```bash
cargo test --locked --offline -j 2 --test cli_stdout_contract --test cli_output_format \
  --test stream_reporter --test progress_lifecycle --test runtime_cli --test provider_markdown_cli \
  --test provider_foreground_runner --test readonly_provider_loop --test ui_responsiveness_test
```

已验证五类主体七种状态的逐事件刷新、结构化流身份与显示脱敏隔离。
2026-12-21 新增独立 Action 进度；离线复验：

```bash
cargo test --locked --offline -j 2 --test progress_lifecycle --test model_call_controller_audit --test provider_markdown_runner
```

上述三个目标在扩展矩阵中分别通过 9、125、50 项。只读和受控 Markdown 动作在开始事件落盘后、
工具调用前报告；首个工具前暂停或取消计 0 次，工具完成后验证前暂停计 1 次。
检查成功、断链、策略拒绝、暂停、取消、写入后中断和刷新故障；完成通知失败不把已通过的验证改为失败。
进度输出脱敏不代表所有持久化和网络边界均已通过凭据验收。

2026-12-21：`cargo test --locked --offline -j 2 --bin steerbox provider_markdown_cli::tests::http_tests --quiet -- --test-threads=1`
通过 67 项。其中三协议回环的成功写入、请求期间暂停、不完整动作拒绝三个场景，
核对唯一认证头、原始和解码后的请求正文、各自必需的非空产物、临时项目文件原始字节及 JSON/JSONL 解码结果。
成功分支另查公开摘要。仅用合成认证标记，未向真实中转发请求，不能证明中转后端行为。

同日接入耗时和步数预算后，`progress_lifecycle` 10 项通过。两个独立合成项目执行
`init` 和 `loop readonly`，真实 PTY 40 列仅显示四条核心进度，160 列依次观察到
`elapsed_ms=0/2/4/9`（四次采样，不作为时延门槛），步数从 `0/1` 变为 `1/1`。
两者同样输出完整成功结果并退出 0。管道兼容性见 `cli_stdout_contract`。

## 离线质量矩阵

2026-12-21 在工作区运行：

```bash
cargo test --locked --offline -j 2 --test provider_fallback_run --test provider_foreground_upgrade --test model_call_controller_audit
```

三组共 153 项通过。使用合成 transport，验收分支如下：

| 分支 | 可复核证据 |
| --- | --- |
| Verified | `resolved_action_executes_verification_and_persists_final_audit_fields` 实际执行工具和验证器 |
| NeedsUpgrade | `opt_in_foreground_upgrades_once_and_preserves_wire_audit_and_projection` 单级升档并保留父调用 |
| Retryable | `primary_timeout_is_retryable_before_the_authorized_fallback` 超时评估先于切换，只发送指定备用，子响应仅为 acceptable |
| Blocked | `security_or_missing_host_evidence_does_not_upgrade` 安全阻断优先于质量升级 |
| Failed | `resolved_routed_decision_rejection_keeps_failure_audit_without_fallback_or_upgrade` 合同拒绝不切换 |
| 预算耗尽 | `resolved_effect_upgrade_exhausted_budgets_stop_before_second_resolution` 及前台 token 额度回归 |

同日另对提交 `51c0cb6` 执行 `bash scripts/verify_local_install.sh --committed`，
退出 0，`local_install=passed`。安装版初始化、合成中转配置导入及三协议回环追加成功、
断链失败用例均通过。未启用扩展构建测试授权，未调用真实中转，不覆盖此后工作区改动。

## 发布前原版复现

2026-12-21 专项复验：

```bash
cargo test --locked --offline -j 2 --lib --bin steerbox empty_sum -- --test-threads=1
cargo test --locked --offline -j 2 --quiet --no-fail-fast --test empty_sum_reproduce_cli \
  --test source_patch_apply_cli --test approval_contract --test recovery_input -- --test-threads=1
```

库和 CLI 单测 47 + 3 通过。集成测试分别 9、76、26、40 通过，1 项显式授权用例忽略。
覆盖发布后恢复字节、跨工作区、锁忙、审批历史缺损、硬链接与符号链接，以及
测试回执内容写完但写入、文件同步或目录同步报错时的待确认保护。

下列 Linux 原版端到端测试仅在单独批准后执行。本次在 `d93ec29` 上一次通过，
1 passed、0 failed、9 filtered out，耗时 12.98 秒。未重试，未调用模型，不计为安装态验收。
安装版复验须显式设置
`STEERBOX_TEST_INSTALLED_BIN` 为可信安装程序的绝对路径，否则只验证当前构建。

```bash
cargo test --locked --offline -j 2 --test empty_sum_reproduce_cli \
  execution::original_empty_sum_failure_is_reproduced_once_without_publication \
  -- --exact --ignored --test-threads=1
```

实测：[端到端断言](../tests/empty_sum_reproduce/execution.rs)确认两笔审批分别消费一次，
检查器退出 101，空输入探针退出 42，其余四项正常，
测试命令退出 1 且有完整回执。回查退出 0、`defect_reproduced=true`、`status=incomplete`；
重放、探针或意图错配均拒绝。未取得前述证据不得以非零退出、发布后对照或合成记录替代。

## 2026-12-21 Markdown 写前纠稿与写后跨运行修正

按下节相同的 26 目标命令复验。写前纠稿阶段（`341f1cd`）1,061 项通过；
加入写后修正后 1,070 项通过，零失败、零忽略，严格 Clippy、格式和差异检查通过。
以下专项是重叠子集，不与扩展回归累加：

```bash
cargo test --locked --offline -j 2 --quiet --no-fail-fast --lib --bin steerbox \
  --test task_run_state --test recovery_input --test execution_query -- repair --test-threads=1
```

专项 59 项通过。写前纠稿另覆盖同模型与跨模型、两稿拒绝、换模后暂停或取消、
八处落盘后序号溢出，以及拒稿扣账异常时独立回执仍保留拒稿类别。
写后修正核对父 5、子新增 5、累计 10；收紧上限至 7 时首笔仍保留，末次响应允许超出余额。
修正进程中断不释放领取；少结算、输入输出分项错配、步骤失败或子任务未收尾不能认证产物。
`repair_across_processes` 增补写工具完成、验证尚未开始时子进程退出（44）的场景。
即使 README 已是目标字节，查询仍为 `partial`、产物证据不足。重建保留一次模型与一次写工具扣账，
已知用量仅继承父任务 5，子调用缺回执、未结算。夹具恢复父文件后换身份申请仍零发送，
除状态投影外，历史和工作区不变。
修复前，缺少子生命周期的旧修正日志即使无父历史、领取身份或用量错误也可能认证成功；
修复后错误样本均为 `partial`，完整旧样本仍可认证。恢复反例同时核对父身份和用量分项，
正常证据仍需审计对账，错配报状态不一致。仅为本机合成、回环和进程中断证据，
不证明真实供应商账单、宿主断电耐久性或自动恢复授权。

## 2026-12-21 Markdown 写入与反馈的任务历史

```bash
cargo test --locked --offline -j 2 --quiet --no-fail-fast --lib --bin steerbox \
  --test provider_observation_cli --test provider_response_recovery --test provider_run_identity \
  --test provider_foreground_runner --test provider_interruption --test provider_inflight_cancel \
  --test provider_fallback_run --test provider_markdown_runner --test model_call_store \
  --test model_call_store_paths --test task_run_state --test recovery_input \
  --test model_call_controller_audit --test readonly_provider_loop --test provider_fallback_cli \
  --test provider_readonly_cli --test readonly_preflight_cli --test source_proposal_runner \
  --test source_proposal_cli --test source_proposal_preflight_cli --test source_proposal_set_cli \
  --test provider_markdown_cli --test responses_protocol --test execution_query -- --test-threads=1
cargo clippy --locked --offline -j 2 --all-targets --all-features -- -D warnings
cargo fmt --all -- --check
git diff --check
```

26 个目标 1,054 项通过，零失败、零忽略；严格 Clippy、格式与差异检查通过。
三种本地 HTTP 回环协议核对反馈两次调用、暂停、取消及首笔 5 Token 用尽后不再发送。
进度回调在失败收尾前插入暂停、取消，修复前各漏一笔结算，修复后各结算一次。
模型、写入、验证扣账及结算、尝试结束五处用落盘后序号溢出模拟中断，不重复副作用。
另测断链扣账溢出及模型、步骤进度上报失败，均保留原始验证错误和后续故障。
比对尝试身份、路由、提示包、逐笔用量与工具扣账；相同总量但输入输出错配也拒绝认证。
启动计数不能替代验证失败扣账；扣账早于恢复指令或晚于动作失败回执均拒绝修正。
另将成功历史分别截到 Loop 完成、末笔结算和尝试结束：修复前均错误认证产物，
修复后均为 `partial`。失败父任务未闭合或账目错配时不发送修正请求、不占用修正名额。
上述为合成故障和本地回环，不证明宿主断电耐久性、跨进程恢复授权或真实中转验收。

## 2026-12-21 Markdown 步骤重名

```bash
cargo test --offline --locked -j 2 --quiet --no-fail-fast --bin steerbox \
  --test provider_run_identity --test provider_markdown_runner --test provider_markdown_cli \
  --test provider_inflight_cancel --test provider_interruption --test responses_protocol \
  -- --test-threads=1
```

7 个目标 250 项通过，零失败、零忽略。修复前 `step-1` 和启用反馈的 `step-2`
均复现 `DuplicateId`，后者已发送一次合成请求。修复后断言两者在发送前拒绝，
工作区和业务日志不变。单步允许 `step-2`；同模型纠稿、备用模型纠稿和路由检查
以 `step-3` 为允许对照。CLI 另核对备用模型预检和执行拒绝后目录清单及字节不变。

## 2026-12-21 受限只读循环的任务历史

```bash
cargo test --locked --offline -j 2 --quiet --no-fail-fast --lib --bin steerbox \
  --test provider_observation_cli --test provider_response_recovery --test provider_run_identity \
  --test provider_foreground_runner --test provider_interruption --test provider_inflight_cancel \
  --test provider_fallback_run --test provider_markdown_runner --test model_call_store \
  --test model_call_store_paths --test task_run_state --test recovery_input \
  --test model_call_controller_audit --test readonly_provider_loop --test provider_fallback_cli \
  --test provider_readonly_cli --test readonly_preflight_cli --test source_proposal_runner \
  --test source_proposal_cli --test source_proposal_preflight_cli --test source_proposal_set_cli \
  -- --test-threads=1
cargo test --locked --offline -j 2 --test responses_protocol --test source_patch_apply_cli \
  --test empty_sum_model_source_cli -- responses_readonly_runner proposal model_publication \
  model_fixed_and_comment_publications_bind_preflight_without_execution --test-threads=1
```

第一组 23 个目标 933 项通过，零失败、零忽略。第二组按名称选中的 15 项通过。
双协议合成响应核对 CLI 重开投影和事件重建一致；先验证再完成时，两次模型、两次工具、
一次尝试，启用计量时共 10 Token。下一轮发送前暂停仅新增证据，不重复结算。
动作前和验证前取消分别计 0、1 次工具。两次模型扣账、两次工具扣账、首次结算和
首次证据共六处模拟日志写后序号溢出，核对发送数和中断前缀；两处工具扣账另叠加
模型回执失败，须保留双错且不补写终态。不是实际掉电、真实中转或授权续跑测试。

## 2026-12-21 纯观察备用模型链

```bash
cargo test --locked --offline -j 2 --test provider_fallback_run --test provider_fallback_cli \
  --test provider_run_identity --test provider_response_recovery --test provider_foreground_runner
cargo test --locked --offline -j 2 --bin steerbox fallback_http
```

检查候选调用 ID 在成功与失败账本中的冲突、未选候选放行、两级切换直接父链、
证据归属、失败费用对账、未知用量阻断、暂停和取消、CLI 本机 HTTP 回环重开投影。
对两次切换分别在父证据、父结束、子启动和切换事件落盘后注入序号溢出，
验证事件前缀、任务版本和实际发送次数。父证据失败返回复合错误；父结束或子启动
失败直接返回审计错误，原调用失败另查失败账本。非真实掉电、非付费请求。

扩大回归复用下文“显式一次恢复的任务历史”的命令，在 `-- --test-threads=1`
之前追加 `--test provider_fallback_cli`。17 个目标 871 项通过，零失败、零忽略，
与上述专项重叠，不累加。全目标全特性严格 Clippy、格式及 diff 检查通过。

## 2026-12-21 ModelCallStore 尾行保护

```bash
cargo test --offline --locked -j 2 --lib --test model_call_store --test model_call_store_paths \
  --test provider_run_identity --test provider_response_recovery --test recovery_inspector_audits \
  --quiet --no-fail-fast -- --test-threads=1
cargo test --offline --locked -j 2 --lib --quiet
```

单线程 430 项、默认并发库测试 334 项分别通过，零失败、零忽略，不累加。成功和失败文件
覆盖缺 LF 的完整 JSON、未封口空白尾行、物理行号、原始字节与同记录同步确认、CRLF 正例。
普通和显式一次恢复在旧身份不同且任一账本未封口时均无启动事件、无发送。

## 2026-12-21 显式一次恢复的任务历史

以下 16 个目标单线程 856 项通过，无失败、无忽略。与先前不同范围的专项不累加。

```bash
cargo test --locked --offline -j 2 --quiet --no-fail-fast --lib --bin steerbox \
  --test provider_observation_cli --test provider_response_recovery --test provider_run_identity \
  --test provider_foreground_runner --test provider_interruption --test provider_inflight_cancel \
  --test provider_fallback_run --test provider_markdown_runner --test model_call_store \
  --test model_call_store_paths --test task_run_state --test recovery_input \
  --test model_call_controller_audit --test readonly_provider_loop -- --test-threads=1
```

三协议合成请求覆盖首次成功、失败转成功、双失败、未完成决策、暂停/取消和未知用量。
检查子尝试的父链、独立路由与提示包、两笔结算及 CLI 重开投影。第二笔调用 ID
冲突时无发送、无启动历史。用序号溢出模拟事件落盘后返回错误，分别中断在父结算、
父证据、父结束、子启动，逐个检查可重放的前缀和实际发送次数。不是断电实测、
自动续跑或付费模型验收。

## 2026-12-21 单次 Provider 观察与重放

以下 16 个目标单线程 921 项通过，无失败、无忽略；与历史专项重叠，不累加。

```bash
cargo test --locked --offline -j 2 --quiet --no-fail-fast --lib --bin steerbox \
  --test task_run_state --test state_store --test state_store_io --test task_attempt_lineage \
  --test recovery_input --test recovery_inspect_cli --test recovery_report_cli --test recovery_rebuild_cli \
  --test provider_foreground_runner --test provider_run_identity --test loop_controller \
  --test execution_query --test readonly_provider_loop --test model_call_controller_audit -- --test-threads=1
```

进程内 CLI 用合成凭据向 127.0.0.1 分别发出一次 Chat、Responses、Messages 请求；
核对响应前 Running 投影、成功的 13 条事件、分页、模型账本与重开 State。
注入式测试另覆盖初始及调用期间的暂停/取消、非完成决策、审计阻断、普通与复合错误收尾。
修正测试中多余的 clone 后，三项回环用例复跑通过，全目标严格 Clippy 和格式检查通过。
此前并发库测试中 `real_lock_is_held_through_new_and_retry_barriers_and_released_after_errors`
在操作前报 `WouldBlock`，单独及上述单线程复跑通过，原因未确认。不是全量并发稳定性、
实际断电恢复或真实供应商验收。

## 2026-12-21 本地单步观察生产与恢复对账

默认仓库构建目录，以下 16 个测试目标共 682 通过、零失败、零忽略。
全目标严格 Clippy、格式和 diff 检查通过。与下方历史专项有交集，不累加。

```bash
cargo test --locked --offline -j 2 --lib \
  --test task_run_state --test state_store --test state_store_io --test task_attempt_lineage \
  --test board_projection --test recovery_input --test recovery_rebuild_cli \
  --test recovery_inspect_cli --test recovery_report_cli --test loop_step_projection \
  --test runtime_cli --test loop_controller --test local_run_identity \
  --test execution_query --test readonly_provider_loop
```

真实 CLI 子进程核对 10 条事件顺序和末页、重开 State 与重放一致、检查点同名冲突、
重复身份不写日志也不修复 State、初始进度失败时零步收尾。控制器测试核对检查点前
9 个历史前缀、成功与失败的私有输入对账、进度及收尾审计双故障。
降权测试在默认 target 曾因内层 CLI 启动报权限错误；现以临时副本执行，不跳过
UID/GID、拒写及目录快照断言。以上不是实际断电、自动续跑或收费中转验收。

## 2026-12-21 生命周期事件重放

以下 11 组离线专项共 180 通过，无失败、无忽略。目标目录位于降权测试进程可遍历的
`/tmp` 下；仓库默认目标目录的只读降权探针曾在启动子进程时返回 PermissionDenied。

```bash
cargo test --offline --locked -j 2 --target-dir /tmp/steerbox-phase1-replay-20261221 \
  --test task_run_state --test state_store --test state_store_io --test task_attempt_lineage \
  --test board_projection --test recovery_input --test recovery_rebuild_cli \
  --test recovery_inspect_cli --test recovery_report_cli --test loop_step_projection --test runtime_cli
```

覆盖合成 EventLog 重开、失败后重试、预算耗尽与错配拒绝、旧 State 显式空 goals 兼容、
仅有 TaskRun 的历史前缀重建、篡改拒绝以及已完成 Loop 不掩盖未结束 TaskRun。
全目标严格 Clippy 与格式检查通过。不是系统掉电、真实请求或自动恢复执行的验收。

## 2026-12-21 安装回查与失败保真

`b41c867`、`1e8a2fc`、`c55db76` 分别交付 P13 嵌套 span 高亮边界、Markdown 失败验证的复合收尾错误、
和安装版 Goal/State/Trace/RunSummary 一致性回查。证据：`cargo test --offline --locked -j 2
--target-dir /tmp/steerbox-phase1-20261218 --lib loop_controller::empty_sum::compiler::tests`
15/15；`... --test runtime_cli -- --test-threads=1` 29/29；
`... --test empty_sum_model_source_cli -- --test-threads=1` 20 passed、0 failed、1 ignored；
`cargo clippy --offline --locked --all-targets --all-features -j 2 --target-dir
/tmp/steerbox-phase1-20261218 -- -D warnings`、fmt 与 diff 检查通过。普通
`bash scripts/verify_local_install.sh` 输出 `local_install=passed`。基于提交
`c55db7663f3db9f1721ef5f3c8c2a31eb62b0e83` 的 `bash scripts/verify_local_install.sh --committed`
同样退出 0、输出 `local_install=passed`。安装版回查覆盖草案修正 6 次、在途取消 3 次、
写后验证失败 3 次、追加成功 3 次和追加后缺链接 3 次，均使用合成回环服务。
本地 CLI 另注入 State 和 RunSummary 目标路径为目录，验证缺链接与收尾错误共同可见、
无成功终态、无重复变更事件及副作用记录。Trace 写入失败与日志追加失败未单独注入验证。

整组 P13 两次此前失败各在单独复跑及其后的整组复验中通过，不能据此推断不稳定性根因已解决。
普通安装不执行收费模型，也不运行 ignored 双版本校准。上述是离线安装/合成任务证据，
不满足 P1-P4 所要求的当前真实中转受控任务验收。

## 2026-12-18 V1 GoalContract 运行时持久化

本地 `dev markdown` 入口以 `goal_created` 先于 `loop_started` 记录完整 Goal，
包括 objective、scope、out_of_scope、success_criteria 和 verification_plan；
StateStore 从事件重建完整 GoalContract 并持久化，TraceStore 保存关联 goal/loop 的
人类可读摘要，RunSummary 引用两条 trace。成功与功能验证失败的子进程回归均重开
State/EventLog/Trace；检查点写前失败后 Goal 仍可从事件重建并在投影可用时重新打开。
StateStore 专项 9/9，`runtime_cli dev_markdown` 8/8，`recovery_rebuild_cli` 14/14
通过。覆盖必需字段缺失/空白、同 ID 内容冲突、相同 Goal 跨 Loop 复用、不同合同在写入前拒绝、
Goal-only 状态前缀恢复、含非空 Loop/Step 的旧 State JSON（无 `goals` 字段）严格前缀恢复，
以及 `human_steering_mode` 与实际执行模式一致。`provider_foreground_upgrade` 专项 24/24 通过，
覆盖自动质量升级被拒绝时的事件序列与最终状态。

本验证只覆盖本地 Markdown 入口；不证明所有 provider/CLI 入口统一 Goal 生命周期、
Goal 修订/恢复，或跨存储事务。全局 current-state update 与进程崩溃恢复仍待验收。

## 2026-12-18 P13 候选编译诊断边界增量

候选 rustc 失败时仅在完整受限 JSON 流匹配固定 schema、allowlist 错误码及源码 span 后，
投影错误码和行列；span 字节范围与已验证候选源码绑定。只读 inspection 用发布核验
返回的源码字节重建投影。普通 SHA-256 只是自摘要，不能认证诊断来自 rustc，也不授权修复。
15 项 compiler 单元测试、目标 CLI 用例
`fixed_type_error_projects_and_revalidates_candidate_diagnostics`、全目标严格 Clippy、
fmt 与 diff 检查通过；使用含 128 KiB 填充内容的候选源码进行真实编译及诊断投影测试。

整组 `empty_sum_model_source_cli` 曾为 20 passed、0 failed、1 ignored；
显式 `-- --test-threads=1` 复验为 19 passed、1 failed、1 ignored，
`model_fixed_and_comment_run_isolated_build_and_test_once` 在 `inspect` 退出 1。
补充嵌套高亮字符范围检查后，第二次单线程复验同为 19 通过、1 失败、1 ignored，
这次 `candidate::syntax_error_consumes_build_once_without_probe_artifact_or_test_approval`
报告 `fixed verification evidence unavailable`。2026-12-21 两项各自精确复跑均为 1/1，
再跑整组单线程为 20 通过、1 ignored；未运行额外安装校准，不能据此关闭稳定性问题。
该失败和此前 `test_decide`、`test_preflight` 失败根因待查。ignored 双版本安装校准另一次尝试因未设置
`STEERBOX_TEST_INSTALLED_BIN` 在前置断言退出，校准用例主体未执行。
该增量不授权反馈模型调用或源码修改，不完成持久 TaskRun/Attempt/预算绑定，也不关闭
P13 正式闭环或 P1-P4 联合验收。

## 2026-12-18 ApprovalStore A1 路径和进程复验

```sh
cargo test --offline --locked -j 2 --target-dir /tmp/steerbox-phase1-20261218 --test approval_store_paths --test approval_store_process
```

路径 6 项、进程 4 项通过（各含一个子进程测试入口）。验证父目录链接及回退、
数据硬链接、数据和锁的符号链接与 FIFO 拒绝，以及锁忙、竞争消费、重载。
FIFO 父进程检查退出状态和子进程完成标记，10 秒超时即判失败。
只读 inspect 不依赖锁，锁文件异常时仍可读取合法历史；持锁操作必须拒绝。
真实降权权限未测。11 月记录保留当时的审批和验证边界。

## 2026-12-18 安装版 Markdown 追加回环补充

执行 `bash scripts/verify_local_install.sh`，工作树模式隔离安装并运行本机合成回环服务，
退出码为 0，输出 `local_install=passed`。新增两个精确测试各匹配 1 项，分别覆盖三协议
追加成功和写后缺链接失败；每协议各 1 次请求，安装后二进制独立查询，核对执行摘要、
事件序号、调用账本及 artifact/失败证据。只读查询前后比较账本和项目工作区快照。
之后以既有安装版再运行这两个精确测试，2/2 通过。未使用凭据、未连接真实供应商。
随后在提交 `504996bf6d303e855d9939d4b55ad6de68f693ca` 上执行
`bash scripts/verify_local_install.sh --committed`，退出码同为 0，最终输出
`local_install=passed`，新增两场景均各核验三协议。

## 2026-12-18 已接受项目记忆激活

`91456b9` 在离线锁定依赖条件下验证：

```bash
cargo test --locked --offline -j 2 --lib --test memory_store --test memory --test memory_record_contracts --test working_memory --test event_log_paths --test event_log_recovery --test tool_policy --test loop_controller -- --test-threads=2 --quiet
cargo clippy --locked --offline -j 2 --all-targets -- -D warnings
cargo fmt --all -- --check
git diff --check
```

库 310 项，8 个集成目标 191 项，共 501 项通过；Clippy、格式和差异检查通过。
验证了删除来源后重审、未封口候选、已确认日志截断、持锁时坏尾行、跨运行序号、
同项目撤销与外项目隔离、过期边界、工具变化、三库替换及审批非法转换。
非全仓测试；未验收模型消费、实际效果或整机掉电恢复。

## 2026-12-18 安装版 Markdown 终态回查

`bash scripts/verify_local_install.sh --committed` 从 `1ee2210` 归档安装程序、模板并运行同版测试。
三组精确过滤均各运行一项测试。草稿纠错成功 6 次、在途取消 3 次、写后验证失败 3 次，
输出 `local_install=passed`，退出 0。测试进程驱动合成回环 HTTP，安装版独立回查：

- 逐条对照原始事件序号、ID 和类型，校对调用记录、终态、工具、检查点及副作用引用。
- 取消已应用且无写入；失败只写一次，验证失败与动作失败各一条，诊断报告两条缺失链接，
  `verify-markdown` 输出 `verified=false` 并退出 2。成功路径核对产物回链及合成价格下的调用用量。

这证明安装版查询能解释上述本机运行，不代表安装版向真实供应商成功发起开发任务。

## 2026-12-17 安装版工具发现

用本轮工作区的 `bash scripts/verify_local_install.sh --committed` 验证提交 `21c81e9` 的二进制和模板。
脚本在初始化前检查 `tool search rg_fixed` 的无副作用标记与 `tool search edit_markdown`
的写入标记，确认 `tool recipe shell-safe-quoting` 返回 v1 指南且不授权执行，搜索 shell 无匹配。
新增断言均通过，脚本最终输出 `local_install=passed`，退出 0。安装脚本本身未包含在该次归档变更中。
四种控制模式的 PolicyGate 拒绝另由 `tests/tool_policy.rs` 覆盖。

## 2026-12-17 Reflection 摘要只读查询

```sh
cargo test --locked --offline --target-dir /tmp/steerbox-phase1-20261217 -j 2 --test reflection_summary -- --test-threads=1
cargo test --locked --offline --target-dir /tmp/steerbox-phase1-20261217 -j 2 --test reflection_query_paths -- --test-threads=1
cargo test --locked --offline --target-dir /tmp/steerbox-phase1-20261217 -j 2 --lib recovery_inspector::tests
cargo clippy --locked --offline --target-dir /tmp/steerbox-phase1-20261217 -j 2 --all-targets -- -D warnings
cargo fmt --all -- --check
git diff --check
git diff --cached --check
```

摘要专项 21 项、路径专项 11 项、共享读取器专项 3 项通过，全目标严格 Clippy、fmt 与 diff 检查通过。
本单元未重跑全量测试。CLI 仅从完整、受限 EventLog 生成固定 metadata 摘要；缺失或不完整历史报固定错误，
不创建日志，不回显失败正文或路径。有效空历史/未知目标与已知但未失败目标分别返回
`execution_not_found` 和 `no_failure_summary`。摘要仍由调用者手动查询，自动生成、持久化和完整 Attempt lineage 未验收。

## 2026-12-17 源码发布状态投影

```sh
cargo test --locked --offline --target-dir /tmp/steerbox-phase1-20261217 -j 2 --test source_patch_apply_cli -- --test-threads=1
rustfmt --edition 2021 --check src/loop_controller/source_patch.rs tests/source_patch_apply_cli.rs
git diff --check
```

串行专项测试 68 项通过。新增回归确认普通发布投影失败仍返回真实发布回执、一次性审批已消费且重复调用不会二次写入；
取消停止与投影失败同时发生时，退出保持失败、诊断包含投影失败并保留取消事件，工作区字节未改变。
第一次并行运行曾有两项既有固定构建审批用例因 `fixed source verification preflight refused` 波动失败，
串行重跑全部通过；未确认该波动根因。全仓 `cargo fmt --all -- --check` 受未跟踪用户文件
`src/reflection_summary.rs` 的既存格式差异影响，因此仅对本次两个源码文件执行 rustfmt 检查，没有格式化该草稿。
本记录不代表完整 Phase 1 或统一投影验收通过。

## 本地循环进度输出故障复验

```sh
cargo test --locked --offline --test runtime_cli local_loop_progress_failure_projects_the_recorded_terminal_state
```

Linux 用例把 `loop readonly` 和 `loop fixture` 的进度输出接到 `/dev/full`。
两种入口均应退出 1 并记录 `loop_failed`。投影正常时，重新打开状态文件应与事件重建结果一致。
以目录占用状态文件路径时，CLI 应同时报告执行和投影失败，并保留事件日志。

## 本地 Markdown 检查点故障复验

```sh
cargo test --locked --offline --test runtime_cli --test local_run_identity --test recovery_rebuild_cli
```

以目录占用 `dev markdown` 的检查点路径，确认退出 1、README 字节保持原样、日志只记录已实际发生的生命周期。
状态投影应与日志重建一致，运行和步骤均为 `Running`，表示尚无终态。再占用状态文件路径，确认 CLI
先报告检查点失败，再提示投影发布失败。以目录占用副作用账本路径时，检查已发布的 README 字节保留、
日志仍止于检查点事件、状态与事件重建一致，且没有成功输出或运行摘要。既有回归还核对成功、断链、原文不符和写锁争用。

## 2026-12-17 提交版隔离安装复验

执行 `bash scripts/verify_local_install.sh --committed`，脚本将提交 `5be18914749aa301059b51e4a89b4ef10f904648`
导出至 `/tmp` 后离线构建隔离安装版。退出码 0，最终输出 `local_install=passed`；覆盖项目 init/setup 防覆盖、
profile 导入与重复导入、synthetic credential ready/missing 离线检查、provider 预检、发送前 cancel 零调用、
bounded Markdown、源码提案和已授权草稿测试。该结果不调用真实 provider，不是 P1–P4 联合验收通过证据。
同一轮随后运行 `cargo run --locked --offline --quiet -- config check-credential
/temp/steerbox/llm-check-20261123/config.json deepseek-v4.1-flash-1017`，退出码 1，
输出 `{"credential":"missing","network_used":false}`。未显示配置正文或凭据，且无网络调用；
因此未发起收费 provider 请求。

## 2026-12-16 离线凭据诊断

`config check-credential <config.json> <model_id>` 使用合成凭据分别检查 ready、missing、rejected 和 unavailable，
并确认只有 ready 以 0 退出。子进程集成测试确认固定单行 JSON、失败无 stderr、不会连接本机监听端口、
不会改动配置或运行目录；无效配置也返回不泄密的 unavailable。安装脚本在隔离环境检查缺失及合成凭据可解析，
并确认运行目录不变。该检查不访问中转站，不验证远端认证或真实调用；provider CLI 的 env 凭据解析仍需显式授权参数。

## 2026-12-16 真实中转认证失败记录

对合成 `/tmp/steerbox-live-acceptance-20261216/README.md` 的单文件追加执行，离线
`preflight-markdown` 通过；正式 `provider-markdown --append-only once` 仅发起一次。
`task-live-20261216-01` 记录 `model_call_started` 后为 `model_call_failed`，分类
`authentication`，无重试、切换、反馈或修正。该分类不能区分本地凭据解析失败与上游认证拒绝，
也不能证明请求是否到达上游。对账结果为一笔未定价调用，token、缓存及金额均未知；实际账单待查。
执行后 README 摘要与预置合成内容一致，未发生工具或文件写入。此次为失败证据，不满足真实模型成功任务验收。

## 非正常退出后的只读核对

```sh
cargo test --offline --locked --jobs 2 --test recovery_report_cli -- --test-threads=1
cargo test --offline --locked --jobs 2 --test agent_watch_store -- --test-threads=1
cargo test --offline --locked --jobs 2 --lib --bin steerbox --test recovery_input --test recovery_tool_calls --test recovery_rebuild_cli --test event_log_recovery
```

在 Unix 合成目录中，子进程确认模型开始事件和待处理暂停后由 SIGKILL 终止，不保存状态；
两个新 CLI 进程均须报告未知存活、未结算调用及待处理暂停，且运行目录内容与元数据不变（不比较访问时间）。
验证主日志缺失时仍可观察已消费审批和委托，拒绝把坏尾、命令冲突、链接日志、
缺失或跨循环错配的编辑副作用判为正常。无真实模型请求。另需在获准的可丢弃虚拟机上演练断电，
以故障域外保存的确认序列核查真实丢失和重复，进程强杀不能替代该验收。
子代理委托回归还需覆盖 result_ready、received、accepted 的子进程强杀与重复只读报告；
`steerbox agent inbox <config.json>` 只列出未验收交付，暂停、审批等待、取消和副作用未知标志须保留，
缺失或损坏快照不得被呈现为空收件箱。它不授权续跑或重派。

## 源码只读边界

```sh
cargo test --offline --locked --jobs 2 --test readonly_preflight_cli --test readonly_provider_loop
cargo test --offline --locked --jobs 2 --test source_patch_apply_cli
cargo test --offline --locked --jobs 2 --bin steerbox provider_readonly_cli
```

预检应保持历史和工作区不变，拒绝错误的供应商、路径或版本，普通 `provider-readonly` 不得发送源码。
注入合成传输检查只有选定文件的正文进入后续请求。末次模型或步骤进度回调改变授权文件时，
检查唯一失败终态、重建结果和两次调用用量，不得追加请求。

带版本的源码读取要求二次校验使用同一相对路径和摘要，重新检查单链接、权限、长度和内容。
在验证工具开始时临时增加硬链接或修改字节，工具返回时恢复原状。两种情况都须由验证工具本身报告失败，
保留首次模型调用用量和两次工具调用记录，禁止继续发送源码。普通无版本读取与 Markdown 校验单独回归。

源码提案模式中的 `rg_fixed` 仅允许一个调用者预先授权且摘要匹配的源码文件；搜索在校验后的文件字节上
执行固定字符串匹配，输出限 12 个命中和每条 512 字节片段，查询限 256 UTF-8 字节。
搜索使用同路径、同摘要的 `file_write_verification`，但搜索本身不满足提案所需的最近一次源码读取；
模型必须随后读取并验证同一文件。合成回归覆盖双协议成功链、未授权路径/错误摘要/非法查询拒绝、
搜索后未读或读取其它文件时禁止提案、Unicode 截断和摘要漂移。它只证明本地授权与执行边界，
不证明递归仓库搜索、真实模型自主定位或源码功能修复。

源码提案 CLI 处理函数的三协议搜索至提案顺序、私有交付和工作区不变性由下列合成回归覆盖：

```sh
cargo test --offline --locked --bin steerbox real_http_source_proposal_cli_searches_then_reads_before_proposing
```

该测试注入合成凭据及本机 HTTP 响应，不启动二进制进程或访问真实中转；通过不构成真实模型开发验收。

```sh
cargo test --offline --locked --test readonly_provider_loop --test tool_executor -- --test-threads=1
```

显式提案模式：核对先读验后提案，两次请求的用量分别入账。拒绝未读即提案、切换目标、扩权和直接宣告完成。
成功时原始决策可用于整组审批，调试输出和日志不含正文；独立批准前工作区不变，批准后只写入目标，重放被拒绝。
若 `loop_completed` 通知期间任一授权文件变化，拒绝返回提案，保留唯一已落盘的完成终态，不追加失败终态。

### 独立源码提案命令

```sh
cargo test --locked --offline -j 2 --bin steerbox --lib --test readonly_provider_loop --test source_patch_apply_cli --test source_proposal_preflight_cli
```

生产二进制验证离线预检、配置与授权范围漂移、明文 HTTP 拒绝：无连接、无历史或目录变更。
Chat、Responses、Messages 使用同一命令处理函数和合成凭据连接本机回环，不能用该结果代替真实中转验收。
对 Chat 首轮和末轮分别注入模型错误、用量缺失或冲突、角色及多选歧义；拒绝后不追加请求，保留已知数字。
成功仅在独立目录发布原始决策。候选响应先同步 0600 私有暂存文件及目录，再记录模型成功；
暂存失败仍保留已知用量。循环完成前复核版本和暂存内容，状态投影成功后才正式发布。
在末轮模型、步骤、循环完成通知分别强杀，验证重建状态、两次调用及原始决策；新进程独立核对暂存回执，
错配调用、Attempt、任务或摘要及缺少回执时不得报正常。重放不能替换状态投影。部分暂存、双名残留、
路径替换和目录权限变化不得导致覆盖。暂存目录不纳入冷启动报告，
需要检查账单和私有目录，不能仅凭循环完成状态重发。

## 源码提案审查

```sh
cargo test --offline --locked --jobs 2 --test source_proposal_cli
cargo test --offline --locked --jobs 2 --test source_proposal_runner --test source_proposal_set_cli
cargo test --offline --locked --jobs 2 --bin steerbox real_http_source_proposal
bash scripts/verify_local_install.sh --committed
```

- CLI：以合成原始决策审查固定样例，返回的补丁重新预览后摘要一致。错误目标、过期摘要、重复字段、扩权和无效输入须拒绝，标准输出为空，诊断不含正文。
- 整组版本：同一清单分别选中两份源文件，核对路径、单个补丁和前后摘要。拒绝重复路径、摘要交叉绑定、未选文件缺失或过期；验证 8/9 个文件和 32 KiB/多 1 字节的边界。
- 整组供应商响应：对三种协议分别传入合成响应，核对生成终态、输入和输出用量及未选成员版本，任一不符时拒绝，工作区保持原样。
- 回环：Chat、Responses、Messages 各测合法、截断、直接写入与重复字段。每例仅一次无源码请求，工作区不变。
  另将 Messages 与 Chat 或 Responses 的结束标记交叉验证，或删除部分、全部用量，检查库入口拒绝。此检查无法区分 Chat 与 Responses。
- 安装版：核对 `source_review=proposed edit_source=rejected workspace=unchanged tests_run=false`。单文件发布使用独立补丁；整组发布复用原始决策并另行批准，换键时拒绝。
- 安装版整组检查：核对 `source_review_set=proposed stale_unselected=rejected workspace=unchanged tests_run=false`。两次输入决策相同，只变更未选文件。拒绝时退出 1、标准输出为空且报版本不可用。

## 固定源码隔离校准

已经通过 `dev apply-source` 从原始版本发布注释版或参考修复版时，可以只读核对构建意图：

```sh
steerbox dev preflight-empty-sum "$config" "$publication_key" "$workspace"
```

预检限于该固定样例的单文件发布，运行键沿用原发布键。它在历史锁内复查发布事件和已消费审批，
按工作区根身份核对 `src/totals.rs`、`src/lib.rs` 和 `checks.rs`。构建意图包含原发布引用、
输入版本和打包时的校准脚本、发布检查、测试判定、数值驱动及判定器摘要。
`build_intent_sha256` 为 `build_intent` 按键排序的紧凑 JSON 的 SHA-256（UTF-8，无尾随换行，带 `sha256:` 前缀）。
任一配方文件变化都应使旧意图失效。原始缺陷版本没有父发布，仅作为外部基线。

`ready_for_approval` 仅表示可供审查。预检不创建审批、不执行构建或测试，也不检查实际工具链和隔离可用性。
它不冻结输入。执行前仍须重新核对父发布、配方与实际输入，分别取得构建和测试授权。

在可信仓库根目录复验 [empty-sum-v1](AGENT_CORE_CAPABILITY_BASELINE.md#固定对照任务empty-sum-v1)：

```sh
bash scripts/test_empty_sum_results.sh
bash scripts/test_empty_sum_publication.sh
bash scripts/test_empty_sum_oracle.sh
bash scripts/verify_local_install.sh --committed --authorize-build once --authorize-tests once
```

两个授权参数各覆盖一次三组固定样例校准。只给其中之一时退出 2；都省略时沿用原安装检查，跳过校准。
校准脚本只复制预先核对摘要的三个输入文件，每组独立编译到新的临时目录，编译失败跳过测试。
原版和修复版共用同一工作区，注释对照使用另一工作区。安装验收要求唯一的 `empty_sum_pair`，
核对工作区、项目、测试输入和判定器版本，并将修前失败、修后通过的外部报告摘要与发布事件、
产品构建和独立测试回执关联。成功信号为 `empty_sum_pair_verified=passed`。
修前复现仍由外部脚本完成，修复使用固定参考补丁，不计入真实模型自主交付。

追加 `--authorize-model-source once` 可另验一组模型来源任务（参考修复和注释对照各一次构建、一次测试）。
该选项只与上面的两项授权一起使用。测试进程以合成响应驱动搜索、读取和提案；安装版 CLI
负责审核、发布、构建、独立测试和防重放。要求 `installed_model_source=verified` 的
`verdict=passed` 与 `verdict=failed` 各一次。未传该选项不增加构建或测试。
此组另建临时项目，不借用人工校准的修前证据，也不验证真实供应商或安装版的提案生成。

注释和参考修复分别由安装版 `dev apply-source` 发布。编译前，校准脚本在临时项目中核对回执及实际事件：
授权、字节回读、完成应各出现一次且顺序一致。授权与回读要绑定相同的工作区摘要、目标、版本和尝试，
回执的事件 ID、序号和完整验证结果应与日志一致。缺失、冲突或复用其他运行的证据时拒绝校准。
核对全局事件 ID 唯一、序号递增、回读起止时间有效，以及回读后同运行没有新的变更记录。
该检查仅用于固定摘要的可信样例。它不能鉴别回执和日志被同时伪造，也不能据此接受任意候选程序自行打印的测试结果。

每版分别编译原测试和[数值驱动](../scripts/empty_sum_probe.rs)，编译目录独立。数值驱动看不到
`checks.rs`，五次独立进程分别从参数取得一组整数，通过公开接口求和。宿主在进程外
[逐字节检查](../scripts/check_empty_sum_oracle.sh)规范十进制值和单个换行，拒绝 stderr、额外输出或异常退出。
仅在原版及注释版复现缺陷时，空输入应触发驱动捕获的 panic（退出 42、双流为空），记为缺陷。
宿主按顺序核对五组实际参数、退出码和判定，漏项、重复、同和异参或与原测试不一致均中止验收。

`transcript` 是原 libtest 输出摘要。`report` 现指组合证据摘要：取相同版本的所有
`evidence=<版本> ` 行，逐行去掉这个前缀，保留顺序和每行末尾的 LF，计算 SHA-256。
证据含项目、输入版本、两种驱动与产物、判定器、原测试结果和五次外部核对；发布版本另含运行、
尝试、事件 ID 和序号、工作区摘要及改前改后版本。安装验收复算三份摘要，重查五项并对照两份计费清单。
这些输出支持复算，不能替代独立持久化的产品验证记录。

2026-12-16，提交 `a30d721` 的本地安装版，23 个合成结果检查用例及三组隔离校准通过：

| 版本 | 编译退出码 | 测试退出码 | 五项测试结果 | 测试输出 SHA-256 |
|---|---:|---:|---|---|
| 原始缺陷 | 0 | 101 | 仅 empty 失败 | `32a1623c3c5812cb233567635757a6640a8be44c23a763f2565b12c565e2ddea` |
| 仅增加注释 | 0 | 101 | 仅 empty 失败 | `9c2f9bfacde58efabd4d754e55957106433ad68c7c3cf6f1a8db7d2f3bd65eac` |
| 人工参考修复 | 0 | 0 | 全部通过 | `4c19b132070fbd1e97d127e33a6789c3ecb1e00862af7dd2927c22a38c59a1cc` |

报告摘要包含本次执行耗时，不能用历史摘要代替新一轮逐项检查。输出还列出输入、产物摘要和五项状态，
临时目录随脚本退出清理。校准成功标志为 `empty_sum_calibration=passed autonomous_deliveries=0`。

2026-12-16，`3a191dc` 用上面的提交版安装命令复验通过，输出 `installed_sum_delivery=passed billing=synthetic` 和
`local_install=passed`。脚本根据实际功能测试结果为同一委托生成前后两份清单，分别核对报告摘要。
[费用回归](../tests/task_usage_cli.rs)在独立临时目录使用合成调用、事件和账单，每次只向安装版传入一份清单。

| 用于查询的验收结果 | 完整费用（合成纳美元） | 合格交付数 | 每份费用（合成纳美元） |
|---|---:|---:|---:|
| 仅改注释，测试仍失败 | 37 | 0 | 无 |
| 加入参考修复，五项通过 | 160 | 1 | 160 |
| 保留两次调用和完整账单，只将验收结论改成失败 | 160 | 0 | 无 |
| 参考修复通过，缺少首笔账单 | 未知 | 1 | 未知 |

两份补丁均由脚本给出，分别在干净副本上执行。报表信任外部验收方提供的结论。产品内独立判定模型误报、
按失败调整计划、真实账单对账仍待验证。

当前仅针对这台 Linux x86_64 主机的可信工具链。脚本固定系统 rustc 1.75.0 和 bwrap 的文件摘要，
编译和测试分别使用无网命名空间，每次限时 20 秒，进程 CPU 上限分别为 10 和 3 秒，地址空间上限为 2 GiB 和 256 MiB。
系统库和链接器仍依赖可信主机。隔离或工具检查失败即停止，不回退到宿主执行。
校准只接受已知摘要的手写样例。进程外核对只证明固定输入的返回值，未提供任意模型候选的执行权限或进程组总资源配额。

### 构建审批 CLI

本项仅覆盖固定 `empty-sum-v1` 样例的注释版和参考修复版。先用 `dev preflight-empty-sum` 取得
同一项目、父发布和工作区的 `build_intent_sha256`，再以指定的验证键提出构建审批请求并查询状态。

```sh
steerbox dev request-empty-sum-build "$config" "$publication_key" "$workspace" \
  "$verification_key" "$build_intent_sha256"
steerbox approval status "$config"
```

用相同参数提交一次人工决策。将下面的 `approve-once` 换成 `reject` 可拒绝该请求。
再次运行 `approval status`，按请求 ID 核对结果。

```sh
steerbox dev decide-empty-sum-build "$config" "$publication_key" "$workspace" \
  "$verification_key" "$build_intent_sha256" approve-once
steerbox approval status "$config"
```

验收条件如下。安装脚本在外部校准完成后独立核对审批，成功标志为 `empty_sum_build_approval=passed`。

- 请求与决策均复核项目、父发布、工作区和构建意图。更换固定输入或摘要须拒绝。未登记的验证键不能直接决定；同一父发布可用不同验证键分别登记、决定。
- 登记与决定沿用复核时的事件锁和审批锁。账本消失不得创建，同路径换成相同字节的另一文件也不得追加。通用审批入口不能登记、决定或消费该工具的授权。
- 新请求有效期为 15 分钟。同一 ID、同一意图的重复请求复用原请求和过期时间，同 ID 不同意图须拒绝。过期请求不得批准或因重提而刷新。
- 分别在独立的合成请求中验证 `approve-once` 和 `reject`。查询结果应反映原请求的决策，构建审批保持未消费。
- 本批仅记录构建审批请求及决策。验收须确认无构建或测试执行、无批准消费、无测试审批创建。

### 产品内固定构建

在上述审批检查结束后，安装脚本使用已批准的参考修复执行一次 [build-empty-sum](../README.md#固定样例构建审批)。
第二版意图将执行器和编译器源码摘要加入配方，安装脚本独立复算。构建只接受已验证的注释版或参考修复版字节。
按意图独占创建私有目录，依次持久化计划、消费精确的一次批准、记录启动，随后分别隔离编译测试和探针。
启动记录表示即将尝试启动，单独出现时无法证明进程已启动或结束。未取得成功证据时保留现场待人工对账。

验收核对两个产物及三份持久记录、原审批消费、原键和已批准新键重放被拒绝。成功标志为
`empty_sum_product_build=passed input=synthetic tests_run=false replay=rejected`。
校准使用独占临时项目，结束后清理；产品命令保留记录。仅适用于可信主机、系统工具及独占运行目录，
不防御同 UID 恶意并发改写。测试审批、执行与独立判定见下节。

### 产品内固定测试

使用同一安装验收命令和[独立测试审批](../README.md#固定样例测试审批)。校准脚本独立复算构建三阶段记录、
执行器及两个判定器摘要，检查测试三阶段记录、一次性审批消费和重放拒绝。测试程序与独立数值探针分开运行，
五项探针逐条比对名称、参数、退出码及原始输出摘要，并与外部判定的整套结果核对。

- `empty_sum_product_test=passed`：修复版退出 0；注释版必须返回完整失败回执，内部退出 101、空输入探针退出 42。
- `empty_sum_test_faults=passed`：仅在合成项目中改变程序字节、留下截断计划、移走已消费的测试目录。
  每种状态下预检、申请、批准、拒绝及执行均须拒绝，运行记录与产物清单、摘要保持不变。
- 以上不是模型自主交付，也不是[虚拟机掉电演练](CRASH_RECOVERY_BOUNDARIES.md)。不得在用户运行目录注入故障。

## 受控源码发布与对账

固定样例新增只读 `inspect-empty-sum` 查询，核对发布绑定、已消费审批、当前工作区与隔离产物、
测试时间顺序和完整终态字节摘要。退出 0 仅表示能核对出通过或明确未完成状态；不会执行或重试。
专项回归需覆盖审批缺失/未消费、跨阶段时间倒置、校准候选结论反置、探针/套件摘要漂移、
互斥终态损坏及不确定诊断的字段/枚举/范围/组合错配。它仍是固定配方能力，不能用于通用交付验收。

固定样例的失败回执需要区分四种未完成原因。运行下方 CLI 测试以及
`cargo test --locked --offline --lib loop_controller::empty_sum:: -- --test-threads=1` 复验。
下表只适用于成功保存的失败回执。进程中断或持久化失败仍可能仅留下计划或启动记录。

| `incomplete_reason` | 证据和退出行为 |
| --- | --- |
| `compile_stage_failed` | 构建 `uncertain.json` 保存 checks 或 probe 包装进程的非零退出码，不能据此断言源码有误 |
| `build_uncertain` | 构建 `uncertain.json` 不虚构退出码或成功产物，单测直接注入不确定结果并回读文件 |
| `test_execution_uncertain` | 测试 `uncertain.json` 保存受限失败元数据，无功能结论 |
| `functional_test_failed` | 测试 `tested.json` 和标准输出 JSON 同步新增未完成字段，保留原有 failed 结论 |

四种回执均带 `delivery_status=incomplete`，CLI 退出 1。前三种标准输出为空。
成功回执不增加失败字段。构建配方绑定执行器源码，升级后须按当前意图重新预检和审批。
不能自动重放已消费的批准。历史 `build_decide` 间歇失败根因待核实。

模型来源固定构建的集成验证使用合成提案，实际运行隔离编译器、测试程序和数值探针。
2026-12-17 较早的 7 项结果只覆盖 build:3 校准候选，已由本节后续 build:4 结果扩展；
本轮主代理实际执行 CLI 目标 13 项、`finalization_` 库测试 11 项，另执行领域契约测试 7 项，均通过。
新增 pending-marker 集成回归后，CLI 目标为 14 项，均通过。全量 `cargo test --locked --offline
--target-dir /tmp/steerbox-phase1-20261217 -j 2 --tests`、全目标严格 Clippy
`cargo clippy --locked --offline --target-dir /tmp/steerbox-phase1-20261217 -j 2 --all-targets -- -D warnings`、
`cargo fmt --all -- --check` 及 `git diff --check` 均通过。

```sh
cargo test --locked --offline --target-dir /tmp/steerbox-phase1-20261217 -j 2 --test empty_sum_model_source_cli -- --test-threads=1
cargo test --locked --offline --target-dir /tmp/steerbox-phase1-20261217 -j 2 --lib finalization_
cargo test --locked --offline --target-dir /tmp/steerbox-phase1-20261217 -j 2 --test project_contracts
cargo test --locked --offline --target-dir /tmp/steerbox-phase1-20261217 -j 2 --tests
cargo clippy --locked --offline --target-dir /tmp/steerbox-phase1-20261217 -j 2 --all-targets -- -D warnings
cargo fmt --all -- --check
```

集成测试覆盖 build:3/build:4、正确/错误/语法错误候选、完整原始清单、当前输入漂移、
提案历史复核、无来源拒绝、人工 build:2 兼容、构建与测试审批、防重放及回执/产物漂移。
编译器单测覆盖固定输入漂移和编译失败不运行残留；finalization 单测用模拟写入、文件同步、
目录同步及目录替换故障核对 pending 门禁。故障注入不等同真实断电或 WSL2 崩溃演练。
领域测试验证 Portfolio/Project 关联、复用现有 Task 的依赖端点及不透明 ID。以上仍不证明
真实模型调用、一般开发任务或完整 P13 验收。

2026-12-17 发布容量专项已扩展为 66 项。使用
`cargo test --locked --offline --target-dir /tmp/steerbox-phase1-20261217 -j 2 --test source_patch_apply_cli -- --test-threads=1`
可复验启动容量边界、记录及字节不足、pending 命令、来源错配、审批重放与写后回读。
库内 `loop_controller::source_patch::capacity_tests` 检查同批命令容量、晚到暂停/取消及完整失败尾部；
失败尾部使用合成事件，尚无完整发布流程的真实同步故障注入。
此前全量运行曾出现旧格式发布复验偶发失败，根因仍待捕获。专项重跑通过不足以关闭该问题，
失败时仅输出运行键、事件类型、序号及时间，避免输出提案或源码正文。

同日，主代理在仅包含 HEAD 与该源码交付单元的独立副本中执行以下检查，均退出 0。
副本为 `/tmp/steerbox-source-review-20261217`，不含另行审核的模型来源构建改动。
库测试 272 项、二进制单测 127 项、发布 CLI 66 项包含于本次全量结果，不重复相加。

```sh
cargo test --locked --offline --target-dir /tmp/steerbox-source-review-target-20261217 -j 2 --quiet --no-fail-fast -- --test-threads=1
cargo clippy --locked --offline --target-dir /tmp/steerbox-source-review-target-20261217 -j 2 --all-targets -- -D warnings
cargo fmt --all -- --check
```

归档提取本身不包含 Git 元数据。首轮全量检查中 Git 状态配方测试因而失败，
在上述临时副本初始化 Git 后全量复跑通过，未放宽该测试断言。
这些结果不关闭此前未捕获根因的时间相关偶发失败，也不替代真实中转验收。

2026-12-16 来源绑定工作树运行 `cargo test --locked --offline --tests --quiet -- --test-threads=1`，
120 组共 2,188 项通过，0 忽略。补充私有提案移除与原始回执变动两例后，复跑库、发布和提案清单
三个目标分别通过 259、60、3 项。以上模型响应均由本机合成。

本节验收[单文件及整组审批发布](../README.md#本地批准一次源码写入)和[只读复验](../README.md#只读复验已发布的源码)。
两种发布都只写一个目标文件，不授权模型读取源码、执行候选或自动续跑。

```sh
cargo test --offline --locked --jobs 2 --test source_patch_preview_cli --test source_patch_apply_cli
cargo test --offline --locked --jobs 2 --lib -- source_patch workspace_edit
cargo test --offline --locked --jobs 2 --test tool_call_store --test tool_call_store_paths --test tool_call_store_runtime
cargo test --offline --locked --jobs 2 --test recovery_input --test recovery_tool_calls --test controller_snapshot_integration
bash scripts/verify_local_install.sh --committed
```

- 预览只读。写入须绑定工作区、目标及原文与候选摘要；核对策略、一次性审批消费、前后检查点、工具与副作用账本。
  成功时逐字节核对文件，标准输出及历史中不含补丁正文。`tests_run=false`，不得替代功能验证。
- 对多文件决策，使用同一项目和运行键绑定预览与发布。检查放弃成员、变更其版本、更换项目或运行键均会拒绝。
  发布前复核所有已选原文，发布后复核目标候选和其余成员。恢复对账重算批准意图，并用已消费审批核对整组摘要。
- 模型链使用 `--proposal-source`，手工样例显式传 `--unbound-manual`。同一决策不能互换两类审批，
  恢复原文后仍不得重放。发布后的 `verify-source` 从历史事件重建提案来源，不再依赖私有目录。
  核对授权、开始、写入、回读四笔记录及原提案事件，任一来源错配均应拒绝。
  旧版四笔记录均无来源字段时，仅允许按原人工意图复算，不认定模型交付。
- 确认安装版输出和唯一的 `source_bytes_verified` 事件含同一份 `verification_result`，核对 `verification_event_id`、`verification_sequence` 与实际事件标识和序号。对账时逐项修改任务、尝试、
  检查类型、验证器、状态、原始产物摘要或时间范围，均应拒绝。旧格式同时缺少验证器要求和结果时沿用原对账规则。
  新授权声明 `verification_required=source_readback_v1`，若回读事件存在却缺结果，判为不一致；整笔事件缺失仍为待核对。
- 在两个独立的合成工作区分别发布后，按下例复验。`source_before` 和 `other_before` 都是发布前保留的
  `sha256:` 加 64 位小写十六进制摘要。安装脚本使用同一项目配置，单文件不传 `--source`，整组传全部原始版本。

  ```sh
  steerbox dev verify-source "$dev_runtime/config.json" install-source "$tmp/preview"
  steerbox dev verify-source "$dev_runtime/config.json" install-source-set "$set_workspace" \
      --source src/other.rs "$other_before" --source src/value.rs "$source_before"
  ```

- 安装版两次复验各应输出一个 JSON 对象，要求 `status=verified`、`bytes_verified=true`、`tests_run=false`，
  `verification_event_id` 和 `verification_sequence` 分别等于对应发布回执中的值。不得以此判定功能测试通过。
- 对两种发布分别将目标 `src/value.rs` 换回原始字节，保持复验参数不变。应退出 `1`、标准输出为空，
  不得修复目标。成功和拒绝均应保持复验前的工作区内容及运行历史不变。
- CLI 专项另查错误运行键、相同内容换工作区、审批缺失、回读事件重复或乱序等拒绝路径。
  整组还应拒绝漏报成员、更新原始摘要或非目标文件变化。
- 预置暂停或取消，核对命令已应用且未改文件。错误摘要或恢复原文后重放同一运行键，安装版应按指定原因拒绝，
  标准输出为空，工作区与运行目录不变。另测工作区重叠、孤立工具记录、损坏记录及末行未封行的旧账本。
- 令临时文件名冲突，检查未覆盖已有文件，步骤和运行均记录失败。分别在文件变更、步骤完成和运行完成事件
  耗尽序号，验证文件已改变但进程失败、提示核对现场及审计不完整，未再次启动发布。
- 用两次实际本机发布的事件与账本，配合测试构造的完成态，检查跨运行隔离。证据齐全仍需审计对账；
  缺验证终态或账本终态为待核对，重复终态、乱序或摘要冲突为不一致。均不得授权恢复。

## 写后断链与调用对账

```sh
cargo test --offline --locked --jobs 2 --bin steerbox post_write_repair
cargo test --offline --locked --jobs 2 --test model_call_controller_audit resolved_workspace_interrupted_after_verification_terminal
cargo test --offline --locked --jobs 2 --test model_coverage_cli --test execution_query --test recovery_input --test provider_markdown_runner
```

- 新历史：首次编辑断链后保留原文件修改与失败状态，模型终态回链到断链事件，断链事件再回链到验证工具完成事件。
  跨进程修正收到响应后退出，缺模型终态数从 0 到 1；相同场景的旧格式合成历史从 1 到 2。两者均缺一笔调用记录。
- 合成账单：同一调用只有一笔小计；旧历史缺终态时完整金额为空，完整证据不重复计费。调用对账完整不等于任务成功。
- 恢复：引用错误事件、冒充完成、跨运行冲突或步骤关闭晚于运行关闭均拒绝。合法父链仍需审计对账，不授权自动恢复。
- 原运行的事件截断在模型断链终态后、步骤失败前：账本仍有一笔调用，恢复判定为 PendingAudit；
  此时账本工具次数与事件冲突则为 InconsistentState。两者均不允许自动续跑。
- 全量离线验收时，`recovery_inspect_cli` 的只读探针会降权执行。若工作区上级目录不允许该用户穿过，
  使用该用户可遍历的独立 `CARGO_TARGET_DIR` 构建测试，保留原目录权限和全部断言。

## 单文件追加（D88）

```sh
cargo test --offline --locked --jobs 2 --bin steerbox --test provider_markdown_cli --test provider_markdown_runner --test resolved_prompt --no-fail-fast
```

- 真实 CLI 子进程：非法组合不得创建运行历史；零预算可记录失败生命周期，不得写入工作区或调用模型。
- 注入式运行器：限制原文及片段字节数、保留原文字节、拒绝路径与参数扩张，覆盖发送前、响应时和工具启动时的漂移。
  无动作人工请求保留模型用量和决策，编辑失败；携带动作则拒绝。不能据此推断存在人工续跑入口。
- Chat、Responses、Messages 本地回环：请求不含原文，审计不含正文或模型自拟标签；
  成功时核验产物，断链时保留实际文件并记录验证失败。不是并发写入、真实费用或远端模型验收。
- 安装版预取消：`bash scripts/verify_local_install.sh --committed` 对 c911f6e 的二进制及模板离线通过。
  在独立项目对非空 README 启用 `--append-only once`，核对取消命令从 pending 变为 applied、
  执行状态 cancelled、模型和工具均无调用记录、工作区不变。没有验证实际发送和追加成功。

## 2026-12-16 安装版跨协议修正与费用复验

程序、模板和测试取自 `fac7025`，安装脚本见 `d38229c`。执行 `bash scripts/verify_local_install.sh --committed`
和 `bash scripts/verify_local_install.sh --release-package`。两次均返回 `local_install=passed`，
各运行一个指定测试并输出六个 `installed_draft_delivery=passed`。发布包模式另有 `release_package=passed`、
`published=false`。测试进程用回环 HTTP 验证三协议间六个有向切换，安装版只读复验文件和费用。
每个方向均核对一份合格交付、两次模型响应，缺首稿账单时不报完整单价，补齐后为 16,500 纳美元。
详见[估价与合成结算的区别](PROVIDER_PROTOCOL_MATRIX.md#按调用核对结算明细)。未使用真实中转、凭据或账单。

## 2026-12-15 交付费用与回归

`cargo test --offline --locked --test task_usage_cli --test model_coverage_cli` 通过 69 项。
报表实现见 `1b0647a`。合成金额为 123、37 和 40 纳美元，失败调用和失败委托均计入 200 纳美元。
两次运行同属一份合格交付时分母为 1。仅有开始事件的运行仍须列入，完整金额和单价均为空。

同轮工作区还包含未提交的源码预检改动。全量测试初次在 `recovery_inspect_cli` 的
低权限子进程启动 CLI 时返回权限错误。保留原测试和目录权限，改用可遍历的外置构建目录，
运行 `cargo test --offline --locked --jobs 2 --target-dir /tmp/steerbox-verify-1b0647a-dev --quiet --no-fail-fast -- --test-threads=1`，
113 组共 1,967 项通过，零失败、零忽略。此数字只对应当时的工作区。

## 2026-12-15 安装版取消重放

用 `bash scripts/verify_local_install.sh --committed` 离线验证程序及模板 `fb8a879`，脚本变更见 `5b783e2`。
合成任务发送前取消后，使用同一命令 ID、关联 ID 和操作者执行 `command cancel`，
返回 `applied`。改用新命令 ID 时退出码为 1，标准输出为空，错误说明运行已终止。
两次操作前后 `commands.jsonl` 逐字节相同，`execution show` 保持 `cancelled`，
没有模型调用记录，工作区不变。

另用 `cargo test --offline --locked --bin steerbox real_http_cancel_during_first_request`
复验 `6ed9b52` 的首轮 Markdown 编辑。Chat、Responses 和 Messages 各用本机回环服务器，
读完请求后、返回有效编辑响应前提交取消。命令先为 pending，响应后为 applied；
每项保留一次调用和合成用量，工具零次，验证未运行，工作区快照不变，投影为 cancelled。
这不证明立即断开 HTTP、停止上游计费、真实中转干预时延或跨进程恢复。

## 2026-12-15 快照恢复审批对账

复验：

```sh
cargo test --offline --locked --jobs 2 --test recovery_input --test controller_snapshot_integration --test loop_approval --lib --no-fail-fast -- --test-threads=1
```

使用外置 target，288 项通过。真实控制器在隔离夹具中完成编辑、审批、消费和恢复，
过期阻断保留工作区；其余异常通过修改合成流水后重新捕获验证，不等同于实际断电。
失败或消费不确定事件已写、账本仅到 started 的两例先误报矛盾，现为 PendingAudit。
阻断后仍是 Approved、批准时间等于截止时间先未报矛盾，现为 InconsistentState。
另覆盖审批文件丢失不重建、错误路径、非法迁移、策略和能力错配、审批已消费但终态缺失、
旧格式双缺路径不匹配。未证明具体消费时刻、跨存储原子性、通用授权重放或自动恢复。

## 2026-12-16 运行历史查询（V19）

在本机用同一份[合成测试](../tests/execution_query_perf.rs)比较按运行反复扫描历史和按运行预先归组两种实现。
每组共 10,000 条内存事件，每次构建查询对象后列出所有运行，再取第一组运行的末 5 条事件。
每列分别取 7 次测量的中位数。构建包括状态重建和查询数据准备。列表和分页沿用已构建的对象。

| 运行数 | 实现 | 构建（ms） | 列表（µs） | 末页（µs） |
|---:|---|---:|---:|---:|
| 1 | 反复扫描 | 3.671 | 719.447 | 2791.272 |
| 1 | 预先归组 | 2.811 | 0.441 | 1.146 |
| 1,000 | 反复扫描 | 4.113 | 443864.070 | 860.050 |
| 1,000 | 预先归组 | 3.448 | 122.615 | 1.482 |

```sh
STEERBOX_QUERY_PERF=1 cargo test --offline --locked --release --jobs 2 --test execution_query_perf -- --nocapture
cargo test --offline --locked --test execution_query
```

回归检查交错运行的事件归属、启动前事件、缺失序号、模型差异提示和分页边界。测试不设机器相关耗时门槛。
实际 CLI 每次仍需读取完整日志并重建状态。表中未计入启动、读盘、JSON 编解码或输出，也未测量峰值内存。

## 2026-12-17 在途取消与写入结果

运行 `cargo test --locked --offline --test provider_inflight_cancel --test provider_readonly_cli --test user_command_inbox --test execution_query -- --test-threads=1`。
阻塞模拟传输直至观察到 `pending → classified`，释放后应为 `applied`，模型只发送一次、
保留用量、不启动工具。另验 CLI 查询、重复提交与队列顺序。Markdown 取消时核对同一运行和目标的
写入回执，将未决写入与已完成后验证失败分开。真实网络中断和崩溃后恢复须另验。

## 2026-12-15 命令收件箱扫描（D294）

这里的收件箱是 steerBox 接收人工控制命令的本地日志。测试在临时目录生成模拟暂停命令，
每行记录一次状态，同一条命令从待处理到已执行可占两行。测试不读取真实消息，也不调用模型。

```sh
STEERBOX_INBOX_PERF=1 cargo test --offline --locked --jobs 2 --release --test user_command_inbox pending_for_loop_scan -- --nocapture
```

本机外置 target、合成 JSONL、无并发写入。混合其他项目和 Loop、已结和未结命令，
目标查询固定返回 3 条，按最后一条记录的位置排序。预热后每档 7 次取中位数。

| 历史行数 | 原全量加载 | 逐行保留目标待办 |
|---:|---:|---:|
| 100 | 0.122 ms | 0.065 ms |
| 1,000 | 0.928 ms | 0.619 ms |
| 10,000 | 9.869 ms | 6.334 ms |

上表保留优化前后测量。新增全待办场景后，同一轮复测如下。两组均逐条核对返回内容和顺序。
全待办组使用不同 ID，全部属于目标 Loop，Pending 和 Classified 各半。

| 历史行数 | 混合历史，取回 3 条 | 全待办，取回全部 |
|---:|---:|---:|
| 100 | 0.067 ms | 0.106 ms |
| 1,000 | 0.727 ms | 1.100 ms |
| 10,000 | 6.527 ms | 11.095 ms |

仅测 `pending_for_loop`，非 CI 时间门禁。计时包含加锁、全历史解析、筛选和解锁后排序，
不含生成数据、执行命令或断言。两组差值不能单独归因于排序。并发写入等待、内存峰值
和恢复事件匹配尚未测量。默认测试只用 100 行，另测同 ID 后一行改变目标时旧记录不复活、
坏尾行仍返回原始物理行号。

另有单命令入口回归（`68467de`）。`submit`、`update_status` 和 `latest` 在锁内读到
文件末尾，只保留目标命令最后一条匹配。测试
`single_command_operations_reject_malformed_tail_without_appending` 验证损坏尾行时
拒绝操作且不追加记录。上表不包含这三个入口的耗时。

## 中转计量与历史报价验收

2026-12-13 最终组合工作树使用 `CARGO_TARGET_DIR=/tmp/steerbox-r02-target cargo test --locked --offline --jobs 2 --quiet`，
101 个 harness 共 1,451 项通过，失败和忽略均为零。严格 Clippy（lib、bins、tests）通过。
`tests/model_contracts.rs` 验证两次各 100 输入 Token 按 1 和 3 USD/百万 Token 估价合计
0.0004 USD，第三次缺报价仍计调用数。端点不匹配时拒绝报告。未调用真实中转。

## R02 故障回归补充

暂停生效后再注入审计失败，验证 Paused 保留且不增加模型调用。迭代上限的第二、第三笔
审计分别注入序号耗尽，验证原预算错误与审计错误均保留。只读 Provider 终态收尾再失败时，
验证停止原因、首次审计错误和收尾错误均可通过 typed 错误取得。CLI 展示安全的错误类别。
整体停止协议和审计失败后的恢复仍单独验收。以下记录保留各次历史验证的原始范围。

## 2026-12-13 independent review follow-up

R01 回归分别复现了首轮 step ID 错关联和 caller 上限低于共享预算时漏写停止条件；
修复后核对 `resolved_loop_stopped` 的 step ID 与实际 ModelCallRecord 的 prompt pack ID。
零次迭代要求停止条件审计且不发送模型请求。R03 回归移除 resume 后的手动 evaluator，
先复现再次暂停只有一条停止事件，再通过真实状态转换修复。

R02 的隔离目录测试先用已打开的 EventLog 验证 append 确实失败，再验证零次迭代入口
同时返回原 `BudgetExhausted(Steps)` 和审计错误；未覆盖 pause/terminal 等其它错误出口，
不代表审计失败后可复用 controller、自动重试或安全恢复。其它出口的修复及故障注入
测试未获本轮自动审批，仍待明确授权或更安全的确定性注入方案，不应视为已交付。

定向组合历史结果：194 passed，0 failed（`/tmp/steerbox-20261213-review-focused.log`）。
工具搜索仅验证注册元数据匹配、稳定顺序、空查询及真实 CLI；不包含授权、MCP 搜索或
模型按需加载。所有构建目标使用 `/tmp/steerbox-stop-audit-target`，不使用项目内 target。

本轮最终重跑：`CARGO_TARGET_DIR=/tmp/steerbox-stop-audit-target cargo test --locked
--offline --jobs 2 --quiet`，100 个 harness / 1,430 项通过，0 失败/忽略；严格
`cargo clippy --locked --offline --jobs 2 --lib --bins --tests -- -D warnings`、
实际 `cargo build --locked --offline --jobs 2 --lib --bins`、全仓 fmt 与 diff 检查通过。
日志分别为 `/tmp/steerbox-20261213-review-full.log`、
`/tmp/steerbox-20261213-review-clippy.log`、`/tmp/steerbox-20261213-review-build.log`。
这些结果不覆盖尚未实现或未注入的故障分支，不解除 R02/R04 和 Phase 1 总门禁。
仓库现有 `target/` 目录时间为 2026-10-19，本轮不使用或清理该目录。

## 2026-12-13 bounded resolved stop-condition audit integration

新增回归先失败后通过：OpenAI-compatible 与 Anthropic 合成 transport 的 bounded
resolved loop，在 CompleteLoop 终态写入 `loop_stop_condition=completed`；迭代预算耗尽时
写入 `loop_stop_condition=budget_exhausted`（`budget_kind=Steps`），保留原
`BudgetExhausted` 返回且不额外调用模型。首次 RED 观察到停止事件数为 0（预期 1）。

验证：`CARGO_TARGET_DIR=/tmp/steerbox-phase1-target cargo test --locked --offline --jobs 2
--test readonly_provider_loop`，20 passed，0 failed/ignored。测试只使用合成响应；不代表
真实供应商/live 验收，不代表统一后台 stop 状态迁移或跨执行入口闭环。构建目标目录位于
`/tmp`，未在项目内生成 `target/`。

## 2026-11-25 真实 Chat 与只读工具闭环

基线 `4d8803a` 加 usage 解码修复。真实 HTTP 200 的扩展 usage 被旧内部严格类型
误拒绝，已以 wire/内部类型分离修复；普通与流式回归先失败再通过。
真实 `loop provider` 单次完成，随后 `loop provider-readonly` 两次模型调用、两次
只读工具调用及动作验证后完成；合成文件/配置不变，新增失败模型记录为零。
scope、时间、记录数量、密钥检查与复现入口见
`LIVE_CHAT_READONLY_VALIDATION_2026_11_25.md`。历史条目的“未 live”仍指各自当时范围；
本次不替代 live mutation、其它协议、完整恢复或 Phase 1 整体验收。
修复后全量 94 个 harness（含0项doctest）/1345项通过、0失败/忽略，严格 all-targets
Clippy、lib/bin build、全仓 fmt/diff 通过；完整日志见该 live 验收文档的项目外证据目录。

## 2026-12-15 写后修正的恢复对账

复验：`cargo test --offline --locked --bin steerbox post_write_repair -- --test-threads=1`。
18 项通过，含 7 项恢复输入回归。父运行用合成响应实际产生写后验链失败；子运行使用
真实控制器和按父调用用量构造的继承账本，测试显式追加领取事件，不执行修正或重新发送。
修改证据后再捕获，避免把来源摘要变化误当作语义冲突。父 Goal 冲突、重复领取、失败阶段
错配均先复现错误的 `PendingAudit`，修正后返回 `InconsistentState`。合法无模型终态的
失败仍为 `PendingAudit`，两类结果都不得授权续跑。

本轮离线全量 `cargo test --offline --locked --jobs 2 --no-fail-fast -- --test-threads=1`
通过 1,860 项，0 失败、0 忽略。使用外置 target；格式及 lib、bins、tests 严格 Clippy 通过。
这不代表已实现跨进程恢复、自动重试或全部 Phase 1 验收。

## 2026-11-23 私有恢复输入 RI1

基线 `c25aea491f468baae2a11f290d93df5b9e4f8d9d`；合同见
`RECOVERY_INPUT_CONTRACT.md`。仅显式宿主捕获/私有保存/重载及来源对照，
不新增 CLI、自动恢复、动作重发、审批恢复或 live provider 访问。

- 实际 RED/GREEN：写入窗口改变文件/父目录权限或新增硬链接不再返回成功；
  缺失 envelope loop ID 的身份绕过、重复/倒序/零步号、显式冲突 lifecycle aggregate
  均先由回归测试复现，再修复通过；payload loop ID 冲突同组回归通过。
- `cargo test ... --lib recovery_input`：23 项通过；无名称过滤的
  `cargo test ... --test recovery_input`：15 项通过，含父测试启动新进程重载。
  覆盖预算/Attempt/no-progress/strategy 精确保留、blocked/超额 token 账本、
  同长度篡改/append、缺失/空源、截断/坏事件、未知/重复字段、私有权限/链接、
  保存碰撞、I/O 故障残留与 pinned 父目录替换。
- 隔离树 `cargo test --locked --offline --jobs 1`：93 个 harness，1325 passed，
  0 failed/ignored；严格 `cargo clippy --locked --offline --jobs 1 --all-targets -- -D warnings`、
  `cargo build --locked --offline --jobs 1 --lib --bin steerbox`、fmt/diff 均通过。
  各 Cargo 命令均额外指定外置 target，未在项目新增构建目录。
- 独立规格审核发现的两类问题及归属一致性残留已修复并复审；随后独立质量审核
  未发现阻断。尚未做所有七源的逐类畸形输入矩阵、所有大容量临界值或跨平台实测；
  不以 Linux 离线测试代替 OS/VM 掉电或跨 store 一致恢复证明。

证据目录：`/temp/codex/steerbox-validation/recovery-input-20261123/`；
外置 target：`/temp/codex/steerbox-validation/foreground-upgrade-20261102/master-target`。
`full-test.log`、`clippy.log`、`build.log` 记录本轮隔离树验证；精确提交、
合入后的复验与主树原有修改保护结果以外置 `RECEIPT.md` 为准。

## 2026-11-23 Markdown 执行停止与投影回归

基线 `e37c181`；仅补既有合同的直接测试，不修改生产逻辑、授权或恢复能力。
原10项 CLI 单元测试基线通过；新增3项后13项通过，均使用合成双协议 transport，
不访问真实账号。新增测试第一次运行即通过，不把它们称为真实缺陷的 RED/GREEN。

- `request_human` 携带动作或不携带动作均失败，单次发送，无编辑、checkpoint、
  side-effect 或 tool record；投影为 Failed，只有失败模型记录，无完成事件。
- 真实编辑后同文件链接验证失败，再阻断 State 投影：保留固定执行错误分类、
  已编辑字节及失败验证记录，不伪报完成，不自动回滚或重发。
- 真实成功编辑后，runtime 目录被 symlink 替换，或 workspace 被不同普通目录替换：
  投影失败；保留实际编辑，不修改替换目录中的哨兵，不生成派生 State。

路径替换在执行返回与投影开始之间确定性注入，不是并发竞态、OS 崩溃或 CAS/fencing
证明。全量、Clippy/build/fmt、自审和提交/合入复验结果见外置
`/temp/codex/steerbox-validation/markdown-stop-regressions-20261123/RECEIPT.md`。
本片不新增 Phase 1 功能，不构成真实 provider、持久恢复或整体完成验收。

## 2026-11-23 Markdown 单动作执行 CLI（离线切片已验证）

基线 `45d4e73`，获准实现合同见 `BOUNDED_MARKDOWN_EXECUTION_CLI.md`。
要求强制 `--authorize-markdown once`（全部选项均 flag/value）、可信宿主本次 scope
授权、`HumanSteerableLoop`/`approved=true`，不冒充持久 ApprovalStore 或可恢复 Once。
默认 resolver 拒绝、显式 env opaque 引用；双协议共用至多一次模型/一次 edit/同文件
verifier，十一目的地检查及 runtime/workspace 双向隔离。实际 run 须读历史身份，
投影前重新检查路径；双故障保留固定执行错误分类而非动态错误正文，投影失败不得报告
成功。进度抹除原 subject ID/summary/progress，仅保留固定 ID 和 subject/status 枚举，
非 token streaming；仅 CompleteLoop/Completed 及投影成功输出成功摘要，其余 exit1。

旧二进制上三项进程测试实际 RED（0 通过/3 失败，均因命令不存在）；授权用例首个
assertion 后的变体未在 RED 执行，不冒称全部变体 RED。接线后定向 75 项通过；
隔离树全量 91 个测试 harness、1284 项通过，0 失败/跳过（另 0 项 doctest）。
严格 all-targets Clippy、实际 lib/bin build、fmt/diff、独立规格及质量审核通过。
参数与授权拒绝、双协议合成执行、历史身份、路径/隔离和投影错误优先级分别验收，
不能以既有 library 或纯预检测试替代。新增进程测试的参数/授权、路径/隔离及默认
凭据拒绝证据，与注入式 CLI 单元测试的双协议成功编辑、历史 guard、非完成结果、
投影故障及进度清除证据分别登记；不冒称进程成功或 live 验收。
提交/主树复验及完整命令结果见外置收据
`/temp/codex/steerbox-validation/markdown-execution-cli-20261123/RECEIPT.md`。
没有读取真实配置/密钥或进行 live LLM 验收；
不包含任意文件/Bash、多步、重试/fallback、运行中 status/cancel、恢复或 Phase 1 完成。

## 2026-11-23 Markdown 完整有界验证与 checkpoint hash

基线 `2a4a74f`，相关三套基线50项通过。修改前真实行为RED：hash为1通过/2失败，
verifier为2通过/4失败；runner尾部链接漏检1失败，确认旧代码错误完成；input门禁1失败
（循环先在expected变体停止，不冒称已执行replacement变体）。修复后hash3项、相关
四套58项通过。补snapshot未创建和controller精确2 MiB输入成功用例后，库132项加相关
四套59项共191项通过，fmt/diff通过；独立规格、质量及五文档审核无阻断。
代码将2 MiB验证预算用于完整UTF-8 Markdown扫描和raw-byte hash，controller输入超限在
capture/checkpoint/mutation前拒绝；不改变policy/approval先后次序。保留hash域、root alias、
hardlink和read_file展示截断；不声称并发稳定、完整Markdown解析、自动恢复或live完成。
隔离树全量91个harness/1269项通过、0失败/跳过；严格all-targets Clippy、实际lib/bin
构建、fmt/diff通过。提交与主树复验状态见
`/temp/codex/steerbox-validation/markdown-read-gates-20261123/RECEIPT.md`。

## 2026-11-23 Markdown 纯预检 CLI

基线 `b25a8b1`，合同见 `BOUNDED_MARKDOWN_PREFLIGHT_CLI.md`。既有三套基线37项通过。
首轮测试因 fixture 的协议名拼写错误失败，不算行为RED；改用已核实常量后，旧CLI
真实RED为1通过/13失败（不开放执行命令的保护项原本通过，其余均因命令不存在失败）。
接线后14项及既有37项通过；补交错参数、合法JSON中的配置错误、workspace根symlink，
最终定向四套54项通过（新17项+既有37项），fmt/diff通过；独立规格与质量审核无阻断。
测试比较合成fixture的最终条目、字节、dev/ino、mode/nlink；坏正文/历史用例证明
不解析这些内容。零正文读取/运行写入另有生产调用链审查依据，未做syscall跟踪。
不开放实际Markdown执行、live写入、状态/取消、完整恢复或Phase 1完成。
隔离树全量90个harness/1257项通过、0失败/跳过；严格all-targets Clippy、实际lib/bin
构建、fmt/diff通过。提交及主树复验状态以
`/temp/codex/steerbox-validation/markdown-preflight-20261123/RECEIPT.md` 为准。

## 2026-11-22 Snapshot SS1（限定安全磁盘 I/O，已验证）

基线 `4586e5f`。snapshot/controller原基线59项通过；新增五项普通文件回归在旧I/O
实现上真实RED为0通过/5失败：source读到替身、capture落入替身root、partial-write/
file-sync/directory-sync失败未清理原record。helper新增测试首次为缺方法E0599的compile
RED，不冒称运行时失败。首次修复后lib128、snapshot46、controller17项通过。
另有full-write报错、cleanup失败保留原始错误、固定root读取record测试；新增helper8项，
兼容测试4项及重复ID/空root/错误优先级补强。补同rawFD/dev/inode成功同步见证，及
四类失败正常阶段轨迹短路；snapshot实际FD/故障unit最终9项通过。最终隔离树全量
89个harness/1240项、0失败/跳过，严格all-targets Clippy、实际lib/bin构建、fmt/diff通过。
独立规格、质量与覆盖复审无剩余阻断；master已核对实际生产/test/document diff。
精确提交与主树复验以 `/temp/codex/steerbox-validation/snapshot-io-20261122/RECEIPT.md` 为准。
合同/未测边界见 `WORKSPACE_SNAPSHOT_IO.md`；不包含原子发布、read-stability、同UID
隔离、持久绑定/授权/预算恢复或live provider验收；不重复未获准A1专项，不放开live写。

## 2026-11-22 RDI2（显式工具/副作用日志观察）

基线 `73886fe`。原有 API/CLI 基线23项通过；新库测试先确认缺API编译错误，
不冒充运行时RED。新CLI首次真实RED为2通过/6失败，均因新选项不受支持；
接线后新CLI8、库7及旧API/CLI23项通过；补强后新库9项、实际FD变化传播unit1项通过。
最终隔离树全量89个harness/1219项、0失败/跳过，严格all-targets Clippy、实际lib/bin构建、
fmt/diff通过。三路独立规格、I/O/CLI及覆盖审核无剩余阻断；主代理已审核实际diff。
首次异常位置、固定finding词汇、跨loop同ID和真实FD变化的覆盖均已补齐。
覆盖普通文件缺失/空/省略、坏events仍观察辅助源、辅助源独立失败、旧JSON逐字节兼容、
参数先拒绝、记录状态/class别名、completed-only与verification_failed、隐私输出、
封口/UTF-8/类型/byte/line/record限制、同路径分别计费及aggregate等号/超限。
合同见 `RECOVERY_AUDIT_OBSERVATIONS.md`；最终审核、门禁与提交/合入复验以
`/temp/codex/steerbox-validation/recovery-audits-20261122/RECEIPT.md` 为准。
不覆盖跨store一致快照/关联对账、model-call/checkpoint/snapshot、持久任务恢复或OS掉电，
不读取真实配置/凭据、不连接provider、不消耗审批、不放开live写。
新wrapper输出失败沿用共用write/flush分支，故障专项仍仅旧报告分支有直接pipe测试，
不将该静态复用依据称作新wrapper故障E2E；非Unix未实测。提交和主树复验状态见收据。

## 2026-11-22 Workspace editor W1（限定普通文件切片已验证）

基线 `c7df098`；旧 edit/audit-gates/snapshot 基线70项通过。仅接read seam后，普通父目录
替换测试真实RED为0通过/1失败：读取原文件后替换parent，旧实现报告成功却未更新原目录。
同测试在pinned-parent实现后通过；另补失败清理不触碰替身目录temp sentinel的回归。
实际source/temp FD 10项覆盖read、partial/full write、权限复制、file-sync、publish前失败、
publish后parent-sync失败及成功/匹配短路；检查真实字节/inode/权限/阶段与普通环境temp清理。
新增公开兼容7项覆盖approval优先级、noop/mismatch与预存temp、冲突保全、Unicode/CRLF字节数、缺失零创建。

最终全量87个harness/1201项，0失败/跳过，严格all-targets Clippy、实际lib/bin构建、fmt/diff通过。
三路独立源码/兼容/故障审查及master实际diff审查无剩余阻断；移除四条不能证明发布后所有权保留的
UID/GID断言后已重跑完整门禁。本片未实施生产mutant；上层故障传播仅源码核查，不冒称故障E2E。
非Unix行为收窄（approved noop也拒绝）、可读parent、诊断、post-create校验/cleanup失败残留及
发布后错误边界见 `WORKSPACE_EDIT_IO.md`。不重试未获准专项，不放开live写，不提供完整恢复。
命令/日志、提交与合入复验见 `/temp/codex/steerbox-validation/workspace-edit-path-20261122/RECEIPT.md`。

## 2026-11-22 StateStore S1（限定普通文件切片已验证）

基线 `ac0070c`。定向基线4个harness/46项通过；新公共回归RED为8通过/1失败，
裸相对basename子进程无法确认成功。修复后同组加新回归共55项通过；最终新增普通文件
harness为10项入口（含子进程probe及exclusive冲突后显式再调用），不是自动重试能力。
真实FD6项覆盖partial/full write报错、file-sync/publish/parent-sync失败和成功时
parent rename/decoy/witness；检查旧bytes/inode保留、同实际FD同步、阶段短路、
发布后报错但新投影可读、内存投影不变及普通环境temp清理。
共享helper15项通过，含新增exclusive冲突与pinned-parent清理2项；不将共享测试
外推为新的State特殊路径/权限专项，也不重试被拒绝的A1专项。

最终全量86个harness/1182项通过，0失败/跳过；严格all-targets Clippy、实际lib/bin
build、fmt/diff通过。三路独立规格/安全/故障与文档审查、master实际diff审核无剩余阻断。
本片未实施临时mutant。非Unix磁盘IO改为fail-closed；IO文本改stage/kind；目录可读要求、
整链同步成本未测、cleanup失败及post-create校验失败可能残留，见 `STATE_STORE_IO.md`。
不证明掉电恢复、CAS/fencing、跨store事务、持久预算或授权恢复；不放开live写门禁。
命令、日志及提交/合入复验以
`/temp/codex/steerbox-validation/state-path-20261122/RECEIPT.md` 为准。

## 2026-11-22 ApprovalStore A1（限定增量，验证受限）

基线 `ee87518`。普通文件兼容、真实进程锁竞争/锁内重载与私有 FD 故障测试
分别记录结果，不把测试已编写或共享 helper 已通过外推为审批入口已完整验收。
故障范围为 partial write、完整写入后报错、文件同步失败、parent 同步失败；
检查短路顺序、缓存不提前推进，以及完整 Consumed 可读后的同实例/重开重试
不再授权、不再追加。成功路径检查真实 inode/fd 和临时 parent rename+witness。
这些只覆盖当前可读字节的判定，不证明 OS 掉电持久性或跨 store 事务。

最终定向48项、真实FD5项通过；process4项默认并行连续30轮通过。
省略真实锁与锁内重载的mutant各0通过/1失败，省略parent同步为3通过/2失败；
三处精确恢复后复验通过。一次持锁测试在drop后收到BUSY，测试最小修正为
显式unlock后再RETRY，不增加延时或业务重试，不改变生产锁行为。
全量85个harness/1164项通过，0失败/跳过；严格all-targets Clippy、
实际lib/bin build、fmt/diff通过。限定规格、安全及文档审核无剩余阻断。

扩展特殊路径矩阵、FIFO、真实降权权限验证被审批层拒绝，尚未实施和验收；
不以既有 symlink 回归或共享 helper 测试替代。最终专项、mutant 恢复复验、
全量、Clippy/build/fmt/diff 与审核状态分别以实际证据为准，详见
`/temp/codex/steerbox-validation/approval-path-20261122/RECEIPT.md`。
不开放 live mutation，不验收完整恢复或 Phase 1。

## 2026-11-22 恢复检查 RDI1（限定诊断切片已验收）

基线 `75cdb2e`。首批黑盒旧 CLI RED 为0通过/6失败，均为 unsupported command；
另外 API 测试首次编译确认尚无模块（E0432），不冒充运行时失败。
最终全量82个harness/1148项通过，0失败/跳过，严格all-targets Clippy、实际lib/bin构建、
fmt/diff通过；专项CLI18入口（含一个子进程probe）、API5、真实fd unit3通过。
省略metadata变化判断的mutant为0通过/1失败，精确恢复后unit3通过；两轮独立源码及文档审核
无剩余阻断，采纳停止位置措辞澄清。代码审核快照与最终核心指纹一致。
专项覆盖 events/state 缺失与零创建、完整/空日志、坏尾、内部损坏、schema/序号、
unknown 计数、非零 step 投影、投影错误、State match/mismatch/invalid、
symlink/dangling/hardlink/FIFO/directory/父目录陷阱、实际降权只读目录，
默认及缩小 byte/line/record 上限、参数先拒绝、报告/Debug 无正文身份路径、stdout 关闭管道。
真实 fd 单测检查不越过 cap 读探针、EOF、读取后长度/权限/nlink 变化；
禁止把检测不到变化称一致性快照或任意同 UID 防护。FIFO 测试不阻塞和 not_compared
不单独证明未 open；该保证另由源码提前返回分支核查。
完整门禁、定点 mutant、独立审核及最终提交/合入复验以
`/temp/codex/steerbox-validation/recovery-inspect-20261122/RECEIPT.md` 为准。
验收不覆盖 OS 掉电、跨 store 一致性、请求/副作用对账、修复或跨进程续跑；
未连接真实 provider，不读取凭据，不解除 live 写门禁。

## 2026-11-22 UserCommandInbox I1（限定切片已验收）

基线 `d271f7c`。旧实现公开路径 RED 为2通过/5失败，证明不安全读取被接受和非法路径被当空历史，
不是误写实证。GREEN 为既有22项、新路径19项（含一个子进程探针入口）、真实fd unit6项。
省略最终目录 ACK 的 mutant 为1通过/5失败，精确恢复并补历史前缀/Debug脱敏断言后6项通过。
最终全量80个harness/1122项通过、0失败/跳过，严格Clippy、实际lib/bin构建、fmt/diff通过；
独立审核无剩余阻断。初轮Clippy的测试多余clone已精确修正，最终门禁全量重跑通过。
完整门禁日志、提交/合入及后续复验状态见
`/temp/codex/steerbox-validation/inbox-path-20261122/RECEIPT.md`。

- 公开路径覆盖 parent/leaf symlink、dangling、hardlink、directory、非法全路径、missing零创建；
  FIFO有界子进程；实际降权验证0200读失败、0400读取及幂等可用但新写拒绝、0644保持身份/权限。
- 保留 requested_at 忽略、最新状态/pending顺序、重复状态追加、blank/物理行号/UTF-8 Io、
  无LF JSON可读及后续拼接风险；全历史坏尾不被重复ID的提前返回绕过。
- 私有append单独覆盖四类不安全leaf；JSON+LF、同fd、父目录rename+witness、write/file/parent
  失败短路及原历史前缀保留。open注入为安全打开后的hook；sync错误为seam，不是实际断电实验。
- 公开同intent在完整记录可读时返回历史且不追加、不重新sync；不是持久re-ACK保证。
  无sidecar/原子判重/尾修/Applied事务，读与追加分别pin；parent可读、整链同步成本未测，
  非Unix实际I/O fail-closed，未跨平台实测。live写、审批/State/workspace与完整恢复门禁不变。

## 2026-11-22 RunSummary R1（限定切片已验收）

基线 `d78fa6f`，仅普通JSON读写及最小安全helper；不复用历史切片数字。
公共API真实RED为6通过/7失败；GREEN为R1路径13、audit14/既有路径20、CLI16通过。
真实故障unit5通过；省略目录ACK屏障的mutant为2通过/3失败，精确恢复后5通过。
最终 `cargo test --locked --offline --all-targets` 为79个harness、1097通过、0失败/跳过；
严格all-targets Clippy、lib/bin build、fmt/diff通过。提交/合入及后续复验状态与日志见
`/temp/codex/steerbox-validation/run-summary-path-20261122/RECEIPT.md`。

- exact pretty字节、无末尾LF、长转短无尾留、直接覆盖保持dev/inode/UID/GID/mode；既有0644不拒绝，
  不引入UID/owner-only策略。缺失leaf/parent读取Io且不创建；无效UTF-8为Io，非法JSON为line0。
- 完整路径在mkdir前验证；parent symlink不跟随，leaf symlink/dangling/hardlink/FIFO/directory
  双读写拒绝且sentinel无损，FIFO用有界子进程和Drop回收；不外推为设备或父类型全矩阵。
- 新目录/文件请求0700/0600（umask可收窄）；实际降权核验0200可写不可读、0400相反、0000拒绝，
  只读parent区分既有/缺失leaf，既有对象不chmod。parent需可读是安全遍历带来的权限收窄。
- O_WRONLY安全打开不含提前truncate，regular/nlink验证后截断；测试truncate/部分write/file sync/
  parent sync失败短路、不误ACK及残留字节，同fd和重命名后的pinned parent目标保持。

写入同步完整遍历目录链，性能未测；非Unix实际I/O fail-closed，不称跨平台实测。
失败为uncertain，可留空/部分/完整新正文；无atomic替换、旧正文保全、锁、自动重试/恢复，
不解除live写或State/workspace/inbox/审批及其余真实锁验收门禁。

## 2026-11-22 ToolCallRecordStore T1（限定切片已验收）

基线 `4fe81d9`，仅 tool JSONL 与一个实际 `.lock`。最终
`cargo test --locked --offline --all-targets` 为 78 个 harness、1079 项通过，0 失败/跳过；
`cargo clippy --locked --offline --all-targets -- -D warnings`、
`cargo build --locked --offline --lib --bins`、`cargo fmt --all -- --check` 与 diff 检查通过。
外置 target、`CARGO_BUILD_JOBS=1` 串行执行；独立审核无剩余阻断。
真实 seam 5 项、扩展路径 13 项通过；目录同步省略 mutant 为1通过/4失败，精确恢复后通过。
日志及提交/合入复验见
`/temp/codex/steerbox-validation/tool-store-path-20261122/RECEIPT.md`，不复用 M1 计数。

- constructor 保留 metadata-only 即时诊断，不要求 data 读写权限，也不是 anchored 身份保证。
  实际 data/lock 由一个 pinned parent 安全打开，regular/nlink后再验证 UID/owner-only。
- data/lock leaf symlink/dangling/hardlink/FIFO/directory 均拒绝；parent symlink 不跟随，
  非法全路径在 mkdir 前拒绝；检查受保护目标与另一 leaf 字节、inode/mode/nlink 不变。
  这不是设备节点或所有父路径类型的完整实测矩阵。
- 真实降权核验 0200 append/0400 query、0000 metadata-only 构造、RW lock及只读 parent；
  foreign-owner data/lock 测试需特权夹具，非 root 明示不可用，不隐称已覆盖。
- cap 在方法 I/O 前、zero 在安全锁后跳过 data、missing data 不创建业务文件；
  缺失 parent 不重建。保留 offset/blank/物理行号/UTF-8/早停和无LF尾行读取语义。
- 真实跨进程锁回归包含有界观察窗口；append 另以独立 contender 逐阶段 WouldBlock
  断言持锁及返回后释放，不把进程调度窗口表述为无调度依赖的证明。
- JSON+LF → 同 fd 文件同步 → pinned parent同步 → ACK；注入部分写/file/parent失败，
  检查短路、不误ACK、uncertain字节保留与不自动重试。rename后用目录witness核对目标。
- 不按 tool_call_id 排重，不扫描旧历史；相同记录、同步失败后的显式再次append仍新增。

目录同步性能未测，非 Unix 实际 I/O fail-closed；无sidecar替换fencing、timeout或事务。
无LF尾行后追加拼接风险未修复；不新增尾修、provider/live写CLI或完整崩溃恢复。

## 2026-11-22 ModelCallStore M1（限定切片已验收）

基线 `0a1ca50`。本片仅为成功/failure JSONL 与两实际 advisory lock 的安全 I/O；
最终 `cargo test --locked --offline --all-targets` 为 77 个 harness、1061 项通过，0 失败/跳过；
`cargo clippy --locked --offline --all-targets -- -D warnings`、
`cargo build --locked --offline --lib --bins`、`cargo fmt --all -- --check` 和 diff 检查通过。
Cargo 使用外置 target、`CARGO_BUILD_JOBS=1` 串行运行；独立规格/质量审核无剩余阻断。
日志与提交/合入复验见 `/temp/codex/steerbox-validation/model-store-path-20261122/RECEIPT.md`。
以下检查点限定于本片，不复用下方历史切片计数，也不将源码审查当作测试通过。

- 实现复用逐组件 NOFOLLOW、dirfd-relative、同 fd regular/nlink=1 及非法路径守卫。
  新增四路径专项矩阵覆盖 leaf symlink/dangling/hardlink/FIFO/directory；不把共享守卫的
  源码审查称为四路径各自 device 或父路径全矩阵测试通过。新目录 0700、新数据/锁 0600，
  非 Unix 实际 I/O fail-closed。
- 同一 pinned parent 内获取真实 RW lock、扫描历史、判重并追加；锁持有至 file/parent
  屏障返回。重命名原父目录后，用数据 inode 与目录 witness 检查没有转向 replacement。
- 新追加为完整 JSON+LF、同 fd 文件同步、最终 pinned parent 同步后 ACK；注入部分写入、
  文件同步和目录同步失败，检查阶段、类型、短路顺序及不自动删除/回滚留下字节。
- 两类 identical retry 均须完整校验历史，原 history read fd 的 file/parent 屏障成功才 ACK，
  无 write、无字节/记录变化；屏障仍失败不得提前成功。相同记录后的坏历史/冲突仍报错。
- 保留 `open(directory)` 成功而实际数据访问报错、缺父目录操作报错、只读数据查询与
  identical retry 可用；查询仍要求 RW lock，可创建锁 sidecar，缺失业务记录不创建 JSONL。
  权限测试须确认执行身份实际无写权限，不能仅用 root 下 chmod 推断。
- 分页零 limit 先锁后跳过数据；offset 前仍解析并校验，保留 UTF-8/物理行号、blank 计数及
  页满停止。identity 完整扫描成功与失败历史，成功命中不掩盖后续 failure 损坏。
- `open` 父目录准备同步完整链（含既有目录），后续操作不重做整链，仅最终 parent 屏障；
  性能与锁等待成本未测。锁无 timeout，不防 sidecar unlink/替换，不宣称跨文件原子身份认领。

retry 目录屏障与锁 NOFOLLOW 两个定点 mutant 均被测试拦截，精确恢复后通过。
不新增严格 LF 尾部门禁或尾修；完整无 LF 尾 JSON 后再追加不同记录仍会拼接损坏，
本片只加特征测试，未修复；相同记录补屏障不代表任意失败均可安全重试。
不验收真实 provider、live 写 CLI、事务、恢复检查器或持久 TaskRun/Attempt/预算续跑。

## 2026-11-08 受限只读 provider CLI 验收

基线 `034967f` 的独立 CLI 切片：master 已收取会话 82191 退出 0，
`cargo test --locked --offline --tests --quiet -- --test-threads=1` 共
70 个 harness / 884 passed / 0 failed / 0 ignored；严格 all-targets clippy、
lib/bin build、fmt 和 diff 检查通过。新增 5 个 CLI unit 与 8 个 integration
包含在上述 884 项中，不与 focused 77 项重复相加。
独立规格审核和后续质量／安全审核均通过，零 Critical/Important/Minor。

代码／测试覆盖参数先于配置加载、固定非回显错误、八条目标的 pre-open 门禁、
缺父目录、目录／软链接／硬链接／别名／工作区碰撞、默认凭据拒绝与显式 env、
双协议 action→verification→complete 的真实预算与 model/tool/state 身份、
human/no-action 的实际停止摘要、执行错误优先和成功后 projection 目标变更。
HTTP 的真实双协议分派另由源码审核核实；注入式成功响应不等于 live 验收。

证据根目录：`/temp/codex/steerbox-validation/readonly-provider-cli-20261108/`。
`readonly-cli-{red,green,scope-red,scope-green,final-focused}.log` 为实施者证据；
master 的 `restart-{tests,clippy,build}.log` 与对应 `.exit` 记录实际结果。
旧会话 43658 已失效、`master-tests.log` 为零字节，不作为通过证据。
release CLI／合成 probe 编译会话 78089 已退出 0，日志及退出标记为
`release-cli.{log,exit}`、`release-probe.{log,exit}`。
所有 Cargo 使用 jobs=1 与项目外既有 target；未删除旧工作树或构建产物。

本片为 Unix 上的受限只读 CLI；无真实配置／凭据读取、无 live 发送。
真实模型、通用写入/Bash、后台控制、非环境变量凭据存储和完整恢复仍待验收。
使用契约见 `BOUNDED_READONLY_PROVIDER_CLI.md`。release 资源两轮各 86 次成功，
direct wall 与纠正后的 GNU time 峰值分别取值，不合并成配对样本。CPU/内存、
采样误差纠正、环境及本机原始证据详见
[资源基线](CLI_RESOURCE_BASELINE_2026_11_08.md)。真实 CLI 默认凭据拒绝另为
预期退出 1 的单样本，不算成功 provider 验收；同步退出不代表后台 daemon 空闲性能。

## 文档目的

本文件定义第一阶段如何验证。

第一阶段不以“功能很多”为成功标准，而以真实闭环、可审计、可恢复边界清晰为成功标准。

## 验证原则

- 所有完成结论必须有证据
- 所有工具调用必须可追踪
- 所有文件修改必须有 diff boundary
- 所有高风险动作必须有 policy decision
- checkpoint 只能承诺已记录范围
- side effect 必须能区分可恢复和不可恢复
- 模型路由、prompt 解析、fallback 和调用结果必须可追踪
- registry、prompt、trace、event log 和 checkpoint 不得包含 API key 或 token 明文
- endpoint、`auth_ref` 和完整连接配置不得进入模型输入；普通软件配置、日志和性能数据可在授权范围内分析
- 默认交互输出应紧凑且逐事件刷新，详情通过查询展开；低风险自主路径不得因重复审批造成停顿
- 当前任务内的模型升级和 fallback 必须共享预算、保留失败 evidence，并在安全底线之外自动执行
- 占位能力不能被写成已实现能力

## 验证环境

第一阶段验证建议使用本地仓库和本地运行数据目录。

推荐数据目录：

```text
/temp/steerbox/<project_ref>/.steerbox/
```

该目录应作为运行产物处理，不应默认提交；项目目录内的 `target/` 和 `.steerbox/` 仍需由 `.gitignore` 兜底排除。

WSL2 重启恢复检查必须先执行 `git status --short --branch`、`git log -1 --oneline --decorate` 和运行数据目录存在性检查，再继续 loop；不能把文档状态或内存状态当作 runtime 已恢复的证据。

## 最小端到端验证任务

建议使用一个低风险真实任务：

```text
修改一个 Markdown 文档中的小段内容，运行 Markdown 链接检查，生成完整 run summary。
```

选择原因：

- 文件修改真实
- 验证命令明确
- 副作用主要是本地可逆修改
- 适合测试 event、trace、checkpoint、drift guard

## 当前验证状态

本表只记录当前仓库已取得的代码/测试证据；“未验证”不等于设计无效，也不等于实现完成。

| 用例 | 当前状态 | 当前证据 |
|---|---|---|
| V0 Core Contract | 部分验证 | domain/EventEnvelope 序列化与敏感字段测试；完整 V0 仍待补齐 |
| V1 GoalContract | 本地 Markdown 切片已验证；全局生命周期仍未验收 | `tests/state_store.rs`、`tests/runtime_cli.rs` |
| V2 LoopRun | 部分验证 | `tests/loop_controller.rs` |
| V3 ToolRegistry/PolicyGate | 已验证切片 | `tests/tool_policy.rs`、`tests/loop_controller.rs` |
| V4 EventLog | 已验证切片 | EventLog append/reopen 测试 |
| V5 Trace 可读性 | 已验证切片 | `tests/loop_controller.rs`、`tests/runtime_cli.rs`；完整回放工具仍未实现 |
| V6 文件修改与 diff boundary | 已验证切片 | `tests/dev_vertical_slice.rs`、`tests/runtime_cli.rs`、`tests/workspace_edit_audit_gates.rs`；bounded Markdown controller 缺 checkpoint/ledger、pending pause/cancel、终态及前置审计故障均不修改原始字节；不保证后置故障自动 rollback |
| V7 RecoveryCheckpoint metadata | 已验证写入与只读解释切片 | `tests/audit_store.rs`、`tests/dev_vertical_slice.rs`；覆盖 loop/step 最新追加查询、hash 格式/歧义、未知恢复状态、no-write 矛盾、日志错误行号及查询不修改文件；不重算 workspace hash、不验证快照、不执行 restore/replay |
| V7.1 单文件 snapshot/显式恢复 | 已验证独立 primitive 与当前回归 | `tests/workspace_snapshot.rs`、`tests/workspace_edit.rs`；focused 42 + 11 = 53 passed，覆盖私有正文/metadata 分离、binding/scope/hash/foreign-owner 拒绝、restore 错误分类、hardlink/store 祖先替换与 exact-byte restore；master 全量 563 passed/0 failed/0 ignored，strict clippy/lib-bin build/fmt/diff 通过；V7.1 仍不代表 task/process 恢复 |
| V7.2 controller opt-in snapshot 接线 | 已验证 bounded Markdown controller 的 opt-in capture/显式 restore 边界 | `tests/controller_snapshot_integration.rs` 16 passed；另有 `workspace_snapshot` 42 项、`loop_controller` 37 项与 `workspace_edit_audit_gates` 14 项 focused 回归；覆盖 capture 前失败、公开 snapshot root、未配置 snapshot store 的兼容行为、非法 hash 不落事件、pre-mutation audit 失败不注册 binding、verification failure 不自动 restore、Paused/terminal restore 拒绝、authorized restore 的 PolicyGate/ApprovalStore/SideEffectLedger 链、snapshot preflight failure 不消费 Once approval、以及 post-restore audit failure 的 typed `WorkspaceSnapshotAuditUncertain` 语义；默认路径不自动 capture，controller 不再暴露 `approved: bool` restore API，restore 不构成 rollback 或完整恢复 |
| V8 SideEffectLedger | 已验证记录与基础派生解释切片 | `tests/loop_controller.rs`、`tests/dev_vertical_slice.rs`、`tests/audit_store.rs`、`tests/workspace_edit_audit_gates.rs`；ledger 缺失或 mutation 前 append 故障阻止 controller Markdown 写入。disposition/status 是 metadata 派生解释，不改变 JSONL schema、不构成执行授权或完整恢复/补偿状态机 |
| V9 GoalAlignmentCheck | 已验证受控 Markdown 写入口 | `tests/drift_guard.rs`、`tests/loop_controller.rs`；范围、目标绑定、介入判断与步骤审计 |
| V10 DriftGuard | 已验证静态检测 | `tests/drift_guard.rs`，结构变更要求调用方提供完整明细，非自动 Git 采集 |
| V11 Human Steering Mode | 已验证最小运行时切片 | 已覆盖 Inbox 幂等、pause/resume/cancel 安全边界、[人工接管](#人工接管复验)和状态重建；后台 worker 和完整控制面仍未实现 |
| V12 Baseline Tool Recipes | 部分验证 | registry/recipe 边界已有；只读工具以 `tool_call_requested`、bounded workspace-edit 以 `model_action_started` 的 EventLog sequence 派生运行内 `tool_call_id`，同一请求生命周期复用同一 ID，mutation 与 verification identity 分离，同一 step 重复调用产生不同 ID；identity 字段非法或超长时在 policy/checkpoint/request 事件前 fail-closed；`tool_call_failed` 已记录该 ID、failure category 和最小 LessonCandidate，成功 `tool_call_completed` 现也记录 step_id/tool_call_id，旧日志缺字段仍兼容；`recipe_candidate` 按显式调用 identity 区分后续独立成功；CLI 已通过 `tool-call page` 验证 metadata-only 分页、脱敏字段边界和 1024 limit 上限；Markdown link-check recipe 已注册并接入受控执行（`tests/tool_policy.rs`、`tests/tool_executor.rs`）；摘要绑定源码搜索新增单文件固定字符串执行路径及有界结果，provider 接入仅限独立源码提案入口并由 `tests/readonly_provider_loop.rs` 覆盖合成动作；不代表普通 provider allowlist、递归搜索或真实模型验收。shell 引用指南及示例回读见 V12，失败工具候选已覆盖只读生成，尚未验证晋升流程 |
| V13 Model Routing | 已验证本地路由、冻结请求、non-stream adapter 与库审计接线切片 | `tests/model_registry.rs`、`tests/model_router.rs`、`tests/model_role_fixtures.rs`、`tests/loop_model_routing.rs`、`tests/model_call_controller_audit.rs`、`tests/model_call_store.rs`、`tests/model_contracts.rs`、`tests/resolved_prompt.rs`、provider/Anthropic 与 localhost HTTP transport 测试；覆盖 binding/approval fail-closed、wire body hash、成功 resolved 调用的 usage/finish_reason 与成功 store、resolved adapter-error 的独立 `ModelCallFailureRecord`/failure JSONL、未知 response facts 为 None、原始 provider error 不落 failure 日志及失败审计错误；routed fixture fallback 有新 Attempt/真实事件/总预算和失败终态。不覆盖所有失败入口、live provider、resolved-provider fallback 或跨进程恢复；fixture 数值不是实测能力/成本/性能，脱敏不是通用 DLP |
| V13.1 Resolved failure evidence | 已验证安全投影切片 | 两协议 fake transport 验证决策失败的精确 wire hash、逐字段 usage（含完整/缺失/部分/零）与受控 finish reason；OpenAI actionless 和 Markdown 后置门禁保留证据、零工具/原文不变；transport/wire 失败无证据；恶意正文/identity/未知 finish reason 不入错误或持久日志；失败审计写入错误 fail-closed、旧幂等/冲突和 one-shot 限制不变。独立 focused 101项、全量62套/733项、严格 clippy、lib/bin build、fmt/diff 通过。不含 live provider、token/成本预算或自动升级 |
| V18 StreamReporter | 已验证 CLI 生命周期与动作进度 | 见[进度布局验收](#cli-进度布局验收)；逐事件刷新，禁用、输出故障、显示脱敏及 Action 与 Tool 时序已覆盖；ContinueObservation/RequestHuman 不伪报 loop completed；不代表网络实时流式传输 |
| V26 紧凑交互与路由边界 | 已验证离线切片 | 见上方 CLI 进度布局、中断和拒绝引用复验；拒绝引用已覆盖只读响应、工具策略、受控 Markdown 动作、升档安全阻断和 Allow 错误不授信。完整凭据隔离、真实中转和所有 provider 入口仍另行验收 |
| V27 主动自适应路由 | 已验证 opt-in 单次升档、已报告token库门禁及配置/runner接线切片，完整运行链未完成 | `tests/config_provider_binding.rs`、`tests/model_call_controller_audit.rs`：默认关闭、显式同边界 factory、wire low→medium、相邻单次升档、新 Attempt/Route/PromptPack/Call、父证据和次数预算继承、两轮宿主质量验收、RequestHuman 不完成、安全/解析/动作错误不重调、预算与审计故障后不再发送、事件查询。`tests/reported_token_budget.rs`及`tests/reported_token_controller_boundary.rs`验证Option用量、checked累计/冲突/未知阻断、重复ID、store/progress修复后跨入口阻断、内存TaskRun恢复及实际child累计。`tests/reported_token_runner_config.rs`及两份provider runner测试验证缺省/null/0、类型拒绝不回显、prepare冻结、四路径零发送、两HTTP零resolver和正额度私有快照。`tests/provider_foreground_upgrade.rs`验证独立`prepare_upgrade()`纯观察入口、双重opt-in、可信宿主evaluator、实际两调wire/身份链、配置快照、同一transport及共享次数/token账本、失败和审计门禁；一次升档上限不是多次cooldown。CLI自动升档、统一采集、预留式硬上限、金额约束、跨进程恢复及live验收仍待完成 |
| V19 Execution History Query | 已验证最小只读切片 | `tests/execution_query.rs`、`tests/runtime_cli.rs`；EventLog 事实源、StateStore 当前状态投影、metadata-only `execution list/show/page` 和 detached snapshot 分页；覆盖非法参数、空页、越界和未知 loop；底层仍依赖 `read_all()`，live worker/control plane 未实现 |
| V14 Run Summary | 已验证最小切片 | `tests/audit_store.rs`、`tests/runtime_cli.rs`；完整 task/attempt/evidence 反查仍待实现 |
| V15 Task 状态迁移 | 已验证最小切片 | `tests/domain_contracts.rs`；TaskRun/Attempt 命令 lineage 仍待实现 |
| V16 BoardProjection | 已验证最小切片 | `tests/board_projection.rs`、`tests/runtime_cli.rs`；依赖和完整 Attempt 投影仍待实现 |
| V17 Command 幂等与版本冲突 | 已验证最小切片 | `tests/user_command_inbox.rs` 验证 command_id 幂等和冲突拒绝。`tests/readonly_provider_loop.rs` 覆盖控制器消费命令时的 LoopRun 版本冲突和有效取消。其他目标类型与跨进程并发控制待验收 |
| V20 Execution Strategy | 已验证最小库接线切片 | `tests/strategy_selector.rs`、`tests/budget_calculator.rs`、`tests/loop_strategy.rs`、`tests/loop_strategy_controls.rs`、`tests/strategy_audit_failure.rs`；纯选择/输入拒绝、审批前零动作、授权 clamp、同实例计数/重复历史保留、工具额度、pause/resume不解除审批及主审计失败不改变策略/预算/revision；补充审批事件写入失败尚无独立注入测试；验证频率仅需求元数据，自定义配置、审批解析、协作执行及策略恢复尚未实现 |
| V21 Memory candidate metadata | 已验证领域与显式 controller 检索切片 | `tests/memory.rs`、`tests/loop_controller.rs`：schema/scope/provenance、摘要脱敏、稳定排序和 lifecycle 过滤；controller 校验当前 project 与指定 goal/task，记录 requested/filtered/used，Paused/terminal 或审计错误不返回候选。used=returned_metadata_only，不表示模型使用；事件不含摘要，返回值仍是候选 metadata。来源校验仅检查已授权输入集合的引用身份，不自动执行；promotion decision 仅接受 project target 并要求真实同作用域 promotion policy 事件，仍不消费审批、不 materialize 或注入 prompt |
| V21 运行内工作记忆 | 已验证宿主可见性 | `tests/working_memory.rs`：按运行隔离、已知 Attempt 配对、日志回退拒绝、重复启动、暂停与终态、32 步截断、无正文，以及严格计划的阶段/修订元数据（无 ID/正文）、非法计划 fail-closed 和跨 fallback attempt 接受；不代表跨进程恢复、默认 wiki-first 或自动注入 |
| V24 Memory candidate persistence | 已验证 JSONL 与 catalog 加载切片 | `tests/memory_store.rs`：round-trip、缺失 JSONL 不创建该日志（可创建锁文件/父目录）、锁内重复 ID 拒绝、物理行 JSON/字段错误不回显摘要；`read_catalog()` 复用 insert，稳定过滤/排序并保留 lifecycle。当前整份加载 catalog，不是分页/向量检索；不自动解析 source events、promotion 或授权 |
| V25 Goal/Plan revision boundary | 已验证最小领域契约切片 | `tests/domain_contracts.rs`：schema/unknown-field 拒绝、revision/parent/goal_revision 边界、supersede 后旧对象失效、plan 仅对 active 且 goal revision 精确匹配有效；不接后台 takeover、自动重规划或审批恢复 |
| V22 本地行为 acceptance | 已验证 smoke 与回归切片 | `tests/acceptance/` 使用生产 Redactor、精确 policy decision/reason、正确 loop/task 身份和 pause/resume/cancel 状态/预算/事件断言；旧版接管拒绝断言已由[人工接管复验](#人工接管复验)替代。同一受限 Markdown 写在交互模式需审批、自主模式可 Allow。进度延迟仅为本地 controller/in-memory sink smoke，不是 TUI/Web、模型首字节性能、在途抢占、完整接管或通用 DLP 验收 |
| V23 Routed 故障封口 | 已验证当前进程内切片 | `tests/loop_model_routing.rs`：fallback/route/loop-failed 事件写入失败及多阶段 ProgressSink 故障后不再调用模型、不伪造 evidence refs、不误覆盖 completed/cancelled/paused；审批拒绝不当成失败重试。不保证失败终态持久化，不扩展 non-routed/resolved 或跨进程恢复 |

状态更新规则：只有可复现命令、测试输出或运行日志支持时，才能把“未验证”改为“已验证”。

2026-11-09 bounded Markdown 门禁：恢复后基线全量 71 harness/893 项通过，旧中断 baseline.log 为空，不作证据。合成响应补齐 provider id/model 并加入合法写入对照后，`red-valid-response.log` 为 4 失败/1 通过，实际复现 tool-lock/独立 audit hardlink 前置门禁及工作区替换缺口；较早 `red.log` 的响应缺字段，不能作 post-response 行为 RED。初步 GREEN 是新 5 项通过、旧 runner 14 通过/1 失败（提前 prepare 拒绝导致旧 unwrap 失败），尚非全目标通过。扩展测试曾因 EventLog 不可 clone 编译失败，以及把既有 prepare 碰撞拒绝误 unwrap 而失败；均保留日志，不冒充产品回归或最终 GREEN。

最终 `green-final.log` 为 14+15 项通过；master 全量 `master-tests.log` 为 72 harness/907 passed/0 failed/0 ignored，严格 all-target clippy（`-D warnings`）、lib/bin build、fmt/diff 均通过，见 `master-{clippy,build,fmt}.log`/`master-static.exit`。14 项新增包含于 907 项，不重复相加。矩阵覆盖十目的地+optional state 的类型/别名、纯 API 快照无写入、check 消费后可用、scope 限制、双协议合法写入/替换拒绝及 usage 保留、progress callback 后零发送、resolver 两协议拒绝/零 token/历史身份零额外解析；错误分支是否复核还由实际源码审读证明，单靠最终原 Err 不能区分该控制流。规格终审和独立质量安全终审均通过，零剩余 Critical/Important/Minor；master 直接审读实际 diff 并运行验证，不以代理自报替代验收。

证据目录 `/temp/codex/steerbox-validation/markdown-runtime-gates-20261108/`，jobs=1、外置 `foreground-upgrade-20261102/master-target`；不使用真实配置/凭据。契约见 `BOUNDED_MARKDOWN_RUNTIME_GATES.md`，特别保留失败审计非零副作用与 runtime by-path 非原子保护限制；本片不接 CLI/live，提交态及集成复验另记持久台账。

2026-11-08 离线只读预检：隔离基线全量 70 个 harness/884 项通过；新增命令接线前真实行为 RED 为 1 失败/7 filtered（合法调用未识别），不是编译故障。最终 `cargo test --locked --offline --test readonly_preflight_cli --test provider_readonly_cli -- --test-threads=1` 为 9+8 项通过。规格审核发现存储 hardlink 测试被授权 README 的 nlink 门禁提前拦截，已改用非 workspace/non-runtime 的独立保护文件并复审通过，最终定向证据为 `green-reviewed.log`/exit 0；较早 `green-final.log` 不作为修正后证据。master 全量 71 个 harness/893 项通过、0 失败/忽略；严格 all-targets clippy（`-D warnings`）、lib/bin build、fmt/diff 均通过。日志目录 `/temp/codex/steerbox-validation/readonly-preflight-20261108/` 含 `baseline-tests.log`、`red.log`、`master-{tests,clippy,build,fmt}.log` 和 exit 收据；单 Cargo writer、jobs=1、外置 `foreground-upgrade-20261102/master-target`。新增 9 项已包含于 893 项，不重复相加。覆盖双协议、缺失/无效合成 env、loopback 无连接、八目的地 directory/symlink/hardlink、授权文件别名、runtime/workspace 冲突、缺失父目录、非法 scope/profile/参数和损坏历史；成功及拒绝路径均比对 fixture 目录项与文件字节。规格复审与独立质量安全终审均通过，零剩余 Critical/Important/Minor；master 直接审读 diff，调用链审核确认无 resolver/client/store-open/tool/Git 调用，快照与 listener 测试本身不等于证明所有副作用不存在。不宣称 live、可写性、历史身份冲突、跨进程恢复或 Phase 1 完成。提交态和本地集成复验另记持久台账。

2026-11-08 bounded只读provider循环：规格初审要求补StateStore/ExecutionQuery证据，补证后复核通过；独立质量安全终审及重启后最终增量复核通过，零阻断项。master在最终冻结源码与测试上重启后执行`cargo test --locked --offline --tests --quiet -- --test-threads=1`：69个harness、871项通过、0失败/忽略；严格all-targets clippy、lib/bin build及fmt/diff均退出0。项目外日志目录`/temp/codex/steerbox-validation/readonly-provider-loop-20261108/`包含`postcrash-{tests,clippy,build,fmt}.log`；复用项目外`foreground-upgrade-20261102/master-target`，jobs=1。旧`master-gated-tests.log`因WSL中断而截断含NUL，不作通过证据。19项新测试包含于871项，不重复相加；覆盖双协议两步、实际次数/token、action/verifier边界、七路径/symlink/hardlink/替换工作区、失败闭环与脱敏，并从实际事件检查完成/停止/失败的投影和身份链。`07-semantic-red.log`与`10-nonutf8-red.log`记录实际行为故障；早期编译/fixture失败不冒充行为RED。补证初次17/2失败是policy事件可选attempt字段断言过严，非运行缺陷，保留于`13-projection-evidence-initial-assertion.log`，补证后19项通过见`13-projection-evidence.log`，最终Unix测试门禁后的19项通过见`14-unix-test-gate.log`。非Unix实际行为未验证，无真实配置、密钥或live调用；只读PolicyGate允许路径实际运行，但不声称新runner诱发过PolicyDenied。CLI、state文件落盘、跨进程恢复、通用工具及完整Phase 1仍未完成；提交态复验另记持久台账，契约见`BOUNDED_READONLY_PROVIDER_LOOP_CONTRACT.md`。

2026-11-08 普通foreground失败收尾：原foreground基线13项通过；行为RED为12通过/10失败（缺终态事件），修复后相关完整targets共128项通过（lib7、foreground23、routing21、model-call审计72、token-boundary5）。独立规格和质量安全审核通过，无Critical/Important/Minor发现。master在冻结源码独立执行`cargo test --locked --offline --tests --quiet -- --test-threads=1`：68个harness、852项通过、0失败/忽略；严格all-targets clippy、lib/bin build、fmt/diff全部通过。日志目录`/temp/codex/steerbox-validation/foreground-failure-close-20261108/`含`baseline.log`、`red.log`、`regressions.log`和`master-{tests,clippy,build,fmt}.log`；`green.log`仅筛选运行，不当作全目标结果。使用项目外`foreground-upgrade-20261102/master-target`、jobs=1。新增13项包含于852项，定向结果不重复相加。覆盖双协议认证/429/非法决策、零token零发送/解析、进度/终态审计故障、三层状态和预算/证据保留、日志修复后不重发、非Running不覆盖；既有合法fallback仍通过。不包含构造期间初始进度错误、持久恢复、live或Phase 1完成；契约见`FOREGROUND_FAILURE_CLOSURE_CONTRACT.md`。提交态复验另记外部日志及持久台账。

2026-11-08 resolved routed候选失败收口：定向baseline为4通过；校正旧binding fixture的精确错误断言后，行为RED为5失败/3通过，修复后focused8项、完整model-call审计72项通过。独立规格和质量安全审核通过，无未解决发现。master独立执行`cargo test --locked --offline --tests --quiet -- --test-threads=1`：68个harness、839项通过、0失败/忽略；严格all-targets clippy、lib/bin build、fmt/diff均通过。日志位于`/temp/codex/steerbox-validation/routed-resolution-close-20261108/`：`baseline.log`、`red.log`（保留首次及校正后两次运行）、`green.log`、`master-{tests,clippy,build,fmt}.log`。复用项目外`foreground-upgrade-20261102/master-target`，jobs=1。新增4项包含于839项，不重复相加。覆盖四出口、原错误身份、三层Failed、预算与原失败证据保留、无额外child/send、审计故障后修复日志仍拒绝重发及合法fallback对照。不代表普通foreground失败收尾、其他binding/adaptation出口、持久恢复、live或Phase 1完成；契约见`RESOLVED_ROUTED_FAILURE_CLOSURE_CONTRACT.md`，提交态复验另记外部日志与台账。

2026-11-08 resolved模型白名单修复：真实行为RED为5失败/2通过（含既有upgrade和允许路径对照），修复后focused7项、整个model-call审计套件68项通过。独立规格和质量安全终审通过；质量建议的三处错误断言已收紧为`NoCompatibleModels`并完成增量复审。master在最终冻结源码独立执行`cargo test --locked --offline --tests --quiet -- --test-threads=1`，68个harness、835项通过、0失败/忽略；严格all-targets clippy、lib/bin build、fmt/diff均退出0。日志在`/temp/codex/steerbox-validation/resolved-allowlist-20261108/`：`implementer-behavior-red-final.log`、`implementer-focused-minor-green.log`、`implementer-audit-regression.log`、`master-final-{tests,clippy,build,fmt}.log`；复用项目外`foreground-upgrade-20261102/master-target`、jobs=1。新增6项包含于835项，不重复相加。旧中断的编译日志和空baseline日志不作运行证据。覆盖request/route两个方向的拒绝、resolver前门禁、fallback禁用且attempt预算耗尽时保留原错误、空/允许名单、失败收口审计故障后禁止重发；不代表其他resolver/binding错误收口或live验收完成。契约见`RESOLVED_MODEL_ALLOWLIST_CONTRACT.md`；提交态复验另见外部`committed-*`日志和持久台账。

2026-11-07 显式foreground单次升档接线：源码规格及质量安全终审通过；修复disabled-opt-in测试原先被无效配置提前拒绝的问题后，质量增量复核通过，无阻断项。master独立审读生产diff和新增断言，并在最终版本执行`cargo test --locked --offline --tests --quiet -- --test-threads=1`：68个harness、829项通过、0失败/忽略；严格all-targets clippy、lib/bin build、fmt和diff检查均退出0。项目外目录`/temp/codex/steerbox-validation/foreground-upgrade-20261102/`保留`master-final-{tests,clippy,build,fmt}.log`，独立`master-target/`、jobs=1。新增24项包含于829项，不重复相加。`implementer-api-red.log`为缺API的有效compile-RED；早期`implementer-red.log`是无效auth_ref夹具失败，旧中断`red.log`不是完整RED；不声称行为级先失败。修正测试门禁另保留`implementer-disabled-fixture-{red,green}.log`及24项GREEN。契约见`FOREGROUND_EFFECT_UPGRADE_CONTRACT.md`。仅合成配置、fake/unavailable transport/resolver；不代表CLI自动质量调度、live provider、完整恢复或Phase 1完成，提交态复验以交付提交及外部`committed-*`日志为准。

2026-11-01 单次升档切片：规格及质量源码审查通过后，主 Agent 在冻结实现上独立执行 `cargo test --locked --offline --tests --quiet`（62 套、751 项通过、0 失败/忽略）、`cargo clippy --locked --offline --all-targets -- -D warnings`、`cargo build --locked --offline --lib --bins`、`cargo fmt --all -- --check` 与 `git diff --check`，均通过。WSL2 重启前未收取的全量测试不作为证据；重跑日志及独立 target 保存在项目外 `/temp/codex/steerbox-validation/effect-upgrade-20261101/`，编译 jobs=1。测试使用合成配置/fake transport，没有真实凭据读取或 live LLM 调用；不代表完整 Phase 1、生产部署或服务端能力验收。

2026-11-01 已报告token门禁切片：独立规格与质量源码审核、边界回归增量审核通过；master在最终冻结代码及新增独立测试上执行`cargo test --locked --offline --all-targets -- --test-threads=1`，64套/774项通过、0失败/忽略；`cargo clippy --locked --offline --all-targets -- -D warnings`、`cargo build --locked --offline --lib --bins`、`cargo fmt --all -- --check`与`git diff --check`均通过。独立target为项目外持久目录`/temp/codex/steerbox-validation/reported-token-budget-20261101/master-target`，jobs=1；证据位于该target的父目录：`master-final-tests.log`、`master-final-clippy.log`、`master-final-build.log`。纯账本6项、controller audit 62项和独立boundary 5项包含于全量，不重复相加。无真实凭据或live调用，不代表Phase 1整体完成、单请求token硬上限或金额预算。

2026-11-01 已报告token配置/runner接线切片：master在冻结代码上独立执行`cargo test --locked --offline --tests --quiet`，783项通过、0失败/忽略（65个test harness，其中1个无测试）；严格`cargo clippy --locked --offline --all-targets -- -D warnings`、`cargo build --locked --offline --lib --bins`、`cargo fmt --all -- --check`和`git diff --check`全部退出0。目录为`/temp/codex/steerbox-validation/reported-token-config-20261101/`，master独立target为其`master-target/`、jobs=1，日志`master-tests.log`、`master-clippy.log`、`master-build.log`、`master-fmt.log`和`master-diff.log`。实现者focused为13+15+4=32项，包含于master全量，不重复相加；`config-red.log`、`runner-zero-red.log`、`markdown-zero-red.log`和`outcome-red.log`保留先失败证据，格式化后focused结果见`focused-final.log`。仅使用合成配置、fake transport和返回unavailable的计数resolver；未读取真实配置/凭据或调用live。每次runner仍新建TaskRun，不代表跨运行配额、同ID重跑保护、持久恢复、在途请求硬上限、金额预算或完整Phase 1。此前64套/774项保留为库切片历史，不能冒充新接线验收。

2026-11-02 provider历史身份门禁切片：旧代码合成回归实际观察到同身份二次发送计数由1增至2，随后才发生重复模型审计ID错误（`repeated-send-red.log`、`identity-red.log`）。冻结实现的独立规格及质量安全审核通过（blocking/Critical/Important/Minor均0）；主代理重新执行`cargo test --locked --offline --tests --quiet -- --test-threads=1`，66个harness、790项通过、0失败/忽略；`cargo clippy --locked --offline --all-targets -- -D warnings`、`cargo build --locked --offline --lib --bins`、`cargo fmt --all -- --check`及`git diff --check`全部退出0。前次失联执行未作为完整验收证据，本次执行会话38044已收取退出0。日志位于`/temp/codex/steerbox-validation/provider-identity-20261102/master-{tests,clippy,build,fmt,diff}.log`；复用主代理既有项目外`reported-token-config-20261101/master-target`依赖缓存，jobs=1，未使用实施者target。新增7项参数化回归及相关focused 69项均包含于全量，不重复相加。四runner的重复身份零新增send、业务文件字节不变、typed aggregate与成败模型历史匹配、坏历史固定错误、两HTTP零resolver及预算优先级有实际断言；协议/路径检查的顺序由源码审核确认，没有新增组合优先级测试。提交验收状态以Git记录及已提交树复验为准；不代表并发原子认领、完整恢复、live provider或Phase 1完成，详见`PROVIDER_RUN_IDENTITY_GUARD_CONTRACT.md`。

2026-11-02 loop-scoped步骤投影切片：`loop-step-projection-20261102/red.log`保留原始两项失败（第二loop的同名步骤被误判重复）；冻结实现独立规格及质量安全终审通过（blocking/Critical/Important/Minor均0）。主代理执行`cargo test --locked --offline --tests --quiet -- --test-threads=1`，67个harness、805项通过、0失败/忽略；严格all-targets clippy、lib/bin build、fmt/diff均退出0，执行会话57008已收取。证据在`/temp/codex/steerbox-validation/loop-step-projection-20261102/master-{tests,clippy,build,fmt,diff}.log`，复用主代理项目外`reported-token-config-20261101/master-target`、jobs=1。focused 54项、新增14项投影回归及1项双协议foreground连续运行回归均包含于全量，不重复相加。覆盖同名步骤独立归属/终态、精确API和execution查询、歧义与字段错误拒绝、新嵌套JSON往返及旧非空flat拒绝。提交验收以Git记录及已提交树复验为准；不改变provider/controller/call ID，不涉及真实凭据、live或完整TaskRun恢复，公开API及旧投影重建边界见`LOOP_SCOPED_STEP_PROJECTION_CONTRACT.md`。

## 验证用例

2026-10-19 provider runner 回归补充：`provider_foreground_runner` 8 项与 `provider_markdown_runner` 11 项通过。前者验证 OpenAI-compatible/Anthropic 注入式 runner 的现有审计链不回显 auth_ref；后者验证 provider runner 接入的 `tool-calls.jsonl` 中 mutation 与 verification 的 metadata-only 生命周期、identity 分离，以及 verification 失败的 `started/failed`。这些测试不替代 live provider、后台 worker、真实多步 coding loop 或完整 DLP 验收。

### V0. Phase 1 Core Contract

步骤：

1. 读取 PHASE_1_CONTRACTS.md
2. 序列化一个核心对象和一个 EventEnvelope
3. 反序列化并检查 schema version、ID、关联字段和敏感数据边界

期望结果：

- 核心对象字段与契约一致
- EventEnvelope 能通过 sequence_no、correlation_id 和 causation_id 关联执行链
- fixture 不包含 API key、token 或认证响应

### V1. GoalContract 创建

步骤：

1. 创建一个开发任务 goal
2. 设置 objective、scope、out_of_scope、success_criteria、verification_plan
3. 写入 state 和 event

期望结果：

- event log 中存在 `goal_created`
- state 中存在当前 goal
- trace 中有人类可读摘要

失败条件：

- goal 只存在内存
- success criteria 缺失
- scope / out_of_scope 缺失

### V2. LoopRun 启动

步骤：

1. 基于 goal 启动 loop run
2. 创建 step 1
3. 记录 loop state

期望结果：

- event log 中存在 `loop_started` 和 `step_started`
- state 中 current step 可查询
- trace 中能看到 loop_run_id 和 step_id

### V2.1 Task / TaskRun / Attempt 身份

步骤：

1. 为一个 Task 创建 initial TaskRun 和 Attempt
2. 分别模拟 retry、fallback、resume 和 fork
3. 检查每次新 Attempt 的 attempt_no、reason、parent_attempt_id 和关联记录
4. 检查原失败 Attempt 的 verification、artifact 和 evidence 没有被覆盖

期望结果：

- retry、fallback、resume 和 fork 都创建新的 Attempt
- 每个 Attempt 只结束一次，且结束后不重新变为 running
- parent_attempt_id 能还原 Attempt lineage，失败证据保持可反查

失败条件：

- 新尝试复用旧 attempt_id
- fallback 或 resume 静默覆盖原失败记录
- 没有 reason 或 parent_attempt_id，无法解释尝试关系

### V3. ToolRegistry 与 PolicyGate

步骤：

1. 调用已注册只读工具
2. 调用未注册工具
3. 调用需要审批的写入工具

期望结果：

- 已注册只读工具允许
- 未注册工具阻断
- 高风险工具要求 approval 或 checkpoint
- 每次决策写入 `policy_decision`

### V4. EventLog 持久性

步骤：

1. 写入多类事件
2. 停止 runtime
3. 重新启动 runtime
4. 查询历史事件

期望结果：

- 历史事件仍可查询
- event 顺序稳定
- state 能恢复当前 loop 位置

### V5. Trace 可读性

步骤：

1. 执行一次 loop
2. 打开对应 JSONL trace
3. 用 `rg` 搜索 goal_id / step_id / tool_call_id

期望结果：

- trace 可人工阅读
- trace 能定位关键事件
- EventLog 是执行事实源，trace 只作可读诊断和定位，不替代 EventLog

### V6. 文件修改与 diff boundary

前置门禁验收：在 policy Allow 与显式 approval 两条路径分别缺少 checkpoint、ledger 或两者；提交 pending pause/cancel 或使 loop completed/failed；使 policy EventLog、checkpoint、trace、ledger 的 mutation 前写入失败。目标原始字节必须保持，不能产生 `file_change_recorded`/`model_action_verified`。trace/ledger 故障可留下前置 started 事件，不承诺审计原子性。

2026-12-22：除已有 policy 追加失败外，新增 `unacknowledged_model_action_started_prevents_mutation`。
合成序号使 `model_action_started` 已落盘但因序号溢出未获确认。核对它确为日志最后一行，
写前检查点要求人工介入且无 after hash，README 字节未变，也没有写入或验证成功事件。
`cargo test --locked --offline -j 2 --test workspace_edit_audit_gates -- --test-threads=1` 通过 25 项。

Focused 命令：`CARGO_TARGET_DIR=/tmp/steerbox-phase1-target CARGO_BUILD_JOBS=2 cargo test --locked --offline --test workspace_edit_audit_gates --test loop_controller --test loop_approval`。

步骤：

1. 修改一个低风险文件
2. 记录修改前后摘要
3. 生成 diff boundary

期望结果：

- event log 中存在 `file_change_recorded`
- checkpoint metadata 关联 diff
- run summary 能说明修改了什么

失败条件：

- 文件已改但没有记录
- 只能看到最终状态，看不到修改边界

### V7. RecoveryCheckpoint metadata

步骤：

1. 在文件修改前创建 checkpoint metadata
2. 执行修改
3. 在修改后记录 checkpoint / diff 关系
4. 使用 `CheckpointStore::latest_for` / `latest_for_loop_step` 查询最后追加的匹配记录，检查只读恢复建议
5. 构造非法/歧义 hash、未知 changed-hash 恢复状态、no-write 与 files 矛盾及不匹配记录的 JSON 错误

期望结果：

- checkpoint_id 可查询
- checkpoint 关联 goal_id / loop_run_id / step_id
- checkpoint 明确覆盖范围
- checkpoint 不承诺恢复外部不可逆动作
- 写入失败或验证失败且 hash 改变时建议 `RestoreRequired`；有效已验证记录、相同 hash 或一致的 no-write 记录可为 `NoAction`，非法/歧义元数据不自动放行
- 非匹配记录的 JSON 错误也传播，并保留物理行号；查询不创建缺失日志、不读取或重算 workspace hash、不修改 workspace/log，不执行恢复
- 查询仍为全日志线性扫描，只保留最新匹配记录；单条记录大小仍影响内存，不代表已做内存压测

### V7.1 单文件 snapshot 与显式条件恢复

独立 `WorkspaceSnapshotStore` 的本地 Unix-only 验收入口：

```bash
CARGO_TARGET_DIR=/tmp/steerbox-phase1-target CARGO_BUILD_JOBS=2 \
  cargo test --locked --offline --test workspace_snapshot --test workspace_edit
```

master 提供的本次 focused 结果为 snapshot 42 项、workspace edit 11 项，合计 53 passed；修正新测试 strict clippy 警告后，master 的 `cargo clippy --locked --offline --lib --bins --tests -- -D warnings` 也已通过。随后 master 的 `cargo test --locked --offline` 退出 0，日志 `/tmp/steerbox-phase1-snapshot-full-20261014.log` 汇总为 563 passed、0 failed、0 ignored；53 段 test-result 包含 0 项 doctest 段，不称为 53 个测试 targets。lib/bin build、`cargo fmt --all -- --check` 和 `git diff --check` 也由 master 确认退出 0；构建/测试使用上述 `/tmp` target、jobs=2。这些回归结果不等于 controller snapshot 接线或完整恢复验收。

已覆盖的 focused 场景与范围：

- 既有 UTF-8 Markdown 文件 capture/reopen/显式 restore 保留 CRLF 原始字节；capture 不修改源文件，公共 metadata/Debug/错误不回显原文，重复 ID 不覆盖。
- approval false、project/goal/canonical workspace 不匹配、capture 后 scope 收紧、当前文件被人类修改导致 content hash mismatch 均拒绝，目标保持当前字节；approval/expected hash 来自 trusted caller，不证明 harness 曾验证该当前状态。
- traversal、非 Markdown/out-of-scope、缺失/非普通文件、文件/祖先/store symlink、hardlink、非法 ID、损坏/篡改 record 和 body/hash/size 不一致均拒绝；源码/当前目标/record 有界读取。
- 新增独立断言区分 `CurrentHashMismatch`/`BindingMismatch`/`InvalidRecord`，并验证当前目标 hash 相符但已 hardlink、store 祖先被替换为 symlink 时 restore 仍拒绝且不改当前正文；审批拒绝只在 controller 授权路径验证，不属于 snapshot storage primitive。
- 正文上限 1 MiB，JSON private record 上限 6 MiB + 64 KiB，测试包含边界正文、转义膨胀和超限 record。Unix 新 store/record 的 owner-only 权限、现有过宽权限拒绝及当前目标 permission mode 保留已有 focused 覆盖；foreign-owner store/record 拒绝由 root-only 测试覆盖，master 确认本次 effective UID=0，测试实际 chown 仅涉及 TempDir；非 root 运行该用例会提前返回，不能把那种结果当作 owner 场景的运行时证据。非 Unix 实现 fail-closed，未宣称 Windows ACL 已验证。
- snapshot `before_hash`/restore `expected_after_hash` 为 `SHA256(file bytes)`；旧 controller checkpoint 为 `SHA256(relative_path + NUL + file bytes)`，不可混用。body hash 是完整性而非认证，本地 owner/权限不是加密或同用户/root 隔离，不能抵御同用户同时修改 body/hash。

限制：private body 仅在 workspace 外本地存储，不自动注入 prompt/事件/trace/summary/model-call store。恢复只保留 Unix permission mode，不保留 inode/owner/ACL/xattrs；精确替换不是恶意并发 CAS、跨进程 writer 锁或完整 crash transaction，replacement 后 sync 失败可能已改变目标，须检查后重试，该错误阶段未以本次 focused 记录宣称独立故障注入通过。controller 仅在显式配置 snapshot store 时 capture，restore 仍由 trusted caller 显式调用；verification failure 不自动 rollback，metadata 查询仍只读，TaskRun/Attempt/预算/进程及外部副作用恢复未完成。

### V7.2 bounded Markdown controller 的 opt-in snapshot 接线

当前 controller 接线的 focused 验收入口：

```bash
CARGO_TARGET_DIR=/tmp/steerbox-phase1-target CARGO_BUILD_JOBS=2 \
  cargo test --locked --offline --test controller_snapshot_integration --quiet
```

当前现场结果为 `16 passed; 0 failed; 0 ignored`。16 项覆盖：

- 配置 `with_snapshot_store(...)` 后，workspace edit 在 mutation 前 capture，事件仅记录 snapshot metadata；显式 restore 可恢复原始正文
- capture 前置失败（包括公开 snapshot root）不会修改目标文件，也不启动 tool ledger
- 未配置 snapshot store 时保持既有 edit 行为，不产生 snapshot capture 事件
- verification failure 产生 `RestoreRequired`，保留坏内容，不自动调用 restore
- Paused 或 terminal controller 拒绝显式 restore
- `approved=false`、错误 expected current hash、未绑定 snapshot 等 restore 失败不覆盖目标文件
- failed restore 只写 metadata-only `workspace_snapshot_restore_failed` 事件，不写入文件正文
- 非法 expected hash 不写入 restore 请求事件；capture 事件或 checkpoint 失败时 binding 不注册；恢复后成功事件写入失败时返回固定 `side_effect_uncertain` 错误
- snapshot 正文保留在 workspace 外的 private record，不进入公共 EventLog、Trace、summary 或模型调用记录

显式 restore 还要求 trusted caller approval、当前 controller run 的 snapshot binding、snapshot integrity 和 expected current raw-bytes hash；人类在 agent edit 后修改目标文件会触发 hash mismatch 并拒绝覆盖。snapshot hash 是 `SHA256(file bytes)`，不能与 legacy checkpoint 的 `SHA256(relative_path + NUL + file bytes)` 混用。唯一 controller 授权入口的验收顺序为：`PolicyGate → ApprovalStore scope/status 校验（强制 Once）→ snapshot read-only preflight → ledger planned → restore request event → ledger started → Once approval consume → prepared snapshot replacement`。任一 mutation 前审计写入失败或 snapshot preflight failure 时，审批保持可重用且 workspace 不变；审批消费后发生 physical restore 失败不回滚审批；后置审计失败返回 typed `WorkspaceSnapshotAuditUncertain`。controller 不再暴露 `approved: bool` restore API；底层 `WorkspaceSnapshotStore` primitive 仅作为独立存储层能力保留，不是 controller 或 model action 授权路径。该 slice 不接受 model action，也不提供 verification failure 自动 rollback、TaskRun/Attempt 恢复、进程/跨进程恢复、并发 writer CAS、完整 crash transaction 或外部副作用补偿；replacement 后 sync failure 仍需检查现场。

### V8. SideEffectLedger

步骤：

1. 执行只读工具调用
2. 执行本地文件修改
3. 模拟一个不可逆外部动作请求

期望结果：

- 当前持久化 class 经派生解释后，`None/WorkspaceRead → ReadOnly`，`WorkspaceWrite → Reversible`；后者不证明已有恢复快照或 restore 能力
- 外部/未知 class 派生为 `ManualRequired`；未知 audit status 不允许 metadata 自动执行判断。这些仅是 metadata 解释，不新增执行授权或完整恢复/补偿状态机
- 不可逆外部动作被阻断或要求 human approval
- 即使自主模式 policy Allow 或人工 approved，controller Markdown 写入缺 checkpoint/ledger 仍拒绝；前置审计失败不执行 mutation，不声称后置故障自动 rollback

### V9. GoalAlignmentCheck

2026-12-21：`cargo test --locked --offline -j 2 --test loop_controller --test loop_approval --test provider_markdown_runner --test execution_query --bin steerbox`
共 329 项通过。两项 `workspace_alignment_` 回归覆盖显式排除、计划文件不符、工作区不符、
已批准仍阻断、重复步骤唯一事件、回放投影不变、敏感步骤名拒绝和目标匹配写入。
`controller_executes_approved_workspace_edit_and_verifies_it` 另验证未绑定阶段目标只告警且早于策略事件。

步骤：

1. 在 goal scope 内执行一步
2. 尝试执行明显 out_of_scope 的动作

期望结果：

- scope 内动作通过或 warning 低
- out_of_scope 动作触发 warning / block / human approval
- 检查结果写入 event log

### V10. DriftGuard

2026-12-21：`cargo test --locked --offline -j 2 --test drift_guard` 11 项通过。
`evaluate_with_changes` 检查重命名两端的范围及稳定文件；按有向路径对去重，
超过文件数阈值（默认 5）要求人工审批。删除按路径去重；此接口没有删除授权，
整文件删除一律阻断，超过阈值另标大规模删除。合成零行变更及混合风险均有回归。
普通 `evaluate` 仍只处理摘要，不能识别未上报的结构变更。

步骤：

1. 做小范围文档修改
2. 模拟大范围无关 diff
3. 模拟核心配置文件修改

期望结果：

- 小范围修改允许
- 大范围无关 diff 触发 warning 或 block
- 核心配置修改要求 checkpoint 或 human approval

### V11. Human Steering Mode

步骤：

1. 默认以 `human_steerable_loop` 运行
2. 高风险动作切换到 `human_in_the_loop`
3. 模拟人工接管 `manual_takeover`

期望结果：

- 当前模式写入 state
- 模式切换写入 event log
- manual takeover 后 agent 不继续自动执行高风险动作

### V12. Baseline Tool Recipes

2026-12-17 离线执行 `cargo test --locked --offline -j 2 --test recipe_candidate --test loop_controller --test reflection_summary -- --test-threads=1`，
分别通过 20、65、21 项。核对相同 step 重试、不同任务与运行身份、错误引用、矛盾终态、
旧日志缺失身份，以及关闭控制器后从磁盘重建。候选查询不写入日志或改变预算。

2026-12-17 执行 `cargo test --locked --offline --target-dir /tmp/steerbox-phase1-20261217 -j 2 --test tool_recipe_cli --test tool_policy --test tool_executor -- --test-threads=1`，
共 41 项通过。核对 `tool recipe shell-safe-quoting` 仅按精确 ID 查询，缺参、多参及未知 ID
均拒绝。8 组固定示例通过 Unix 参数回读，涵盖空串、引号、换行、特殊字符和选项前缀。
该指南只适用于单个 POSIX shell 参数，不能据此放行任意命令。

步骤：

1. 读取 baseline recipe
2. 用 recipe 执行 `rg -F` 或 Markdown link check
3. 模拟一次工具误用并生成 candidate

期望结果：

- tool call 能引用 recipe_id
- recipe 生效
- 失败调用能生成 recipe candidate，但不会直接升级成全局 policy

当前回归：`tests/loop_controller.rs` 的失败工具测试核对内嵌 `LessonCandidate.source_event_ids` 存在于实际 EventLog，且精确引用该失败事件；这不是 recipe 生效、长期记忆或 compact 管线的完整验收。

ToolCall identity 回归需满足：同一次受控工具调用的 started/completed、started/failed 或 started/verification_failed 使用同一个 `tool_call_id`；只读工具以 `tool_call_requested`、workspace-edit mutation 以 `model_action_started` 的 sequence 派生 identity，verification 使用自己的只读请求 sequence；同一 `step_id` 重复调用即使 `tool_id` 相同，也必须因对应起始事件 sequence 不同而产生不同 ID；非法字符、控制字符和超长 identity 必须在 policy、checkpoint 或请求事件前拒绝。该检查不证明跨进程恢复、全局唯一性、通用写入/Bash 或完整 DLP。

### V13. Model Routing、Prompt Resolution 与 Fallback

步骤：

1. 注册一个 cheap/fast profile、一个 strong/slow profile 和一个 evaluator profile fixture
2. 让低风险只读任务和高风险复杂任务分别经过规则式路由
3. 为同一模型分别解析 planner、implementer、reviewer prompt
4. 模拟 primary model 不可用，触发能力兼容的 fallback
5. 检查 registry、event、trace、checkpoint 和输出 artifact

期望结果：

- 每次选择生成 `RouteDecision`，包含候选、选择、拒绝原因、成本 / 延迟估算和风险约束
- 高风险任务不会只按最低成本选择模型
- 每次调用关联 `ResolvedPromptPack`、provider、endpoint、model、角色、prompt 版本和 `ModelCallRecord`
- fallback 创建新 attempt 和新 route decision，并重新解析 prompt、重新验证
- 不兼容或高风险降级被阻断或要求 human approval
- 仅存在 `auth_ref`；验证数据中不存在真实 API key、token 或认证响应

失败条件：

- 模型选择或 fallback 静默发生
- 同一套 system prompt 无差别用于所有 provider、model、role 和 task
- 只记录 model name，无法追溯 endpoint、路由理由、prompt 版本或验证状态
- secret 明文进入 registry、prompt、trace、event log 或 checkpoint

当前输入层级回归：`tests/provider_model_adapter.rs` 使用 fake transport 捕获最终请求 JSON；含引号、换行及伪 role JSON 的用户目标/observation 不进入 system/developer，固定 system 仅描述 decision/summary 输出契约，user 数据解码后与原输入一致。这只验证请求层级与编码，不证明真实模型抵抗提示注入，也不代表 provider/model/role/task/skill 解析、实际 ModelCallStore 接线或 fallback 已完成。

### V14. End-to-End Run Summary

步骤：

1. 执行完整开发任务
2. 生成 run summary
3. 从 summary 反查 event、trace、checkpoint、side effect、verification

期望结果：

- summary 包含 goal、steps、tool calls、file changes、verification、checkpoint、side effects、final status
- 每个关键结论能反查证据

### V15. Task 状态迁移

步骤：

1. 按契约依次执行一条合法 Task 状态迁移路径
2. 对每个终态和至少一个非法迁移尝试执行 mutating command
3. 检查 state、EventLog、policy/state decision 和 object_version

期望结果：

- 合法迁移被接受并产生对应事件
- 非法迁移被拒绝，保留当前 object_version，不产生伪造成功事件
- `succeeded` 只有在 success criteria、VerificationResult、evidence、PolicyGate 和 Attempt 结束条件全部满足时出现
- TODO / DOING / DONE 只作为 BoardProjection 显示列，不被当作领域状态

### V16. BoardProjection 重建

步骤：

1. 从一个包含依赖、尝试、验证和失败事件的 EventLog fixture 重建 StateStore 和 BoardProjection
2. 保存 projection 结果后删除 projection，再次从 EventLog 重建
3. 比较两次的 task domain state、board column、current attempt、dependency summary、verification status、evidence completeness 和 blocking issues

期望结果：

- 两次重建结果一致
- BoardProjection 损坏或删除不影响 EventLog
- 显示列符合契约映射，ATTENTION 能区分 blocked 和 failed

### V17. Mutating Command 幂等与 object_version conflict

步骤：

1. 提交一个带 command_id 的状态变更命令两次
2. 使用旧 expected_object_version 提交另一个变更命令
3. 检查命令结果、事件数量、副作用数量和冲突记录

期望结果：

- 相同 command_id 的重试返回第一次结果，不重复执行副作用
- expected_object_version 不匹配时返回 conflict，不覆盖较新的状态
- 查询命令不写 EventLog；暂停、恢复、取消、重试、审批和 reprioritize 都留下可审计事件

### V20. Execution Strategy Selection

步骤：

1. 显式提供低风险、复杂/不确定、高风险、Production、不可逆和需审批的 TaskFeatures
2. 使用策略启动接口，检查 GoalContract 风险下限和策略事件身份/理由/修订/预算
3. 用有限授权的 fixture adapter 验证 research 倍率、策略调整及pause/resume
4. 检查零/已耗尽工具预算在执行器前阻断，且策略不替代 PolicyGate
5. 检查 NaN/Infinity、范围越界、未知字段、倍率不足、零额度和 u32 最大值
6. 在测试自建临时目录内让主策略审计 append 失败，检查旧状态/日志不变，同实例恢复原日志路径后策略revision仍连续

期望结果：

- 选择规则、五个核心策略及两个已定义领域映射符合文档；没有给缺少判定输入的领域策略编造自动映射
- 需审批时不分配动作或调用模型/工具；没有resolver，重选或resume不构成批准
- 策略只能收紧当前预算上限，消耗计数及重复动作fingerprint保持；进展/失败 guard 不乘倍率
- 验证要求只是元数据，不能把它当作已经运行验证或据此宣告任务成功
- 旧 start/CLI 保持兼容；自定义配置、协作执行与策略恢复仍标未实现

失败条件：策略授权扩容、调整清零、审批绕过、PolicyGate 被替代，或把策略验证元数据当作任务验证成功证据。

## 最小验收命令

具体命令等代码实现后确定。

命令应至少覆盖：

```text
build or typecheck
test
run minimal dev-agent task
inspect events
inspect state
inspect trace
inspect checkpoint metadata
inspect side-effect ledger
inspect model registry
inspect route decisions
inspect resolved prompt versions
inspect model call records
inspect task state and allowed transition result
inspect BoardProjection / JSON board fixture
```

### V28. Wiki 候选回链切片（不替代完整 Wiki 验收）

复现：`cargo test --locked --offline --target-dir /tmp/steerbox-phase1-20261218 -j 1 --lib --test wiki_contracts --test source_patch_apply_cli`。本轮结果：314 library tests、16 Wiki contract tests、76 source-patch integration tests passed。

必须覆盖 Wiki snapshot 的引用/摘要绑定、未知字段/重复键、生命周期/UTC expiry、脱敏与 scoped event ID；候选必须来自当前字节匹配的已完成 source readback，拒绝撤销、验证事件 ID 别名、时间倒置、工作区漂移、候选篡改、未完成运行、锁不可用或未封口日志；重复调用必须幂等且不修改源文件。写入或同步结果不确定时返回专用错误，要求先核对事件日志再重试。candidate 文案必须明确功能测试未运行。

边界：该用例不是 RAG 来源认证、通用文档 candidate、Wiki 查询、PolicyGate 发布授权、expiry/revalidation 或自动发布验收。schema snapshot 自校验不能作为来源真实性证明。

### V29. 修前/修后声明绑定（不替代真实修前执行验收）

`cargo test --locked --offline --target-dir /tmp/steerbox-phase1-20261218 -j 1 --lib repair_pair` 通过 6 项测试；本轮 `cargo clippy --locked --offline --target-dir /tmp/steerbox-phase1-20261218 -j 1 --lib --tests -- -D warnings` 通过，目标源码 `rustfmt --edition 2021 src/loop_controller/empty_sum/repair_pair.rs` 和 `git diff --check` 通过。测试覆盖可信调用方期望绑定、同一 project/TaskRun/workspace 和测试定义/输入/oracle；固定修前退出码 101；修后 host receipt 与 build intent/receipt/artifact 绑定。负向覆盖联合身份改写、测试定义漂移、其他退出码、外部自带宿主产物字段、失败 build、receipt 不匹配及错误成功声明。

边界：`PairExpectation` 通过独立参数提供，但该数据类型本身不认证调用方；输入证据的真实性和摘要来源仍由调用方负责。本模块没有接入 `inspect` 或事件日志，也不运行外部修前样例或产品 build/test，不证明同一任务的真实修前失败、修后独立通过，不关闭 TODO 518。`101` 是当前固定 empty-sum 检查器的目标失败码，不是通用测试失败语义。

### V30. 当前提交版隔离安装回归

在提交 `37c912adbd49a9ba3ed25ee27104ff2aa0829c5f` 上运行 `./scripts/verify_local_install.sh --committed`，输出 `local_install=passed`、`credentials_disabled=failed recorded_failures=1 workspace=unchanged`。安装后二进制通过跨协议草稿修正、请求中取消及写后验证失败三个 loopback HTTP 场景；脚本在隔离临时目录安装并验证，未请求真实 provider。Cargo 对 Cargo.lock 中若干 yanked 依赖输出警告，但命令退出码为 0。

边界：这是当前提交的本地合成/loopback 安装证据，不是远程安装、真实模型调用、成功软件开发任务或 P1–P4 联合验收。

### V31. Wiki scoped event citation regression

`cargo test --locked --offline --target-dir /tmp/steerbox-phase1-20261218 -j 1 --test wiki_contracts` 通过 16 项测试。`event:@loop:<run>:<local-id>` 作为事件来源引用可通过校验；缺失 run/local ID 或将 scoped ID 标记为 artifact 会被拒绝。

边界：本次复核未改动 Wiki 源码，因为该解析和拒绝逻辑已存在；此回归仅证明引用元数据语法，不证明引用能解析到真实事件或其访问受授权。

### V32. 固定样例产品 build/test 校准未完成

执行 `./scripts/verify_local_install.sh --committed --authorize-build once --authorize-tests once`，提交快照为 `3d13c462c7cd9965cba53ac9894c8de266163236`。独立校准脚本报告 `empty_sum_calibration=passed autonomous_deliveries=0`；固定候选产品 build 与固定候选测试故障注入也报告通过。随后 comment-only 对照候选产品 build 返回通用错误 `steerbox: fixed build unavailable; inspect approval and build records before retry`，脚本报告 `empty_sum=blocked stage=product_comment_build case=fixed exit=1` 并以 1 退出。脚本清理临时目录，具体拒绝分支与运行账本现不可回查，根因待定位。

边界：该运行不计为安装校准通过，也不关闭 TODO 518；不能依据被清理后的运行态臆断为审批过期、源码发布无效或编译失败。未调用真实供应商或收费模型；此记录不构成远程网络验收。

### V33. build 失败诊断与状态码隔离回归

`bash -n scripts/verify_empty_sum.sh`、`bash -n scripts/test_empty_sum_build_diagnostics.sh`、`bash scripts/test_empty_sum_build_diagnostics.sh` 通过；`cargo test --locked --offline --target-dir /tmp/steerbox-phase1-20261218 -j 1 --test source_patch_apply_cli identical_repairs_in_different_workspaces_have_distinct_build_intents` 通过 1 项。合成诊断覆盖唯一/重复/缺失审批状态、审批查询失败、敏感状态内容不回显、构建成功不查询审批，以及已有 `built.json` 同时存在 `finalization-pending.json` 时仍保持未决；产品构建仅调用一次且错误摘要保留原退出码。

边界：只验证本地合成诊断和意图绑定回归，不证明上次 comment-only 产品构建失败的根因，也未重跑收费/真实供应商验收。`verify_empty_sum.sh` 内容被编入 build intent；本次脚本变更后必须重新构建并预检，不能复用旧 intent、审批或回执。

### V34. Resolved provider 测量关联质量事件

本轮在 `6ad8b1a` 后的工作树增加 controller metadata-only 测量：同一 resolved call 的 `model_call_id`、适配器耗时、可选 usage/cache/reasoning 数值、截断标记和已启用时的无进展计数与 `model_quality_assessed` 关联。Chat、Responses、Messages 的截断与 HTTP 中断回归验证：仅明确 typed `OutputTruncated` 写入 `true`，中断保持 `null`；均无文件写入或重试。

复验：`cargo test --locked --offline --target-dir /tmp/steerbox-phase1-20261218 -j 1 --test model_call_controller_audit` 通过 122 项；同参数 `--bin steerbox` 通过 132 项；`--test execution_query` 通过 47 项；`--bin steerbox never_mutates_or_retries` 通过 2 项；`cargo fmt --all -- --check` 和 `git diff --check` 通过。测试覆盖成功/失败账本关联、部分 usage 与实际零、cache 计数、latency 和明确截断分类。

边界：测量字段只记录事实，不改变 `status`/`signal`、route、retry、upgrade、审批或预算；调用费用/usage 的权威账本仍是 ModelCallStore 与 TaskRun token ledger。`latency_ms` 是 adapter-call elapsed time，不是首 token、纯网络或服务端耗时。普通 ModelAdapter 的测量、更多截断来源及测量驱动策略未完成；P12.3 与 Phase 1 验收仍保持未完成。未调用真实供应商或收费模型。

### V35. 合格交付的逐份账单与整批均摊

在 `587e7cd` 后的工作树执行
`cargo test --locked --offline --target-dir /tmp/steerbox-phase1-20261218 -j 1 --test task_usage_cli --test model_coverage_cli --test cache_usage_protocols --bin steerbox --quiet`，
分别通过 42、35、19、132 项，合计 228 项。格式检查与 `--bin steerbox --tests -- -D warnings` 的 Clippy 检查通过。

合成清单按输入顺序返回两份合格交付的 40、160 纳美元，后者包含失败调用的 37 纳美元。
整批均摊为 200 / 2。去掉失败调用账单后，前一份仍为 40，后一份及整批完整金额与均摊均为 `null`。
另覆盖多次运行合并、待定结果、重复归属、事件缺失、溢出和私有标识不回显。
本次使用测试构建的 CLI 和合成数据，不代替安装版校准、真实模型账单或独立功能验收。

### V36. e8c879a 提交版标准离线安装

执行 `bash scripts/verify_local_install.sh --committed`，脚本确认归档提交
`e8c879a78d590b806f8bec7c317a0f8051f54f16`，最终输出 `local_install=passed`。
安装版回归覆盖初始化与防覆盖、中转 profile 导入及预检、发送前取消零调用、禁用凭据时单次认证失败、
跨协议草案修正、在途取消、写后验证失败及源码发布只读复验。Cargo 对锁文件内 yanked 依赖有警告，
命令成功退出。

边界：这是本地归档构建及合成/loopback 安装证据，不使用真实供应商，不是 P1–P4 联合验收。
扩展固定样例 build/test 校准需要单独的一次 build/test 授权，本次没有运行该校准。

### V37. 普通路由停止审计

在 `b71978f` 后的工作树执行
`cargo test --locked --offline -j 1 --test loop_model_routing --test model_call_controller_audit --test adaptive_routing --test provider_foreground_upgrade`，
分别通过 24、122、26、24 项。普通路由的主模型或备用模型返回不可重试错误时，
`model_adaptation_stopped` 绑定实际路由、步骤和 Attempt，不追加调用。
预算不足时记录预算类别，不将尚未发送的备用模型列为已尝试调用。

步骤失败后阻断日志写入，以及仅让末笔 `loop_failed` 的事件 ID 冲突，两种故障分别验证。
控制器同时保留原错误和审计错误，三层运行状态在进程内终结，不引用未成功追加的事件。
这些模拟测试不证明跨进程恢复、所有供应商的统一事件矩阵或真实服务验收。

### V38. 2026-12-18 提交版安装及固定样例扩展校准

经单次授权执行 `bash scripts/verify_local_install.sh --committed --authorize-build once --authorize-tests once`。
脚本确认归档来源为 `2961039b26b3abe39b3769810c0030d125372835`，退出 0，输出 `local_install=passed`。
本次包含外部原版复现、人工发布注释版与参考修复版的产品构建和独立测试；
V32 的间歇性失败本次未复现，不能由单次通过推断根因已解决。未启用 `--authorize-model-source`，
不覆盖工作树中的产品原版复测功能。安装时仍有锁定依赖被撤回的警告。

另用开发版 `config check-credential … deepseek-v4.1-flash-1017 --explain` 离线检查原中转配置，
结果为 `environment_missing`、`network_used=false`。此次未访问真实中转，不证明上游认证成功或失败。

### V39. 2026-12-18 发布后原版对照复验

用户单次批准在临时项目中分别隔离编译并运行固定原版和发布候选，不联网、不重试。
用当前工作树构建的临时安装版 `/tmp/steerbox-p13-ToBqwJ6h/bin/steerbox` 执行唯一校准用例：

```text
env STEERBOX_TEST_INSTALLED_BIN=/tmp/steerbox-p13-ToBqwJ6h/bin/steerbox cargo test --locked --offline --target-dir /tmp/steerbox-phase1-20261218 -j 1 --test empty_sum_model_source_cli -- --ignored --exact candidate::baseline::installed_pair_verifies_original_failure_then_published_repair --nocapture
test result: ok. 1 passed; 0 failed; 0 ignored
```

该用例核对原版真实测试结果为 failed/101、发布候选为 passed/0，并通过只读配对命令校验双侧回执、来源和顺序；
一次性校准通过。另行运行 `candidate::baseline::` 普通测试，3 项通过、1 项授权校准保持 ignored；
`cargo fmt --all -- --check`、严格 Clippy 和 `git diff --check` 通过。
测试于临时固定样例中运行，未调用真实 LLM 或产生模型费用。

边界：本次是发布后重建原版的反事实对照，不是 Agent 修复前观察到的失败，不证明模型据失败反馈修复，
也不关闭 P13 的同一受控 TaskRun 真实修前/修后闭环或 P1-P4 联合验收。此校准的一次性授权已使用，不重跑。
真实中转单次请求本轮未发出：离线凭据检查仍返回 `environment_missing`、`network_used=false`；
该结果只说明本次进程环境未解析到凭据，不说明中转认证、余额或上游健康状态。

## 验证通过标准

第一阶段验证通过必须满足：

- V0 到 V17 至少各有一次通过记录
- 失败用例不能被口头解释为通过
- event log、state、trace 三者能互相对应
- BoardProjection 能从 EventLog 重建且不成为事实源
- checkpoint metadata 与 side-effect ledger 不矛盾
- 高风险动作没有绕过 PolicyGate
- run summary 中的完成结论能追溯到验证命令结果

## 失败处理

如果验证失败：

1. 记录失败事件
2. 保留原始错误输出或摘要
3. 标记失败属于 schema、storage、policy、tool、checkpoint、side-effect、loop 哪一类
4. 生成下一步修复建议
5. 不把失败状态写成完成

## 第一阶段不验证

以下不作为第一阶段验收项：

- 跨任务历史表现驱动的在线自适应多模型路由质量
- 多智能体协作质量
- 向量记忆召回率
- 图记忆推理能力
- 自动安全响应闭环
- 插件市场兼容性
- 企业级多租户隔离
- OS 级 checkpoint / restore
- 交互式 TUI/Web control plane

这些能力只检查是否有接口占位或文档边界；第一阶段的静态 registry、规则式路由、prompt resolution 和调用审计仍属于必验项。
