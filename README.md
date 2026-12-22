# duthub — 串口调试工作台

使用 AI 编写的个人嵌入式 Linux Agent 调试工具

## 系统要求

- **Windows**：最低要求 **Windows 11（Build 26100 / 24H2 及以上，且系统已启用原生 Process Security Environment / PSEC 1.1+）**
- **不支持** Windows 7、Windows 10 以及未提供原生 PSEC 1.1 的早期 Windows 11 版本

## 使用

Windows 运行 `duthub.exe` 并启用 MCP 服务；agent 安装 skill，并通过 Streamable HTTP 连接 `duthub.exe`：

```bash
# 安装到当前项目
npx skills add bitshelf/duthub

# 或全局安装
npx skills add bitshelf/duthub -g
```

## 编译与运行

Windows 环境准备（版本检查、MSVC/SDK、Zig 与开发工具）详见 [Windows 源码编译与开发工具](docs/windows-build.md)。

仓库通过 `rust-toolchain.toml` 固定 Rust 版本，默认成员为 `apps/duthub`，rustup 在首次构建时会自动安装对应工具链与组件。已有源码时，在仓库根目录执行：

```powershell
git clone https://github.com/bitshelf/duthub.git
Set-Location duthub

# 一键安装项目级依赖：Zig、RustBot、BotGate、Spec Kit 及 .bin/ 开发工具（首次构建前执行一次）
cargo xtask setup

# Debug 运行（保留控制台日志输出）
cargo run

# Release 运行（无控制台窗口）
cargo run --release

# 运行全部工作区测试
cargo test --workspace

# 本地全量门禁（fmt + clippy + test，自动解析 .tools/zig/current）
cargo xtask check
```

如需仅编译 Release 可执行文件，运行 `cargo build --release`，产物位于 `target\release\duthub.exe`。`gpui-pre` 默认会自动探测 Windows SDK 中的 `fxc.exe`，仅在探测失败时手动设置 `$env:GPUI_FXC_PATH`。

## Roadmap
 - [x] 支持 HDMI，camera 采集设备信息
 - [x] MCP
 - [ ] OpenOCD(CMSIS-DAP v2, FTDI MPSSE)
 - [ ] 支持 Agent(WIP)
 - [ ] 模拟鼠标，多点触控，模拟键盘
 - [ ] 支持 TUI
 - [ ] 支持 Debian
