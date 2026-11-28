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

### 编译应用

ust stable 须为 1.100 或更高。已有源码时，在仓库根目录从 `$arch` 一行开始执行。重新编译前请先退出从该目录启动的 `duthub.exe`。

```powershell
git clone https://github.com/bitshelf/duthub.git
Set-Location duthub

$arch = if ([System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture -eq 'Arm64') { 'aarch64' } else { 'x86_64' }
$toolchain = "stable-$arch-pc-windows-msvc"
rustup update $toolchain
rustup run $toolchain rustc --version

$fxc = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\bin\*\x64\fxc.exe" |
    Sort-Object FullName -Descending | Select-Object -First 1 -ExpandProperty FullName
if (-not $fxc) { throw 'fxc.exe was not found in the Windows SDK.' }
$env:GPUI_FXC_PATH = $fxc
cargo "+$toolchain" build --locked --release --target-dir target -p duthub-desktop --bin duthub
```

编译产物为 `target\release\duthub.exe`。在仓库根目录运行 `& .\target\release\duthub.exe` 启动应用。

## Roadmap
 - [x] 支持 HDMI，camera 采集设备信息
 - [x] MCP
 - [ ] OpenOCD(CMSIS-DAP v2, FTDI MPSSE)
 - [ ] 支持 Agent(WIP)
 - [ ] 模拟鼠标，多点触控，模拟键盘
 - [ ] 支持 TUI
 - [ ] 支持 Debian