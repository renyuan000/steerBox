# P8 恢复证据投影 v1（待接线）

本格式仅定义合成、纯只读的生命周期前缀分类，不是现有账本格式、恢复授权、
审批消费证明或成功收据。生产写入、来源固定、跨账本重建及锁协议均未接线。

输入是一个请求的完整、按因果顺序排列的 UTF-8 JSONL 投影，最多 7 行、总计
不超过 65536 字节；每行必须有末尾 LF，空行、额外字段、重复字段和无效 JSON
均拒绝。空输入仅表示投影没有记录，不证明实际账本为空。调用者必须另行验证来源
完整性及跨账本绑定，不能将此格式当作物理跨账本顺序或持久化证明。

每行封闭对象包含 `version`（整数 1）、`id`、`kind`、`identity`、`previous_id`。
`identity` 是封闭对象，字段均为字符串：`project_id`、`goal_id`、`task_run_id`、
`loop_run_id`、`step_id`、`snapshot_id`、`request_id`、`approval_id`、
`capability_sha256`。所有行与调用者提供的预期 identity 完全一致；普通标识为
1–128 个 ASCII 字母、数字、`-`、`_` 或 `.`，摘要是 `sha256:` 加 64 位小写十六进制。
这只是标识和摘要值绑定，摘要的编码、生成和原始授权核验仍待另行实现。

`kind` 依次只能为 `policy`、`planned`、`requested`、`started`、
`consumed_reference`、`completed`、`finished`；只能缺少后缀，不能跳过或重复。
第 n 项的 ID 为 `<request_id>:p8-v1:<kind>`；第一项 `previous_id` 必须为 null，
其余项必须精确引用前一项 ID。`policy` 固定表示 RequireHumanApproval 的投影，
不是批准。`consumed_reference` 仅表示有一条声称消费引用的投影，不含可核对的
Consumed 原记录定位，**不能确认审批已消费**。`completed` 和 `finished` 仅表示
存在对应投影，不确认文件替换、持久化或恢复成功。

分类输出为 `empty`、`pre_consume`、`consumption_unverified`、`completion_unverified`
或 `invalid`。任何结果都要求人工或后续可信对账，不许可写入、重试或续跑。
任何非法输入整体返回 `invalid`，不得选择合法前缀掩盖尾部错误；不得输出正文。
