# 领域文档

工程技能在探索代码库时应如何消费本仓库的领域文档。

## 探索之前先读这些

- 仓库根的 [CONTEXT.md](<../../CONTEXT.md>) —— 领域词汇；当前需求以用户请求为准，实现以当前代码和证据为准
- [ADR](<../adr>) —— 仅阅读与你将工作的区域相关的决策
- [AGENTS.md](<../../AGENTS.md>) —— 工作范围、测试 seam、Rust 体积限制
- 存储架构：[ADR-0008](../adr/0008-sqlite-system-of-record.md)、[存储性能设计](../design/storage-performance.md)、[数据库字典](../database/README.md)。
- 探测、身份与标记：[远程媒体探测](../design/remote-media-probing.md)、[元数据身份复核](../design/metadata-identity-review.md)、[片头片尾与章节图像设计](../design/marker-optimization.md)。
- 插件与通知中枢：[ADR-0013](../adr/0013-wasm-plugin-runtime.md)、[插件方案总览](../plugins/README.md)、[通知与消息中枢设计](../design/notification-and-messaging.md)。
- 协议与 API 契约：[自有 API](../api-contracts/self.md)、[Jellyfin API](../api-contracts/jellyfin.md)、[探测设置](../api-contracts/probe-settings.md)。
- 验证方法：[E2E 操作手册](../testing/e2e-runbook.md)、[存储性能测试](../testing/storage-performance.md)、[系统回归](../testing/system-regression-cases.md)。

若这些文件中有任何不存在，**静默继续**。不要标记其缺失；不要主动建议创建它们。`/domain-modeling` skill（经 `/grill-with-docs` 与 `/improve-codebase-architecture` 触达）在术语或决策实际被解析时才惰性创建它们。

## 文件结构

单上下文仓库：

```
/
├── CONTEXT.md
├── AGENTS.md
├── docs/adr/
├── docs/api-contracts/
├── docs/database/
├── docs/design/
├── docs/plugins/
├── docs/testing/
├── crates/
├── sdk/
├── tools/plugin/
└── web/
```

## 使用 glossary 的词汇

当你的输出命名领域概念（issue 标题、重构提案、测试名）时，使用 `CONTEXT.md` 中定义的术语。不要漂移到 glossary 明确回避的同义词。

如果 glossary 中还没有你需要的概念，那是一个信号——要么你在发明项目不用的语言（重新考虑），要么存在真实缺口（为 `/domain-modeling` 记一笔）。

## 标记 ADR 冲突

若你的输出与既有 ADR 冲突，明确标出，而不是静默覆盖。
