# 崩溃恢复：当前证据与实施边界

## 无预保存的冷启动报告（2026-12-16）

`steerbox recovery report <config.json> [--heartbeat-timeout-ms 60000]` 不依赖人工保存的恢复输入。
指定幸存的项目配置，先保留现场，尽量在旧写入者已停止时运行。不要先初始化或清理目录。
输出单个 JSON；0 表示本次检查未发现需复核项，2 表示报告中有待复核项，1 表示参数、配置或输出错误。
新建项目没有事件同样返回 2，不能据此判断发生了崩溃。

| 观察来源 | 如何判断 |
|---|---|
| `sources`、`loops` | 只从完整、可重建的事件历史投影。序号对应投影最后处理的位置；最近观察到的 Attempt 不保证仍在执行。旧 running 的存活状态未知。状态缺失或冲突不覆盖原件。 |
| `task_runs` | 仅投影显式生命周期事件，列出脱敏任务、run、当前和父尝试引用、两层状态、对象版本及预算。非成功 run 需复核。空数组不证明没有任务。心跳不授予恢复权限，存活状态仍为 unknown。 |
| `commands`、`approvals` | 分别保留每个命令和请求的末次记录。已应用的暂停、取消、接管也提示复核，不推断当前控制权。消费不等于动作成功，过期判断不修改审批。 |
| `agents` | 按委托任务而非 TaskRun 展示阶段、暂停、等待与心跳超时。默认 60 秒，`lost` 不证明已退出。不得据此重新派单。 |
| `models` | 按 TaskRun 对照调用起止事件及成功、失败日志；缺少记录或终态必须核查。任一模型日志不可读、事件完整时，`status=unavailable` 下的 `started_calls` 仅为启动事件条数，不推算已送达次数、缺失记录或用量。`actual_cost=unknown` 不表示免费。 |
| `actions` | 分开显示工具和副作用行数、未决引用。核对工具事件和账本所属的项目、目标、任务和循环；另查 Markdown、源码编辑的同一循环、目标、工具和步骤的写入证据，不能据此确认磁盘现状。 |

`actions.recovery_alerts` 按事件顺序保留 `workspace_recovery_required`、
`side_effect_uncertain` 和 `workspace_snapshot_restore_approval_consume_uncertain` 的类别、
序号及脱敏循环和任务运行引用。事件无法读取或解码时为 `null`，未观察到以上事件时为 `[]`。
只要有记录就要求复核，即使循环已完成或副作用账本缺失。它表示历史风险，不推断风险仍在，
也不把后续完成事件当作人工确认。

配置和状态各小于 2 MiB，事件小于 16 MiB，各辅助 JSONL 小于 4 MiB，监测快照最多 8 MiB。
每份 JSONL 最多 10000 条，每条含换行最多 1 MiB。来源丢失、损坏、超限分开报告。
损坏来源不提取部分结果；独立来源仍检查。空数组不能单独作为没有操作的证明，须同时看来源状态。
引用是稳定的 SHA-256 摘要，可关联，不保证无法猜测原 ID。超时和过期可能随时间变化。

**限制**：只做诊断，不形成跨文件原子快照，不核查全部检查点、工作区、外部账单、租约及通知。
未覆盖的事件不参与全部判断。报告不会执行、续费、转交权限或重新派单。没有落到持久介质的数据不能从报告找回。
如仅派生状态缺失，确认无活动写入者后再评估下文的显式重建，不能用重建替代接管。

## 任务预算与调用核对（2026-12-22）

每个 `task_runs[]` 的 `budget` 是事件重建的次数预算；`reported_token_budget` 未启用时为
`null`，启用时显示上限、已知输入、输出、总量、结算记录数及阻断原因。修复任务可以继承父任务
的已结算用量，但 `model_accounting.charged_calls` 只数本任务的本地扣账，不代表请求实际送达。

| 任务级 `model_accounting` | 解释 |
|---|---|
| `without_start` | 有扣账但没有同一项目、目标、循环、任务运行、尝试和调用的后续启动事件。 |
| `without_settlement` | 启用 token 预算后未匹配结算的扣账数；未启用时为 `null`。 |
| `without_evidence` | 两份模型账本都可核对时，没有对应成功或失败记录的扣账数。文件缺失视为空账本，损坏、不可用或整体冲突时为 `null`。 |
| `conflict` | 本地扣账链存在冲突，例如启动属于其他尝试、启动上限与任务不符、同一任务的结算顺序与启动顺序不符，或有效账本与结算的输入、输出用量不分别相等。无效账本不用于判定用量矛盾。 |
| `review_required` | 仅指该任务的模型对账，含模型终态缺失或预算阻断。还须看顶层复核标记、模型状态和其他来源；不是续跑授权。 |

若本地扣账次数与重建的 `budget.model_calls_used` 不符，或 Attempt 首次调用与该次尝试已声明的
路由或提示包不一致，也标记冲突。后续步骤可以更换提示包。启用 token 限额后，按调用顺序累计
继承用量和已知结算；即使结算晚于下一次启动，也检查后续调用前是否还有余额。最后一次结算
可以超额，但不能在已经耗尽时再发一次。缺失用量不等于零费用，不凭此诊断授权重试。

缺口计数可能重叠，不可相加估算请求数或费用。
`cargo test --locked --offline -j 2 --test recovery_report_cli` 覆盖跨尝试、父用量继承、缺终态、
同总量但输入输出互换、单侧日志损坏，以及两个新进程重复诊断后现场不变。

## 源码提案断点核对

先保留原目录和运行历史，停止旧写入者，运行上面的冷启动报告。仅在指定的私有提案目录额外执行
`steerbox recovery compare-proposal <events.jsonl> <loop_run_id> <task_run_id> <proposal-dir> [authorization_sha256]`。
此操作只读，不创建运行文件，不读供应商凭据，不更新投影或续跑。建议同时核对原授权摘要。

