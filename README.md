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

## Windows 源码编译

### 检查 Windows 版本

在 PowerShell 中查看 Windows 发布版本、系统 Build 和处理器架构。系统 Build 须为 26100 或更高。

```powershell
Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion' |
    Select-Object DisplayVersion, CurrentBuildNumber, UBR
[System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture
```

### 安装构建工具

安装 Git、MSVC、Windows SDK 和 Rustup。

```powershell
$wingetArgs = @('--exact', '--source', 'winget', '--silent',
    '--accept-package-agreements', '--accept-source-agreements')
$vc = if ([System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture -eq 'Arm64') {
    'Microsoft.VisualStudio.Component.VC.Tools.ARM64'
} else {
    'Microsoft.VisualStudio.Component.VC.Tools.x86.x64'
}
winget install @wingetArgs --id Git.Git
winget install @wingetArgs --id Microsoft.VisualStudio.2022.BuildTools --override "--quiet --wait --norestart --add Microsoft.VisualStudio.Workload.VCTools --add $vc --add Microsoft.VisualStudio.Component.Windows11SDK.22621"
winget install @wingetArgs --id Rustlang.Rustup
```

### 编译与运行

仓库通过 `rust-toolchain.toml` 固定 Rust `nightly-2026-11-26`，默认成员为 `apps/duthub`，rustup 在首次构建时会自动安装对应工具链与组件。已有源码时，在仓库根目录执行：

```powershell
git clone https://github.com/bitshelf/duthub.git
Set-Location duthub

# Debug 运行（保留控制台日志输出）
cargo run

# Release 运行（无控制台窗口）
cargo run --release

# 运行全部工作区测试
cargo test --workspace

# 本地全量门禁（fmt + clippy + test）
cargo xtask check
```

如需仅编译 Release 可执行文件，运行 `cargo build --release`，产物位于 `target\release\duthub.exe`。`gpui-pre` 默认会自动探测 Windows SDK 中的 `fxc.exe`，仅在探测失败时手动设置 `$env:GPUI_FXC_PATH`。

### 开发工具

typos、lychee、cargo-nextest 的版本固定在 `Cargo.toml` 的 `[workspace.metadata.bin]`，由 cargo-run-bin 安装到项目内 `.bin/`，不需要全局安装：

```bash
cargo bin --install
cargo bin typos --config .config/typos.toml
cargo bin lychee --config .config/lychee.toml README.md
cargo bin cargo-nextest list --workspace
```

Git 钩子由 prek 管理，prek 作为钩子运行器全局安装：

```bash
cargo install --locked prek --version 0.6.0
prek install
```

## Roadmap
 - [x] 支持 HDMI，camera 采集设备信息
 - [x] MCP
 - [ ] OpenOCD(CMSIS-DAP v2, FTDI MPSSE)
 - [ ] 支持 Agent(WIP)
 - [ ] 模拟鼠标，多点触控，模拟键盘
 - [ ] 支持 TUI
 - [ ] 支持 Debian
