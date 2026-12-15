# Agent 运行时续作与提交审查 · 2026-11-16

本轮在已有后台任务修改上继续检查、修复。没有覆盖原有工作区修改，
没有 commit、push 或 npm 发布。前一轮结果见[整体验收](full-validation-2026-11-16.md)。

## 提交核对与设计取舍

重新 fetch 后，Golutra 的 `HEAD` 与 `origin/main` 均为 `fa1d695`，没有新的远程主分支提交。
`fa1d695` 准备 v0.3.9；之前的 `06d8b80` 统一了进程验证、保留 provider 诊断并修复状态投影。
后台任务及本轮修复仍是本地未提交成果，不能归入上述正式版本。

Codex 参考仓库只更新了远程引用，没有切换本地工作树。其 `origin/main` 更新到
`cd1805370610e71eae7819b4ed28b90679a53f0e`。本轮实际阅读了该提交的
`codex-rs/ext/guardian-v3/src/host.rs` 与 `housekeeper.rs`：

- 每个根线程由一个 worker 持有游标，用户输入和回合结束的唤醒合并。
- 先刷新持久历史，再顺序处理证据；结果载荷计入预算。
- 退出时取消并等待 worker，已经接受的证据写入要完成。
- 路由/模型工作有 deadline，错误日志不回显可能包含证据正文的 provider 错误。

这些原则与 Golutra 现有的宿主所有权、持久收件箱、批次续跑和有界退出相符。
本轮沿用这些机制，重点修复结果解释和边界衔接；未移植 Guardian 的私有辅助模型线程，
也未增加主动用户通知。另核对了 `776bd46f0` 的权限兼容辅助逻辑集中化方向，
没有据此放宽 Golutra 的执行权限。

## 已修复的问题

| 触发条件 | 修复前 | 修复后 |
| --- | --- | --- |
| 后台结果的结构化事实超过 32 KiB | 整个事实对象被截断标记替换，退出码丢失 | 复用前台投影优先级，先保留状态/控制字段；完整原文仍保存在 artifact |
| 后台操作在启动回执返回前已经结束 | 回执 `result_pending:false` 导致运行时跳过真实结果；失败可能仍按接受成功验证 | 按后台调用身份识别启动回执，归并真实结果且只更新一次 |
| 后台任务等待用户输入 | 持久结果为 `waiting_for_user`，但内存仍保留执行中的成功回执 | 消费结果时替换回执，保留等待用户状态，成功回执转为阻塞；不触发自动继续 |
| 上下文压缩只缩短最近消息组、没有移除历史组 | 持久化层仍强制解析不存在的摘要，子代理在第一个工具启动前失败 | 仅允许没有摘要来源、没有丢弃消息且消息数量一致的无摘要记录；损坏/缺失历史摘要仍拒绝 |
| 停止信号在进程创建前到达 | 底层普通错误向上传播，造成取消误报为执行失败 | 内部启动结果明确表示未派发取消，上层返回 `Cancelled`，不创建进程或文件副作用 |

没有更改数据库迁移、公开工具参数或 SDK 协议。本轮的状态归并不重新执行工具、
不新增会话、不重置任务预算。

## 回归与失败记录

先加入定向回归复现问题，再实现修复。修复前确认：大 shell 结果丢失 `exit_code`，
快速失败和等待用户输入时都
没有替换启动回执。长中文/含 JSON 转义的摘要另有独立回归。

首轮相关 crate 全目标测试为 1,037 通过、4 失败、8 忽略：client 的两个子代理取消
用例在等工具启动时超时；tools 的扫描和输出日志用例失败。runtime 为 306 通过、1 忽略。
两个子代理用例单独复现后，新增的事件诊断揭示真正失败发生在上下文压缩持久化。
没有通过延长子代理等待时间绕过此错误。

后续 tools 全库运行还暴露了进程启动前取消的错误分类，以及测试中的就绪假设。
扫描的内容/校验和测试使用独立的 10 秒测试预算，生产扫描的 250 ms 上限保留；
进程列表先观察 ready 输出，终态一致性测试使用有界终态等待；日志保留测试读取小页并等待
生命周期事件，避免把反复格式化整个输出流的速度当成缓冲区是否有界的依据。
取消回归仍检查实际状态、进程列表及副作用，没有放宽成功判据。

本机日志目录：`/tmp/golutra-agent-review.FahgZk/`。

最后一轮执行结果按每个目标的最新结果汇总：

| 范围 | 结果 | 日志 |
| --- | --- | --- |
| client 全库 | 469 通过、0 失败 | `incremental-third.log` 中 client 目标 |
| runtime 全库 | 306 通过、0 失败、1 忽略 | `tools-runtime-final.log` |
| tools 全库 | 269 通过、0 失败、1 忽略 | `tools-runtime-final.log` |

上表三个库合计 1,044 通过、0 失败、2 忽略，不重复累加早期轮次和定向回归。
没有通过筛选零项、修改忽略标记或串行化全部测试获得通过。
本轮没有重新跑完整 workspace/SDK/发布矩阵，不能替换前次整体验收的统计。

```sh
cargo test -p golutra-agent-tools -p golutra-agent-client --lib --no-fail-fast
cargo test -p golutra-agent-tools -p golutra-agent-runtime --all-targets --locked --no-fail-fast
```

中间一次测试调整错误地向旧 `process_poll` 传了 `max_output_bytes`，被合同校验正确拒绝；
已改为使用支持该参数的 `shell_session`，最终完整工具库复测通过。该中间失败保留在
`incremental-third.log` 的 tools 目标中，不能将整个日志误当作一次全通过运行。

tools/runtime/client/CLI/TUI 的 `cargo clippy --all-targets --locked -- -D warnings`
通过，日志为 `clippy-final.log`。`cargo fmt --all -- --check` 和 `git diff --check` 通过。
`cargo build -p golutra-agent-cli -p golutra-agent-tui --locked` 成功，日志为 `build-final.log`；
两个本地 debug 入口的 `--version` 均正常返回 `0.3.9`。这是当前源码构建，未更改发行版本，
也未覆盖全局 npm 安装。5 份相关 Markdown 的结构与 28 个本地链接检查通过。

## 验证边界

本轮使用本地受控 provider、真实子进程和协议夹具；没有进行新的付费远程模型基准。
Windows 真机安装未实测。当前 npm 安装版本不会自动包含工作区改动。