| 观察 | 处理 |
|---|---|
| 无私有文件、残缺 JSON、目录权限或身份冲突 | 退出 1。保留现场，不从部分文件拼补提案。若只有请求开始事件，费用未知。 |
| `pending_only` | 退出 2。暂存名存在不等于写完。若无暂存回执，`content_match=null`，不能确认归属。 |
| `dual_name` | 退出 2。只接受同一普通文件的精确两个名称，可能在发布过程中中断，不自动删除任何一方。 |
| `final_only` | 仅在内容、字节数、循环完成记录以及可选的原授权核对通过时退出 0，否则复核或拒绝。 |

检查项目、目标、任务、循环、Attempt 和顺序调用的起止 ID。合法报告始终标明 `delivery_confirmed=false`、
`resume_authorized=false`。即便退出 0，也不证明 CLI 曾成功返回、外部实际账单已确认、工作区版本仍匹配或测试已通过。
从收到网络响应到同步暂存前仍可能丢失内存内容；暂存后、回执前可能有字节而无归属证据。不可自动请求补发。

## 无预警停机后的恢复要求（2026-12-16）

按宿主蓝屏、WSL 虚拟机和全部进程同时消失设计。不能依靠退出回调、最后一次手工保存、
旧会话句柄或 `/tmp`。目标是恢复已确认的工作和下一步决策依据，不是还原进程内存。
以下为验收要求；当前已有的切片不能合并推断为自动续跑。

1. **确认前持久化**：接单、派单、暂停、审批消费与有副作用操作的意图必须先持久化再确认。
   记录稳定任务和 Attempt 身份、目标及计划版本、所需输入引用、预算、操作 ID 和依赖。
   结果和通知分开记录；主代理未确认的通知可按 ID 去重补发，不重做已交付工作。
2. **冷启动先只读**：按持久任务清单核对事件、审批、命令、模型用量、工作区和子任务。
   分别报告最后确认点、未决操作、证据缺口和下一步。旧 Running、心跳超时及句柄丢失均不证明执行结果。
   监测程序只唤醒主代理，子任务由主代理核对后领取、等待或重新分配。
3. **恢复不扩权**：人工暂停、取消、接管、待审批和过期授权在重启后仍有效或继续阻断。
   已消费的一次批准不得复用。请求可能已发出而账单未知时保留预算占用，不能计零或自动重发。
   只有确认旧执行者失去写权限、输入和版本仍有效、预算及权限允许，才以关联的新 Attempt 继续。
4. **故障演练分层**：先在合成任务的意图、消费、启动、产物写入、终态和通知确认之间逐点中断，
   用全新进程重复检查，验证无重复写入、收费请求、审批消费或派单。再在获准的可丢弃虚拟机中
   进行非正常关机和重启，使用故障域外的确认记录比对丢失与重复情况。磁盘损坏另测异地备份还原。

已有 [事件重开测试](../tests/event_log_recovery.rs) 和 [状态重建测试](../tests/recovery_rebuild_cli.rs)。
`recovery rebuild-state <config> --apply` 只能重建缺失或与历史前缀严格匹配的派生状态，
明确返回 `execution_resumed=false`。检查发现坏尾或冲突时保留原件，不将恢复检查当成授权。
**未验收**：无预保存的统一任务对账、自动接管、宿主掉电与存储损坏恢复。下文按原日期保留历史证据。

2026-11-23 RI1 增量（基线 `c25aea4`）：私有恢复输入可由宿主显式捕获、保存、
重载并评估来源一致性，含 TaskRun/Attempt、预算/token、tracker 与策略版本。
独立规格/质量审核及隔离树 1325 项全量测试通过；合同、限制与实测见
`RECOVERY_INPUT_CONTRACT.md` 和 `PHASE_1_VALIDATION_PLAN.md`。
这不是 StateStore 投影字段的扩展，也不是恢复授权；无定时/默认采集、恢复 CLI、
自动续跑或 mutation 重发，未补齐跨 store joins、持久 snapshot binding 或审批/命令游标。
下列 2026-11-22 各 store 的历史核查边界仍保留，不能用 RI1 覆盖其未实现能力。

核查日期：2026-11-22。Workspace editor W1 基线 `c7df098`，限定普通文件安全替换切片已验证；
Snapshot SS1 基线 `4586e5f`，限定安全磁盘 I/O 已通过独立审核与隔离树全量验证，合同见 `WORKSPACE_SNAPSHOT_IO.md`；
StateStore S1 基线 `ac0070c`，限定普通文件安全读/原子替换切片已验证；
只读恢复检查 RDI1 基线 `75cdb2e`，事件/State 诊断切片已实现；
RDI2 基线 `73886fe`，显式工具/副作用日志观察已实现，非跨 store 对账；验证状态见验证计划；
ApprovalStore A1 基线 `ee87518`，限定 I/O 增量已实现，验证受限，非完整收口；
UserCommandInbox I1 基线 `d271f7c`，限定切片已验收；
RunSummary R1 基线 `d78fa6f`，限定切片已验收；
ToolCallRecordStore T1 基线 `4fe81d9`，限定切片已通过独立审核与全量验证；
ModelCallStore M1 增量基线 `0a1ca50`，限定切片已通过独立审核与全量验证；
EventLog 安全 I/O 增量基线 `76f31dc`；
三 store 安全 I/O 增量基线 `bc17025`，限定切片已验收；
历史审计文件同步增量基线 `904606a`，EventLog 尾部门禁基线 `5923dad`，
私有 transcript 库增量基线 `7998508`。
本文的“当前”不是完整 Phase 1 验收，也不把设计目标标为已实现。

## 现在能恢复什么

下表列已取得验证证据的能力；各片最终验收状态、范围及兼容性变化见下方。

