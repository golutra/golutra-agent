# 整体验收 · 2026-11-16

本轮针对当前未提交工作区重新执行整体测试，覆盖 Rust 全工作区、IPC/TUI 进程、SDK、
协议生成、Release 构建与隔离安装。沿用主代理加三个子代理的分工，
所有测试输出保留在 `/tmp/golutra-full-validation.3116hB/`。

## 环境与范围

- 本机为 Apple Silicon，macOS 27.2.1，Rust 1.93.0。
- JavaScript/Python 检查使用 Node 26.4.0、npm 11.17.0、Python 3.14.5。
- 这不是 Linux/Windows 或 CI Node 22/Python 3.11 矩阵的验收结果。
- 未配置显式 live-provider 测试所需凭据和预算；远程模型服务未实测。
  协议、流式响应和工具调用使用受控本地 provider 测试覆盖。
- 未 commit、push 或发布 npm；安装和配置验收仅使用临时目录。

## 测试结果

| 范围 | 本轮结果 |
| --- | --- |
| Rust 全工作区 | 最终 2,313 通过、0 失败、11 忽略；88 个 Cargo 测试目标均完成 |
| IPC 传输定向回归 | 16 通过，包含 3 个新增确定性回归 |
| TUI Driver 按 CI 串行运行 | 修复后 7 通过、1 个真实模型测试忽略 |
| TypeScript SDK | 类型检查通过，9 项测试通过 |
| Python SDK | 编译检查通过，14 项测试通过 |
| 发布脚本 | 修正命名后 39 项全部通过 |
| 协议与 SDK 生成 | Rust schema、TS、Python 三份生成结果与当前工作区逐字节一致 |
| npm audit | 0 漏洞 |
| 开源元数据 | 通过 |
| 严格 Clippy / rustfmt / diff 检查 | 通过 |
| Release 构建 | 配套 CLT 环境成功，7 个程序均通过 Mach-O 装载校验 |
| 原生运行合同 smoke | 6 项通过 |
| 原生压缩包 smoke | 11 项通过，包含真实 PTY、共享数据及卸载隔离 |
| npm 压缩包 smoke | 通过，包含真实 PTY |
| 临时 npm 真实安装 | 20 个包安装成功；双入口版本/help、Agent 运行与 TUI 真实终端均通过 |

Rust 统计取每个 Cargo 测试目标最后一条汇总，排除凭据进程测试打印的两条重复子进程
通过记录。原始所有汇总行相加为 2,315 通过；这里报告的 2,313 没有重复计算它们。
首轮同口径是 2,309 通过、1 失败、11 忽略；随后修正 IPC 并增加 3 个回归测试。

最终全量命令为 `cargo test --workspace --locked --no-fail-fast`，未通过筛选、
强制串行或删除失败用例取得通过。`rust-workspace-final.log` 与 `clippy-final.log`
保留完整结果。

## 验收发现与修正

### IPC 响应丢弃竞态

首轮 TUI 重启测试报 `Socket is not connected (os error 57)`。定向复跑虽然通过，
但独立 Unix socket 实验确定性复现了生产代码中的竞态：请求已经完整写入，服务端
回复并关闭，客户端的写端半关闭返回 `NotConnected`，随后仍可读到完整回复。

修正仅容忍这个半关闭错误，并继续严格校验响应头、内容及结束帧；不重复发送请求。
其他错误依旧失败。新增测试覆盖完整回复、缺失/截断回复及其他关闭错误。
完整诊断保留于 `tui-driver-ipc-diagnosis.md`。

### 本机 Release 工具链

默认 Xcode 27 环境两次构建在加载 `sqlx_macros` 时失败，报
`mis-aligned LINKEDIT string pool`；第二次已单独重建该包缓存，因此不能归因于
一次性的旧缓存。清理仅移除了 6 个可重建的构建文件，共 7.6 MiB。

检查发现旧 CLT linker 与新 Xcode SDK 混用也不兼容，因此使用本机已有的匹配组合
进行本次构建：CLT clang/ld 和 MacOSX26.4 SDK。只在命令环境中指定
`DEVELOPER_DIR`、`SDKROOT` 与目标 linker，没有修改系统 `xcode-select` 或项目编译设置。
原日志、产物检查和环境命令保留于 `build-environment.md`。

配套 CLT 构建用时 2 分 34 秒，7 个程序全部通过 `dyld_info -validate_only`。
宏库仍可携带相同字符串池偏移而在 CLT SDK 标记下通过校验，因此证据指向新工具链/
SDK 元数据相关的兼容校验，不能断言只有改变偏移才能修复，也不应改依赖掩盖这个问题。
默认 Xcode 环境失败与配套 CLT 环境成功分别记录；项目默认编译配置没有被改写。

## 打包与安装

使用本次新编译的 7 个程序生成 `aarch64-apple-darwin` 原生包及 npm root/platform 包，
全部产物在证据目录下的 `dist/`。原生包验证了不用 Node/npm 也能启动、中文与空格路径、
共享配置及历史、未来 schema 拒绝且保留数据、真实终端启动，以及分别移除桌面/npm
测试载荷后另一入口仍可用。npm 包也单独通过要求真实 PTY 的 smoke。

另在临时 prefix 中真实执行 npm 本地安装，使用独立 npm 配置与缓存，不使用真实
发布凭据，不全局安装，不发布包。安装后的入口及依赖检查另存于安装验收日志。

实测 `golutra-agent` 和 `golutra-agent-tui` 两入口版本均为 `0.3.9`，帮助正常；
安装后的 Agent 使用 mock
provider 完成一次任务并返回 verification pass，安装后的 TUI 在真实 PTY 中完成
启动、渲染和退出。版本号未递增，这些是本地验收产物，不代表 npm registry 已更新。
汇总见 `package-acceptance-summary.json`。

本机原生归档 SHA-256：
`a2fb3b4f6948d86d3295a6dc9861e9048977f39187e537671d4cd43304862da9`。
npm 平台包 SHA-256：
`bb852e5681f5310e6841475b103b9ab84d3e4159b331a6cfabfa1826dae11ed8`。


之后的 [Agent 运行时审查](agent-runtime-review-2026-11-16.md) 继续修复后台结果归并、
大输出信息丢失、无历史摘要的压缩持久化和进程启动前取消。本阶段相关模块最终
1,044 项通过、8 项忽略；这是增量验证，不替换上面的全 workspace、SDK 和发布矩阵记录。
