# 文档导航

这里存放 `duthub` 的环境指南与配置示例。项目的设计规范统一维护在 [`.specify/specs/`](../.specify/specs/README.md)，避免多处重复导致过期。

## 快速入口

| 文档 | 说明 |
| --- | --- |
| [Windows 源码编译与开发工具](windows-build.md) | 系统版本检查、MSVC/SDK、Zig 自举、`.bin/` 工具与 Git 钩子 |
| [设计规范索引](../.specify/specs/README.md) | 架构、数据模型、IPC/MCP 协议、安全边界与功能规范 |
| [工程宪章](../.specify/memory/constitution.md) | 代码风格、错误处理、安全约束与工作流约定 |
| [协作规则](../AGENTS.md) | 构建、测试与界面相关的开发约束 |
| [质量门禁](../bot-gate.toml) | `bot-gate` 检查项与策略 |
| [`settings.json`](examples/settings.json)、[`duts.json`](examples/duts.json) | 配置文件示例，同时用作 `duthub-core` 往返序列化测试样例 |

## 维护约定

- 改动对外接口、协议、持久化结构或安全边界时，请同步更新 [`.specify/specs/`](../.specify/specs/README.md) 中对应的规范。
- 新工作区可通过 `cargo xtask setup-sdd` 补齐规范工具（完整环境自举用 `cargo xtask setup`），详见 [Windows 源码编译与开发工具](windows-build.md)。