| 对象 | 已实现 | 不代表什么 |
|---|---|---|
| 私有恢复输入 RI1 | 宿主显式保存/重载 Goal、Loop、TaskRun/Attempt、预算/token、tracker/策略；七源有界 typed JSONL/hash 与事件投影诊断 | 两个恢复授权/完整覆盖标志永远 false；不绑定全部 controller stores，无自动采集/恢复 CLI、跨 store joins、事务或恢复执行 |
| EventLog | 五个实际 I/O 入口逐组件 NOFOLLOW、dirfd-relative 打开，同 fd 验证 regular/nlink=1；完整追加后文件与父目录均同步，再推进序号与 ACK；重开完整历史后接续序号 | 每次访问独立 pin，不是生命周期身份绑定；没有跨进程单写者锁、事务或完整自动恢复；MAX 序号仍有写后溢出边界 |
| ModelCallStore | 成败 JSONL 与两实际锁安全打开；持锁完成历史校验、判重和文件/父目录同步后 ACK；相同记录 retry 同步原历史 fd、不改字节 | 查询可创建 RW sidecar；不防锁替换，无跨文件事务、坏尾修复或完整恢复 |
| ToolCallRecordStore | tool JSONL/真实锁同 parent 安全打开，实际 fd 检查 regular/nlink/UID/mode；持锁至 JSON+LF、文件/parent 同步后 ACK | constructor 预检非 anchored 身份保证；不判重、不防锁替换，无尾修/事务/完整恢复 |
| RunSummary | R1 限定切片已验收：安全打开并检查 regular/nlink 后原位覆盖，同 fd 文件及 pinned parent 同步 | 不做 UID/owner-only 拒绝；非 atomic，无锁、自动重试或完整恢复；失败可留下空/部分/完整新正文 |
| UserCommandInbox | I1：安全只读查询；完整 JSON+LF 追加、同 fd 文件同步及 pinned parent 同步后追加 ACK | 无锁；同 intent 公开重试不重新同步；读与追加分别 pin；不保证原子判重、Applied 事务或完整恢复 |
| StateStore | S1：安全 no-create load；同 pinned parent 的 exclusive temp、实际 FD 完整写/同步、renameat、parent 同步后 ACK。支持显式 TaskRun/Attempt 事件重建 | 发布后同步失败可能已发布；无 CAS/fencing/事务/孤儿恢复，不恢复模型上下文、完整预算和租约；非 Unix IO fail-closed |
| workspace editor | W1：同source FD读/权限、同pinned parent的exclusive temp、文件同步、rename和目录同步；保留expected/noop/冲突语义 | 发布后错误可能已改文件；非Unix含approved noop拒绝；无CAS/fencing/孤儿恢复或掉电保证，不代替snapshot持久关联 |
| checkpoint / side-effect / trace | 共享 JSONL 追加/历史读取逐组件 NOFOLLOW、dirfd-relative 打开，同 fd 验证 regular/nlink=1；目录链屏障、完整追加后文件同步再父目录同步；可查询及标记 `uncertain` | 每次访问独立 pin，不是生命周期身份绑定；无跨 store 事务、并发写者协调或完整恢复，不承诺抗 OS 掉电 |
| workspace snapshot | 可选单文件原文快照；文件及目录同步；显式授权 restore | controller 的 snapshot binding 仍在内存，重启后不能据此直接 resume |
| provider 身份门禁 | 拒绝顺序复用已有 run 身份 | 不证明旧请求没发送，也不证明旧动作没执行 |

源码依据：`src/event_log.rs`、`src/model_call_store.rs`、`src/tool_call_store.rs`、`src/state_store.rs`、`src/audit_store.rs`、
`src/workspace_snapshot.rs`、`src/loop_controller.rs`、`src/provider_runner.rs`、`src/user_command_inbox.rs`。
CLI 的 execution 查询和运行中 inbox Resume 不是进程重启后的恢复入口。

## Workspace editor W1（2026-11-22，限定普通文件切片已验证）

父目录替换真实RED后修复通过；普通入口7项、真实FD10项、目录替换2项通过。
最终全量87个harness/1201项及严格Clippy/build/fmt/diff通过，独立审核无剩余阻断。
只替换选中条目，复制source FD权限，不承诺UID/GID；regular hardlink源策略不收窄。
发布前失败仅尽力清理成功独占创建并校验的temp；校验/清理失败或进程异常可残留。
发布后parent-sync失败可已发布，无自动回滚/重试。controller/restore错误处理仅源码复核，
未做注入故障E2E；Consumed Once不退还，失败后应先检查当前文件。
可信目录、非Unix收窄、可读parent与未测性能等详见 `WORKSPACE_EDIT_IO.md`；
提交/合入复验见外置W1收据。不代替snapshot存储/关联、跨store事务、持久恢复输入或live验收。

## StateStore S1（2026-11-22，限定普通文件切片已验证）

保留投影/schema/API与pretty无LF；裸相对basename已修复。发布前失败尽力清理本次
exclusive temp，不删除预存冲突文件；发布后parent-sync失败不回滚、不自动重试。
新temp请求0600、父目录请求0700，非Unix IO拒绝；不保留旧目标UID/mode/inode，
也不改变rename替换条目语义。可信目录边界内固定parent，不防同目录非合作写者。
目录须可读且写入同步整链，性能未测；FD校验前失败及cleanup失败可能留temp。
六项实际FD故障和新增普通文件回归通过；全量86个harness/1182项、严格Clippy/build/fmt/diff通过。
这是状态投影写端加固，不是EventLog与State的事务，不提供快照关联、预算或授权恢复。
合同、最终审核及提交/合入复验见 `STATE_STORE_IO.md`、验证计划与外置S1收据。
workspace替换端限定范围见W1；未获准A1专项、live写及完整恢复仍待验收；Phase 1未完成。

## ApprovalStore A1（限定增量，验证受限）

审批数据与真实 `.lock` 使用同一 pinned parent；try-lock 后重载完整历史，
新记录经 JSON+LF、同 fd 文件及 parent 同步后确认。Once 消费失败可能已留下
完整 Consumed；后续必须重新读取，不得凭旧内存 Approved 再次授权或自动回滚。
审批范围、幂等与 controller 写前审计/preflight 顺序不变。

