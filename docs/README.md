# Golutra Agent 文档

[中文快速入门](../README_CN.md) · [English README](../README.md) · [版本变更](../CHANGELOG.md) · [支持与反馈](../SUPPORT.md)

## 使用与排障

| 任务 | 文档 |
| --- | --- |
| 配置模型、登录与恢复会话 | [模型接入](llm-provider-integration.md) · [会话与工作区](onboarding-session-workspace-design.md) · [手动交接](handoff.md) |
| 并行执行与查看结果 | [后台任务](background-tasks.md) · [后台终端](background-terminals.md) · [子代理](subagents.md) |
| 处理长任务与中断 | [断线重连](long-task-recovery.md) · [进程恢复](runtime-stability.md) · [摘要恢复](compaction-reliability.md) |
| 排查界面和验证问题 | [终端显示](tui-rendering.md) · [外部验证](external-verification.md) · [观测与评估](evaluation-observability.md) |

## 接入与部署

- [CLI、App Server 与远程入口](runtime-entrypoints.md) · [SDK 与扩展](extensions-sdk-delivery.md) · [TUI 驱动](tui-driver.md)
- [桌面集成](desktop-integration.md) · [命名空间](agent-namespace.md) · [共享数据与升级](shared-data-compatibility.md)
- [发布说明](releases/) · [Supervisor 运维与回滚](supervisor-operations.md)

## 开发与维护

- [架构总览](ARCHITECTURE.md) · [运行时职责](../CONTEXT.md) · [架构决策](adr/) · [运行时契约](runtime-contracts.md)
- [提示与指令来源](prompt-contract.md) · [上下文与记忆](context-memory.md) · [产物与证据](artifact-evidence-ledger.md)
- [评测规范](benchmark-hardening.md) · [改进闭环](agent-improvement-loop.md) · [任务生成与技能晋升](agent-open-endedness-design.md) · [候选版本与发布](self-evolving-runtime-design.md)
- [贡献指南](../CONTRIBUTING.md) · [开源维护](open-source-readiness.md) · [安全报告](../SECURITY.md) · [治理](../GOVERNANCE.md)
