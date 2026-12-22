# Windows 源码编译与开发工具

Windows 上从源码构建 `duthub` 所需的环境准备、Zig 依赖与项目级开发工具；日常构建与运行命令见 [README](../README.md)。

## 检查 Windows 版本

在 PowerShell 中查看系统版本、Build 号与处理器架构，确认 Build 不低于 `26100`：

```powershell
Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion' |
    Select-Object DisplayVersion, CurrentBuildNumber, UBR
[System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture
```

## 安装构建工具

通过 `winget` 安装 Git、MSVC、Windows SDK 与 Rustup：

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

## 安装 Zig

终端引擎 `libghostty-vt` 经 `ghostty-vt-sys` 静态编译链接，Windows 与 Linux 静态 `musl` 。Zig 版本与 SHA-256 校验和统一固定在 [`tools/xtask/src/main.rs`](../tools/xtask/src/main.rs) 中。

推荐在仓库根目录执行项目级自举命令，下载校验后解压至 `.tools/zig/current/`（已忽略，且独立于 `target/`，`cargo clean` 不会清除）：

```powershell
cargo xtask setup-zig
```

[`.cargo/config.toml`](../.cargo/config.toml) 已将 `ZIG` 默认指向 `.tools/zig/current/zig`（未设置 `force = true`，不覆盖显式环境变量）。自举完成后，`cargo run`、`cargo build --release`、`cargo test`、`cargo xtask check`、`prek` 与 `bot-gate` 均可自动找到该路径。如需改用 `PATH` 中的 `zig`，显式传入 `ZIG=zig`（PowerShell 为 `$env:ZIG = "zig"`）即可。

受限网络或离线环境下，可按需配置以下环境变量：

| 环境变量 | 用途 |
| --- | --- |
| `ZIG_MIRROR` | 自定义 Zig 下载镜像目录（供 `cargo xtask setup-zig` 使用，默认为 `ziglang.org` 对应版本目录） |
| `GHOSTTY_RELEASE_DIR` | 本地存放 `libghostty-vt` 官方源码包与离线依赖包的目录（供 `ghostty-vt-sys` 离线校验使用） |
| `GHOSTTY_RELEASE_URL` | 自定义 `libghostty-vt` 发布文件镜像地址 |

## 开发工具

`typos`、`lychee`、`cargo-nextest`、`rust-bot` 与 `bot-gate` 的版本固定在 [`Cargo.toml`](../Cargo.toml) 的 `[workspace.metadata.bin]`，由 `cargo-run-bin` 安装到项目内 `.bin/`；GitHub Spec Kit（`specify-cli`）与 Zig 由 `cargo xtask` 安装到已忽略的 `.tools/`，均无需全局安装。

```bash
# 完整环境自举（Zig + RustBot + BotGate + Spec Kit + .bin/ 工具）
cargo xtask setup

# 仅安装或校验 SDD 工具（RustBot 技能包、BotGate、Spec Kit CLI）
cargo xtask setup-sdd

# 安装并调用 .bin/ 工具（首次调用亦会自动安装）
cargo bin --install
cargo bin typos --config .config/typos.toml
cargo bin lychee --config .config/lychee.toml README.md
cargo bin cargo-nextest list --workspace
cargo bin bot-gate config validate bot-gate.toml
cargo bin bot-gate run fmt clippy arch-invariants
cargo bin rust-bot status
```

### Spec Kit 与 SDD 工作流

- `.specify/` 与 `.agents/skills/speckit-*/` 已随仓库提交（默认初始化为 `--integration agy`），克隆后即可使用。
- 技能工作流：`/speckit-constitution` → `/speckit-specify` → `/speckit-plan` → `/speckit-tasks` → `/speckit-implement` ⇄ `/speckit-converge`（迭代收敛直至报告 `Converged`）。
- `cargo xtask setup-sdd` 负责在新工作区补齐已忽略的 RustBot 技能包（`.agents/`）与项目级 `specify` CLI（`.tools/specify/bin/specify`，优先经 `uv` 安装，回退至 `python -m venv`）。
- 接入其他 Agent 时请使用 `--integration <name>`（替代旧版 `--ai`）；切勿执行 `specify init --force`，以免覆盖 `.specify/specs/` 目录约定。

### Git 钩子

Git 钩子由 `prek` 管理，作为钩子运行器全局安装：

```bash
cargo install --locked prek
prek install
```