本轮特殊路径/FIFO/真实降权权限专项被拒绝、未验收，普通文件故障结果另见
`APPROVAL_STORE_IO.md`、验证计划与 A1 收据。此片不构成授权恢复、fencing、
跨 store 事务或任务续跑，不防非合作写者替换数据/锁条目，不解除 live mutation
门禁；Phase 1 未完成。

## 零写入恢复诊断 RDI1（2026-11-22）

后续 RDI2 增加显式 `--tools` / `--side-effects` 有界观察：每源完整性、固定状态/class计数、
异常首次位置；不做身份join、缺终态推断或恢复。全部请求源cap总和先验<=26MiB，
缺省不推导路径，events失败仍独立观察请求的辅助源。旧API/无新选项JSON不变。
合同与限制见 `RECOVERY_AUDIT_OBSERVATIONS.md`，最终门禁/审核见验证计划和RDI2外置收据。
下列 RDI1 段落保留其独立原始合同，不把 RDI2 观察称作完整对账。

独立 `recovery inspect <events.jsonl> [--state <state.json>]` 不加载 config、不创建 runtime，
仅安全只读打开显式路径。最多读取事件16MiB、State2MiB；行1MiB含LF、事件10000条。
满 byte cap 未观察到 EOF 就报不完整，不额外越界探针；实际 fd 前后元数据变化报 unstable。
报告仅固定状态、计数和位置，无正文/ID/路径/raw错误；exit0 不是可续跑证明。
仅 schema1、从1连续序号且 LF封口的支持历史才整体内存重建 loop/step；
否则不打开 State。不把 mismatch 直接判 stale，unknown 事件仅计数，未完成其恢复对账。
unstable/read-error 不确认前缀；限额内观察到的封口前缀也不是恢复许可。
不截断、不写入、不重发、不执行工具、不消费授权；应用零写入不承诺内核 atime 不变。
这是独立诊断，不必等待全部写端加固；实际修复/续跑仍依赖其余门禁。
请求/工具/副作用/快照对账、TaskRun/Attempt/预算/授权恢复、单写者 fencing 均未由本片完成。
详见 `RECOVERY_INSPECTOR.md`；验证、审核与交付状态见 `PHASE_1_VALIDATION_PLAN.md`
和外置 `recovery-inspect-20261122/RECEIPT.md`。

## UserCommandInbox I1 安全 I/O（2026-11-22，限定切片已验收）

基线 `d271f7c`，只改 inbox 磁盘读写，不改 stdin/poller、controller 或审批。
逐组件 NOFOLLOW、dirfd-relative 打开，实际 fd 检查 regular/nlink=1；缺失查询不创建节点。
追加先编码完整 JSON+LF，再安全打开，以同 fd write_all/sync_data、同 pinned parent 同步后返回；
write_all 不承诺单 syscall 原子性。失败可留下部分或完整新记录，不自动回滚、重试或修尾。
公开 submit/update 仍先读全历史；其中 submit 的同 intent 重试忽略 requested_at、返回最后状态，不新增行且
不重新同步文件/目录。前次目录 ACK 失败但完整记录可读时，公开重试可能直接成功，
不是 M1 的 identical-retry re-ACK 保证；私有 append 再调用仍追加。

保留 blank/物理行号、UTF-8 Io、完整无 LF 尾 JSON 可读；无 LF 后追加拼接风险未修复。
既有 mode/owner 不改、不新增 UID/owner-only 拒绝；新目录/文件请求0700/0600，受 umask 收窄。
parent 需可读，追加准备同步整条目录链，成本未测；非 Unix 实际 I/O fail-closed，未跨平台实测。
没有 sidecar/并发原子判重；读取和追加分别 pin，不是整次 submit 身份绑定；controller 状态、
Applied 和事件非原子提交。审批/State/workspace 替换端、live 写和完整恢复门禁保持。
独立审核无剩余阻断，全量80个harness/1122项通过、0失败/跳过；严格Clippy、lib/bin构建、fmt/diff通过。
本片日志及提交/合入和后续复验状态见
`/temp/codex/steerbox-validation/inbox-path-20261122/RECEIPT.md`。

## RunSummary R1 安全 I/O（2026-11-22，限定切片已验收）

基线 `d78fa6f`，仅 `audit_store.rs` 的普通 JSON 读写及 `safe_file.rs` 最小原语。
完整路径先验证、逐组件 NOFOLLOW、dirfd-relative 打开，同 fd 检查 regular/nlink=1；
写入以 O_WRONLY 打开且不提前 truncate，验证后才截断/写入、同步同 fd，再同步 pinned parent 才 ACK。
保留 in-place 覆盖及既有 inode/owner/mode（含 0644），不新增 UID 或 owner-only 拒绝；
新目录/文件请求 0700/0600，受 umask 收窄。保留 pretty JSON 无末尾 LF、缺失读取 Io 且无创建、
UTF-8 错误为 Io、JSON 错误为 `InvalidJson { line: 0, .. }`，不加 JSONL 尾部门禁。

安全遍历要求 parent 可读，较原仅需可遍历的路径收窄；写入同步完整父目录链（含既有目录），
性能未测。非 Unix 实际 I/O fail-closed；不是生命周期身份绑定或同 UID fencing。
失败可能留下空/部分/完整新正文；不提供 atomic 替换、旧正文保全、锁、自动重试或恢复，
也不代表之前的工具未执行或已回滚，不解除 live 写门禁。
公共 RED 为 6 通过/7 失败；GREEN 为 R1 路径13、既有 audit14/路径20、CLI16通过；
真实故障单元5通过，省略目录屏障 mutant 为2通过/3失败，精确恢复后5通过。
最终全量79个harness、1097通过、0失败/跳过；严格all-targets Clippy、lib/bin build、fmt/diff通过。
提交/合入及后续复验状态以
`/temp/codex/steerbox-validation/run-summary-path-20261122/RECEIPT.md` 为准。

