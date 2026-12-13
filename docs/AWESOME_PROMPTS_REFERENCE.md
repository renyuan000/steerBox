# awesome-prompts 调研笔记

本文记录候选设计。状态为调研，实际收益待验证。

2026-12-14 复核 main 仍为下列快照。对协作分歧、独立验收与失败用例的进一步分析见[研发团队设计](HARNESS_DELIVERY_TEAMS.md)。

上游快照为 `58398393c88e2a4e46cce563070455b4e745276f`。仓库 README 把提示词、框架和评测等资源编成索引，并列出 Agent Harness Designer 和 Agent Cooperation Designer 等条目。库说明列出了条目 ID、分类、语言、来源和许可，也标记了机器翻译。索引描述可以用来提出实验假设，条目的实际效果需要单独验证。[仓库 README](https://github.com/ai-boost/awesome-prompts/blob/58398393c88e2a4e46cce563070455b4e745276f/README.md) · [库说明](https://github.com/ai-boost/awesome-prompts/blob/58398393c88e2a4e46cce563070455b4e745276f/library/README.md)

## 借鉴方向

| 优先级 | 做法 | steerBox 中的落点 |
| --- | --- | --- |
| 1 | 为候选提示词记录来源版本、许可、语言、翻译状态和审核结果。 | 先用小型评测清单管理候选条目。复用现有 `PromptRegistry` 的 ID、版本、角色和任务绑定，以及 `ResolvedPromptMetadata` 的版本和哈希。 |
| 1 | 固定目标和验收条件，给实现与复核分配明确角色，保留各自的证据和分歧。 | 在任务交接中记录目标、改动范围、验收命令和独立审核结论。由主代理核对差异并运行验收。涉及授权的分歧交由人工处理。 |
| 2 | 用相同样本对照审批模型或提示词版本。 | 先用合成工具元数据覆盖低风险、高风险和上下文不足三类样本。按人工标注比较低风险误报率、高风险漏报率及上下文不足占比。另用无效响应测试契约校验。当前建议模式没有放行或拒绝动作，无法据此计算实际误拒率。 |
| 2 | 将行为质量、供应商费用和缓存收益放在同一组实验中分析。 | 使用 `model_call_id` 关联既有计量。比较提示词时固定模型和端点，比较中转时固定提示词与样本。分别观察冷缓存和热缓存，记录按调用及按输入 Token 的命中率、覆盖率、估算费用和延迟。 |

本地实现入口见 [Prompt 注册](../src/prompt_registry.rs)、[Prompt 解析](../src/resolved_prompt.rs)、[Provider 运行](../src/provider_runner.rs)与[成本及缓存统计](../src/model_economics.rs)。对照实验应记录模型、端点、协议和 Prompt 版本，缺失的用量或报价保留为未知。当前 Markdown 与 readonly 路径将同一 `prompt_text` 注册为任务模板并用作 Base，调整前先核对最终消息及 Token 基线。

## 来源与使用范围

根许可证为 GPL-3.0。库说明还单列了 CC0、MIT、Apache-2.0 来源及第三方版权示例。将来纳入任何具体素材时，按条目核验来源、许可和署名义务。候选文本先作为研究数据审查，宿主继续控制工具权限与输出契约。本笔记采用独立撰写的设计摘要。[根许可证](https://github.com/ai-boost/awesome-prompts/blob/58398393c88e2a4e46cce563070455b4e745276f/LICENSE)