## ToolCallRecordStore T1 安全 I/O（2026-11-22，限定切片已验收）

基线 `4fe81d9`，仅 tool JSONL 与其一个真实 `.lock`。复用逐组件 NOFOLLOW、
dirfd-relative 打开，同次操作在一个 pinned parent 派生锁与数据；实际 fd 验证
regular/nlink=1 后再验证当前 UID、owner-only。完整 JSON+LF → 同 fd `sync_data`
→ 最终 pinned parent 同步 → ACK，全程持真实 RW advisory lock，错误返回后释放。
constructor 保留 metadata-only 即时诊断，不要求打开已有 data，也不是 anchored
metadata 身份保证；实际操作重新固定目录并校验 fd，不能用预检查替代实际安全门禁。
构造时准备并同步完整目录链；后续操作不重做整链，仅最终 parent 屏障。新建目录/文件
请求 0700/0600，受 umask 收窄，不 chmod 既有对象。非 Unix 实际 I/O fail-closed。

append 明确由 O_RDWR 改为最小 O_WRONLY：owner-only 0200 data 可追加但不可查询，
0400 可查询但不可追加，0000 仍可 metadata-only 构造；lock 始终要求 RW。
不扫旧历史、不判重，同 ID 的生命周期及完全相同记录均保留；同步失败后的显式再次
append 也会新增一行，不提供 ModelCallStore 的 identical retry 合同。
cap 在方法 I/O 前拒绝，zero 先安全锁后跳过 data；缺失 data 不创建业务 JSONL，
查询可创建 sidecar，构造后缺失 parent 不重建。保留 offset 前解析、物理行号、UTF-8
错误、空白行及页满早停。新增 I/O 错误仅保存阶段和 ErrorKind，不扩成通用 DLP。

不防 sidecar unlink/替换、不提供 timeout、生命周期绑定或跨 store 事务。
失败可能留下部分/完整字节，不自动重试或回滚，也不表示工具尚未执行或已撤销。
不做严格 LF 门禁或补尾：可解析的无 LF 尾行仍可读，后续追加可能拼接损坏，未修复。
同步/锁成本未测，无 Windows/macOS 实机验收，不新增 provider/live 写 CLI 或完整恢复。
首轮定向为真实 seam 5 项、既有 store 14 项、路径 11 项和 runtime 4 项通过；
补充锁 owner/mode 后路径 13 项通过。省略目录同步的 mutant 被 4 项失败拦截，
精确恢复后通过。最终全量 78 个 harness、1079 项通过，0 失败/跳过；严格 all-targets
Clippy、实际 lib/bin build、fmt/diff 通过，独立规格/质量审核无剩余阻断。
日志与提交/合入复验见 `/temp/codex/steerbox-validation/tool-store-path-20261122/RECEIPT.md`。

## ModelCallStore M1 安全 I/O（2026-11-22，限定切片已验收）

范围为成功 JSONL、failure JSONL 及二者的真实 advisory lock；覆盖构造、两类追加、
全量/分页查询与 run identity 扫描。逐组件 NOFOLLOW、dirfd-relative 打开，在同 fd
验证 regular/nlink=1；新目录 0700、新数据和锁 0600，不强制迁移既有普通文件权限。
`open` 只准备父目录，不打开数据或锁；保留目录 leaf 在实际读写时才报错的行为。
每次 `open` 的父目录准备同步完整遍历链，包括既有目录；后续操作不重做整链屏障，
而是在一次 pinned parent 内派生锁与数据 sibling，持锁完成扫描、判重和文件/父目录屏障。
实际新追加为完整 JSON+LF → 同 fd `sync_data` → pinned parent 同步 → ACK。
相同记录 retry 完整校验历史后，同步原 history read fd 和 pinned parent 才 ACK；
不重新打开数据、不新增记录、不改字节。任一屏障失败均报错，可能已留下部分或完整字节。

查询仍需可读写锁，可创建 sidecar；缺失业务 JSONL 返回空/false，不创建业务记录。
零 limit 先获取安全锁，再跳过数据打开；不是 EventLog 的无 I/O 短路。
分页仍解析并校验 offset 前的非空记录，取满 limit 后停止；identity 命中后仍扫描
两份成败历史。保留 UTF-8、物理 JSON/contract 行号和 `.lines()` 的无 LF 尾行语义。
已有只读数据可查询并做 identical retry，但锁仍要求 RW，新记录追加仍可能被权限拒绝。
非 Unix 实际 I/O fail-closed，不宣称 Windows/macOS 实机验证；同步及锁等待成本未测。

锁只在单次、单文件操作内有效，无 timeout；不防 sidecar 被 unlink/替换后形成不同锁，
不提供生命周期身份绑定、跨成败/store 事务或任意同 UID 恶意修改防护。
retry 屏障不是尾行修复，也不是自动安全重试；不补 LF、不截断、不恢复坏尾。
2026-11-22 基线曾允许在无 LF 的完整 JSON 后追加不同记录并拼接损坏；以下为后续修正。

2026-12-21：ModelCallStore 持锁全扫描时保留物理行结束信息。完整无 LF 的记录仍可读，
相同记录仍只确认原文件和目录同步。缺 LF（含未封口的空白尾行）时向该文件追加不同记录
返回 `UnterminatedRecord { line }`，不改变原字节。新身份检查同时要求成功和失败两份账本
均可安全续写；发现既有身份仍阻止复用。坏 JSON、无效契约和 UTF-8 错误仍分别报告。
只读检查器仍可将未封口文件标为异常；不自动补换行或截断。检查与后续发送不是跨文件事务。

本片不新增 provider 请求、正文采集、live 写 CLI、恢复检查器或 TaskRun/Attempt/预算续跑。
最终库 67 项（含共享 helper 新增 6 项、模型新增 12 项），路径专项 21 个入口（含 3 个子进程
probe），已有模型/审计/身份回归及全量 77 个 harness、1061 项通过，0 失败、0 跳过；严格
all-targets Clippy、lib/bin build、fmt/diff 通过。retry 目录屏障 mutant 两项失败，锁 NOFOLLOW
mutant 路径矩阵失败，精确恢复后通过；独立规格/质量与文档审核无剩余阻断。
最终日志、提交及合入复验见 `/temp/codex/steerbox-validation/model-store-path-20261122/RECEIPT.md`。
不外推为 Phase 1 完成或 OS/VM 掉电恢复验收。

## EventLog 安全 I/O（2026-11-22，限定切片）

覆盖 `open`、`append`、`read_all`、`contains_run_identity`、`read_page`，
复用 crate-private 安全目录 fd 原语，而非复制路径检查或 unsafe 打开逻辑。
完整路径先验证；逐组件 NOFOLLOW、dirfd-relative 打开；同 fd 验证 regular/nlink=1。
拒绝 symlink、hardlink、device、FIFO、`..`、NUL 和非法 basename，缺失查询不创建节点。
`open` 允许已有只读历史；缺失才创建，并在文件和父目录同步后经同一 parent 读取扫描。
`open` 与 append 的父目录准备均同步完整遍历链，包括既有目录；成本尚未测量。
追加顺序为完整 JSON+LF → 同文件 `sync_data` → pinned parent 同步 → 更新序号 → ACK。
写入或同步失败可能已有字节留下，内存序号不推进，不自动回滚或盲重试。

保留原解析差异：只有 `open` 拒绝未封口尾行；三个查询仍接受可解析的无 LF 尾行。
身份查询即使命中也扫描全部历史；分页 offset 按非空行计数，页前不解析 JSON，
但不跳过 UTF-8 错误，取满 limit 即停止取行/解析；不承诺 BufReader 完全不预读。
所有错误保留物理行号/类别。零 limit 在任何 I/O 前返回空；非 Unix 的实际 I/O
返回 `Unsupported`，不使用较弱路径回退。新文件 0600、新目录 0700，
不强制改动既有普通历史权限。Linux 验证不等于 Windows/macOS 实机验证。
新 I/O 错误仅含阶段与 ErrorKind；目录叶节点保留 `IsADirectory`。
共享 audit 读取目录的错误 kind 文本也由 `InvalidInput` 变为 `IsADirectory`，拒绝行为不变。

本片不增加每次 append 的全历史复验、生命周期身份固定、多写者锁、事务、sticky 失败
或安全重试。已有 MAX 序号边界仅加特征测试：历史最大为 MAX−1 时，追加可能写出并同步
MAX 记录后返回 `SequenceOverflow`，重新 open 也拒绝；未前移溢出检查，不称为已修复。
不放开 live 写 CLI，也不构成 TaskRun/Attempt、预算、授权或 OS/VM 掉电恢复验收。

## 三 store 安全 I/O（2026-11-22，限定切片已验收）

本片仅覆盖 CheckpointStore、SideEffectLedger、TraceStore 共用的 JSONL 追加与历史读取：
dirfd-relative 逐组件 NOFOLLOW 打开，在同一 fd 验证 regular file 与 nlink=1；
每次追加在写入前同步遍历的目录链（包括既有目录），补齐此前失败可能遗留的建项屏障；
完整追加后须同文件 `sync_data` 再最终父目录同步才返回成功。最终父目录写前、写后均同步。
缺失读取不创建文件或目录；拒绝 symlink、hardlink、device、FIFO、`..` 和无 basename 路径，
非 Unix 的共享追加/读取返回 `Unsupported`，包括缺失历史读取，不使用较弱路径回退；
构造函数签名不变。新目录 0700、新文件 0600，不强制迁移既有普通文件权限。
Linux 本轮已验收，不能外推为 Windows/macOS 实机验证通过。目录屏障次数随深度增长，
性能成本尚未测量，不对每个流式 token 使用此审计接口。

每次访问独立 pin，不提供 store 生命周期的目录/文件身份绑定，也不承诺抵御任意同 UID
恶意进程。文件或父目录同步失败时可能已有字节写出，不代表追加完全未发生；
sticky 失败状态、坏尾恢复、安全重试、并发写者协调及跨 store 原子性不在本片。
该历史切片不包含 EventLog（其后续范围见上节）；model/tool、真实锁文件及
State/workspace 替换端仍须独立验收；
`RunSummary::write_json/read_json` 的普通路径 JSON I/O 也不在本片，不能据此称整个
`audit_store.rs` 或全部 audit 错误均已加固/脱敏。
本片不放开 live 写 CLI，不恢复 TaskRun/Attempt、预算或授权。

## 审计追加的文件同步屏障（2026-11-12，历史切片）

`CheckpointStore`、`SideEffectLedger`、`TraceStore` 共用的 `append_jsonl` 在完整记录及
换行写入后，对同一打开文件执行 `sync_data`；写入或同步失败均返回错误，新写入/同步
错误只保留阶段和 ErrorKind，不带底层错误正文。controller 原有写前 checkpoint、trace、
ledger 门禁因此会阻止该次实际编辑。trace/ledger 前可能已有 `model_action_started`，
它只是意图，不证明编辑发生；写后审计失败则不能宣称文件未变或已经回滚。

失败追加可能留下部分或完整字节；helper 没有 sticky 状态、自动重试或坏尾保护，调用者
不得盲重试。首次创建目录项、可信路径/文件类型、历史读取、并发写者及跨 store 原子性
仍待加固。本片不开放 live 写 CLI，也不恢复 TaskRun/预算/授权。每条 trace 同样新增阻塞
同步，尚未测量延迟；不能宣称没有性能影响，也不在每个流式 token 上调用此审计接口。

## 私有正文日志的新增边界

`transcript_store` 已增加独立存储库：获准正文可逐条写入私有 JSONL，默认首次 dirty 后
1s 或累计 64KiB 同步；关键消息及完整模型请求/响应成功同步后才确认，显式 close 同步并
回收后台线程。它只同步自己的文件；首次创建还同步固定的父目录，不执行全系统 sync。
序号水位区分 written 与 durable；部分写入或同步失败后拒绝继续追加。

这不是实际聊天/provider 的自动记录，也没有恢复读取/续接；整流敏感检查、受保护引用、
轮转和 opt-in 接线仍待实现。默认 1s 是调度目标，不是故障下最大损失承诺；同 UID 恶意
篡改、WSL/VHDX 损坏以及跨 store 原子性也未解决。详见 `PRIVATE_TRANSCRIPT_STORE.md`。

## EventLog 尾部门禁（2026-11-09，历史切片）

旧 `EventLog::open` 使用去除换行的 `.lines()` 读历史，完整 JSON 即使缺少最后换行也会被接受。
下一条事件直接追加时没有前置分隔符，会把两条 JSON 连到同一行。

现在 `open` 保留读取到的换行；可解码为 UTF-8 的非空最后一行若没有 `\n`，包括只有空格的
未封口行，返回 `EventLogError::UnterminatedRecord { line }`。这个错误只含行号，不含原始正文；
非法 UTF-8 在读取阶段返回 `Io` 错误，不做有损解码。
已有异常记录不被删除、不补换行、不被自动跳过，正常 JSON 但缺换行的导入文件同样拒绝；
外部穷尽匹配公开错误枚举的调用方需处理新增变体。空文件、已封口空行和 CRLF 保持可用。
已封口的非法 JSON 中间行仍报错，不允许借“尾部恢复”跳过内部损坏。

这只是 **重开时拒绝继续扩大损坏**，不是日志修复、坏尾隔离、事务、路径安全或自动 resume。
已打开对象之后的外部并发修改、失败追加后的原对象重试不由这次门禁保护；仍不得多写者使用。
`read_all/read_page` 没有因此变成独立的坏尾诊断或完整前缀恢复 API。

## 进程退出与 OS 崩溃不能混为一谈

- `tests/event_log_recovery.rs` 的强杀回归在子进程完成 append、报告成功后发送 SIGKILL，
  确认非正常退出，再由父进程重开历史并从下一序号追加。它不依赖正常析构。
- 这证明受控的 **进程死亡后重开**，不是杀内核、WSL VM 掉电、磁盘掉电或 VHDX 损坏测试。
- 文件同步与目录条目的持久性是不同屏障。三 audit store 的共享 JSONL 追加和后续
  EventLog 五入口片、ModelCallStore M1 和工具 T1 已增加并测试目录屏障，
  其余 runtime 路径仍须分别验收，
  多 store 之间没有统一提交事务。
- `sync_*` 失败时可能已有部分数据写出；不能把错误解释为“完全没发生”。同一磁盘上的日志
  也不是该磁盘损坏后的备份。WSL 数据盘损坏等故障需要另一故障域的备份与恢复演练。

## 不能盲目重试的窗口

controller 在写前记录 checkpoint，执行文件编辑后再记录完成事件和副作用结果。
若文件已替换但完成记录未落盘，历史可能只留下 `started`。同理，在途 LLM 请求可能已经
到达 provider 或产生费用，而本地结果尚未记录。**缺少 completed 不等于没有执行。**

后续恢复器必须先对账，而不是给旧工作换新 run ID 再执行：

| 恢复时证据 | 处置要求及进度 |
|---|---|
| 只有状态投影缺失/落后，权威事件完整 | 已有显式投影重建，限缺失或可验证前缀，不重做工具 |
| 写入 started、没有可靠完成记录 | 比较当前文件 hash、写前 hash、预期写后 hash及快照引用 |
| 能证明预期写后结果且验证通过 | 补明确的恢复对账记录，不再执行同一写入 |
| 当前文件与写前/预期写后均不符 | 标记冲突/uncertain，阻断该动作，不能自动覆盖别人的修改 |
| 在途外部请求或非幂等副作用 | 查询外部结果/使用已持久化的幂等键；不能证明时保持 uncertain |
| 原文坏尾/内部损坏或身份不一致 | 保留证据并阻断，修复应是独立、可审计的操作 |

后台不能询问时，不应以自动放行为替代：只搁置无法安全判定的分支，记录原因；
只有依赖关系、授权和预算允许的独立工作才可以继续。当前尚未实现这个恢复调度机制。

## 接下来的交付顺序

1. **实际 runtime I/O 加固与关键审计同步**：固定可信目录 fd、dirfd-relative 打开及
   打开后文件身份/类型校验；覆盖 event、model 成败记录、tool、checkpoint/trace/ledger
   及真实锁文件，不能遗漏失败追加和历史读取。共享审计 helper 的文件同步已补齐；
   三 store 与 EventLog 的安全打开、历史读取及目录同步已逐片实现并测试，不能替代其余路径验收。
   ModelCallStore 成败记录及两锁的 M1 已通过独立审核与全量验证；其余门禁不因此解除。
   ToolCallRecordStore T1 已通过独立审核与全量验证，不能代替剩余路径验收。
   RunSummary R1 限定切片已验收；Inbox I1 范围及验收见上节，审批 A1 仅完成限定增量，未覆盖专项及其余真实锁仍须独立核查。
   State S1、实际workspace edit W1的限定替换端已逐片验收；snapshot存储SS1的目录FD加固
   已通过独立审核与全量验证，不能替代原子发布、snapshot关联或完整恢复验收。
   仅末级 NOFOLLOW 或 metadata 预检不等于父路径安全，更不等于抵御任意同 UID 恶意进程。
2. **只读恢复检查器**：RDI1 已实现有界 events/State 投影诊断，RDI2 补显式工具/副作用
   日志观察，均见上节；
   仅比较 mismatch，不推断 stale。后续补未闭合请求/工具/副作用与缺失快照对账。
   只读诊断可独立于剩余写端加固推进；实际修复/续跑不能跳过写端验收。
   不解析凭据、不联网、不重发模型请求、不重做工具、不消耗 approval、不自动截断。
3. **持久恢复输入与受控续跑**：外化 TaskRun/Attempt、预算/请求 reservation、目标/计划修订、
   授权有效期、snapshot binding 和单写者租约；校验后才能从已验证边界续跑，不能重置预算。
4. **supervisor 及故障演练**：只在合法恢复判定后重启；使用 fencing/租约防双跑，不只判断 PID。
   在写前意图、编辑前、rename 后完成审计前、完成后投影前等位置注入失败；OS 掉电演练只在
   明确隔离的可丢弃 VM 中做，不以实际用户 WSL/主机为测试对象。

沿用现有架构逐步加固；现在直接盲目 replay 风险更高，立刻整体迁移 SQLite/WAL 也不能自动
解决外部副作用和幂等问题。本轮不做这两种行为变更。历史 storage 讨论中的 SQLite 分层仍是
设计候选，不是当前 JSONL/JSON 实现已经迁移。

性能要求：动作意图、关键审计和 checkpoint 的持久屏障应在动作放行前完成；详细调试 trace
可另设批量/丢弃策略，但不能把尚未同步的记录标为 durable。不要对每个流式 token 强制 fsync。
事务批量提交、RPO/延迟及故障注入指标须先测试再决定；2026-11-12 片增加逐条审计文件同步，
2026-11-22 片增加限定路径安全打开及目录同步，未测量其性能成本。
没有实现可放宽 trace 持久性的模式或批量提交调优。

## 验证入口与证据

2026-11-22 EventLog 片（基线 `76f31dc`）：路径 RED 为 8 passed / 12 failed，
identity RED 为 3 passed / 1 failed；第一版接线后定向 209 passed，
全量 1022 passed / 0 failed / 0 ignored，严格 all-targets Clippy、lib/bin build、fmt/diff 通过。
定点跳过追加后的目录同步时，相关测试 1 passed / 2 failed；精确恢复后 3 passed，
源码哈希与此前规格审核快照一致。降权子进程验证只读历史可打开和查询、追加被拒绝。
证据目录 `/temp/codex/steerbox-validation/event-path-20261122/`：
`identity-red.log`、`paths-red.log`、`focused-green.log`、`full-test.log`、
`directory-sync-mutant-red.log`、`directory-sync-restored-green.log`、
`clippy.log`、`build.log` 及 `RECEIPT.md`；审核和提交/合入状态以收据为准。
该目录 `baseline.log` 实际含 helper 增量，991 passed，不冒称纯基线结果。

以下为先前三 store 安全 I/O 片的验收：

2026-11-22 主仓 `bc17025` baseline 补跑：959 passed / 0 failed / 0 ignored，退出码 0；
证据为 `/temp/codex/steerbox-validation/runtime-recovery-20261122/baseline-dev-tests.log`
及同目录 `baseline-dev-tests.exit`。这是新片实现前的 baseline，不是安全 I/O 新片专项、
严格 Clippy/build/fmt 或最终交付验收。

新片专项：模块 13 项，集成 audit 14 + durability 3 + paths 20 + controller gate 17 项通过；
路径 RED 为 7 passed / 9 failed，随后 GREEN 为 20 passed（新增边界测试也包含在内）。
旧 `/dev/null` 集成用例现准确命名为设备拒绝；真实文件同步失败保留注入单测，不能再以
设备用例冒充 sync-failure 阶段证据。另有目录同步失败、短路及建目录失败重试屏障单测。
最终全量 987 passed / 0 failed / 0 ignored，严格 all-targets Clippy、build、fmt/diff 通过；
两名独立生产/规格 reviewer 无剩余阻断问题，目录同步成本和 RunSummary 排除范围已补入。
证据同目录 `audit-unit-green.log`、`audit-integration-green.log`、`path-red.log`、
`full-test.log/.exit`、`clippy.log/.exit`、`build.log/.exit`、`fmt.log` 及 `RECEIPT.md`。

2026-11-12 审计同步专项：`cargo test --locked --offline --lib audit_store::tests -- --test-threads=1`
为 5 passed（含 4 条新增同步单测）；`cargo test --locked --offline --test audit_store_durability
--test audit_store --test workspace_edit_audit_gates -- --test-threads=1` 为 3 + 14 + 17 passed。
覆盖真实 `/dev/null` 写成功/同步失败、三个 store 错误传播、写前阻止编辑及自建子进程
ACK 后 SIGKILL/读取。SIGKILL 不证明 OS 掉电；设备测试不代表生产允许特殊文件。
证据目录：`/temp/codex/steerbox-validation/audit-sync-20261112/`。最终全量、独立审核、
提交态及合入后复验见该目录交付收据，不把未运行门禁计为通过。

以下为 2026-11-09 EventLog 尾部门禁的历史验收：

`cargo test --locked --offline --test event_log_recovery --test state_store --test audit_store -- --test-threads=1`

证据目录：`/temp/codex/steerbox-validation/event-tail-guard-20261109/`。
旧实现 RED 是 3 failed / 5 passed；初次 focused GREEN 是 event 8、state 6、audit 14 项通过。
采纳独立审核建议收紧 typed 错误与行号并补 UTF-8 后，最终 focused 为 event 10、state 6、audit 14 项通过；
master 冻结源码全量 72 个 harness、916 passed / 0 failed / 0 ignored；严格 all-targets clippy、
lib/bin build、fmt/diff 检查通过。提交态和合入后的实际复验、提交 ID 以持久交付台账为准。
未实测 OS 掉电、实际 LLM 或完整跨进程 controller 恢复。

同步语义参考：Linux `fsync(2)` 本机手册，以及 Rust `std::fs::File::sync_all/sync_data` 契约。
