# duthub 开发约定

Rust 工作区，桌面应用使用 gpui-kit。修改前先读本文件，按任务范围补齐代码、测试和必要的契约文档。

## 构建与验收

- 源码与新增测试使用 Rust。Node 和 Perl 仅用于既有资产生成器。
- 工具链由 `rust-toolchain.toml` 固定为 `nightly-2026-11-26`；该 nightly 默认全局启用新一代 trait solver。遇到上游回归时用 `RUSTFLAGS=-Znext-solver=coherence` 临时退回，并在提交说明中记录原因。
- 工作区默认成员为 `apps/duthub`：Debug 运行 `cargo run`（保留控制台日志），Release 运行 `cargo run --release`（仅 Release 隐藏控制台窗口），全量测试运行 `cargo test --workspace`。
- Cargo 编译产物统一写入本仓库的 target/，禁止使用仓库外的 CARGO_TARGET_DIR（例外：Linux 远程构建机 `/home` 空间受限时允许使用 `CARGO_TARGET_DIR=/var/tmp/duthub-target`）。存在并行构建时，先确认目标目录和进程归属。
- 在仓库根目录运行 cargo xtask check。门禁依次检查 cargo fmt --all --check、cargo clippy --workspace --all-targets --all-features -- -D warnings（含 pedantic）与 cargo test --workspace。全功能验收另跑 cargo test --workspace --all-features。
- Git 钩子由 prek 管理（prek.toml）。首次克隆后运行 cargo install --locked prek --version 0.6.0（钩子运行器全局安装）、cargo bin --install（typos、lychee、cargo-nextest 装到项目内 .bin/，不要全局安装）与 prek install。pre-commit 检查与 cargo xtask check 一致的 fmt、clippy、测试，以及 typos 与合并冲突；pre-push 同样复核 fmt、clippy 与测试。
- 针对尚未 push 的历史提交缺陷，使用 `git commit --fixup=<origin_sha>` 并在验收后通过 `GIT_SEQUENCE_EDITOR=: git rebase -i --autosquash` 直接并入原引入提交，不保留独立的 `fix` commit。
- 只有涉及窗口渲染时才加 --desktop-self-test（或运行 cargo xtask self-test）。真实测试区分软件、原生 Windows 与硬件结果。涉及 unsafe 时运行目标相关的 cargo +nightly miri test，记录平台限制，Win32 路径补原生测试。
- Windows release 链接前确认对应 Duthub.exe / duthub-mcp.exe 已退出。遇到锁定或 PDB 竞争先核对正在运行的实例、构建路径和产物，不终止其他任务的进程。Windows 的 fxc.exe 由 gpui-pre 自动探测（GPUI_FXC_PATH、PATH、Windows SDK 注册表）与 CI 探测提供；不要在 .cargo/config.toml 中硬编码 SDK 路径。
- 保留既有行为验收与测试覆盖。断言仅随确认后的产品契约变更同步。需要串口输入、继电器、烧录或电源实动时，先核对 DUT、端口、通道和授权。提交说明写清改动及原因。不 push。
- 本仓库采用 GitHub Spec Kit（`.specify/memory/` + `.specify/specs/`）作为规范唯一真相源，搭配 RustBot 技能与 `bot-gate`（`bot-gate.toml`）做结构化质量门禁；不引入顶层 `specs/`、`openspec/` 或 `.codex/`。修改对外 `pub` API、IPC/MCP 协议、数据模型、状态机或安全边界时，须在同一次变更中同步更新对应 `.specify/specs/` 文档。

## Rust 与界面

- 自有源码、rustdoc、测试、脚本、生成器和 CI 的代码注释一律用英文，且禁止在注释或诊断文案中写历史变更日期（如 `2026-xx-xx`）。技术日志（`tracing::*`）、控制台打印（`println!`/`eprintln!`）、CLI 诊断、`#[ignore]` 原因、`panic!` 与测试失败消息也一律用英文，禁止代码打印中文。产品界面通过 `crate::i18n::label` / `message` 本地化，同步维护 `zh-CN.json` 和 `en-US.json`。
- 使用 Rust 官方格式与 `clippy::pedantic` 门禁。库用类型化 `Result`，定义错误优先 `thiserror`；应用与 CLI 入口用 `anyhow` 补充上下文。生产库代码禁止无理由 `.unwrap()`；`Mutex`/`RwLock` 用 `duthub_core::util::{lock,read,write}_unpoisoned` 或写明不变量的 `.expect(...)`。Lint 抑制一律用带 `reason` 的 `#[expect(...)]`，禁用 `#[allow(...)]`。
- 借用参数优先 `&str` 和切片；移除可避免的 `.clone()`、`.collect::<Vec<_>>()` 与 `push_str(&format!(...))` 中间分配；避免 >16 KiB 大栈数组。连续多分支 `if / else if` 优先用 `match`（含元组/守卫匹配），状态约束用枚举、新类型或 typestate，数值转换优先 `try_from` / `cast_signed` / `cast_unsigned` 替代有损 `as`。所有公开类型实现 `Debug`（含凭据/Token 的类型手写脱敏 `Debug`），合理标注 `#[must_use]` 与 `#[non_exhaustive]`，rustdoc 标识符加反引号并正确缩进列表续行。
- 同步锁的 guard 必须在 `.await` 前释放（工作区强制 `await_holding_lock = "deny"`）。阻塞 I/O 和长计算放到异步 API、`spawn_blocking` 或既有工作线程，并检查取消和资源收尾。
- 全部库 crate（`crates/*`）强制 `#![forbid(unsafe_code)]`，集成测试（`crates/*/tests/`）同样禁止 `unsafe`。平台 FFI `unsafe` 只允许出现在 `platform/duthub-platform/src/win32/`；`apps/*` 及 `platform/duthub-platform` 非 Windows 模块一律不得包含 `unsafe`。每个 `unsafe` 块或 `unsafe impl` 紧邻英文 `// SAFETY:` 注释，指出不变量及调用方或本地实现如何建立它；禁止模块级屏蔽 `undocumented_unsafe_blocks`。每个 `unsafe fn` 的 rustdoc 必须包含 `# Safety` 章节（`missing_safety_doc = "deny"`）。审核别名、初始化、线程约束、`Send`/`Sync`、`Drop` 和 unwind。
- 测试环境变量用 Command::env 启动隔离子进程，或为查询注入依赖。Tokio 的单线程运行时无法保证整个进程没有并发环境访问。
- UI 优先使用 gpui-kit 组件。输入状态跨帧保留，在外部模型或编辑目标变化时更新。异步选择结果回填前核对 DUT 和编辑范围。不要叠加告警与表单 Dialog，避免关闭错层。
- 引入按许可证需在产品内声明的第三方资产/依赖时，当次同步写入 `NOTICE` 与「关于」页（`apps/desktop/src/licenses.rs`）；合规前提下展示务必最简少字（默认仅列组件与协议，原文按需展开）。
- 参考 [Microsoft Pragmatic Rust Guidelines](https://microsoft.github.io/rust-guidelines/guidelines/checklist/)、[Rust API Guidelines](https://rust-lang.github.io/api-guidelines/checklist/)、[Rustonomicon](https://doc.rust-lang.org/nomicon/) 和 [std SAFETY 注释规范](https://std-dev-guide.rust-lang.org/policy/safety-comments.html)。

## 持久化与设备

- 配置固定在 exe 同级 .duthub/，缺失时逐文件补默认值并保留已有配置。桌面进程只加载一次 settings.json，损坏文件保留备份并报告。保存空 DUT 列表是有效操作。
- 工作目录优先级为 --workdir、已保存 workspaceDir、exe 所在目录。DUT 资料按稳定 DUT ID 确认所有权。运行数据放 .duthub/data/（快照、agents、Agent 会话、skill、exports），stdio 与桌面共用快照定位规则；每 DUT 目录仍在工作目录根。工具资产放 .duthub/tools/，解析顺序为显式路径、已下载路径、PATH。
- 保留现有 JSON、MCP 和 A2A 契约。Serde 持久化键沿用 camelCase，新默认字段应遵循现有 skip_serializing_if 约定。独立编辑只提交目标记录。令牌存系统 keyring，MCP 凭据落盘走 save_settings_secured。
- 桌面默认使用真实硬件。串口初次打开失败只报一次，曾连上后断线才退避重连。终端键入依赖设备回显，视口持有焦点并尊重设备设置的 ANSI 模式。
- 串口终端快照与审计流分离。原始 RX/TX 日志保持顺序、字节和完整收尾。供电动作前同步确认分段写入。日志回调释放 writer 锁后再发错误注记。
- 心跳草稿明确保存后生效，一轮探测按完整命令组校验。硬件租约拒绝和入队失败不计为设备失联。ADB/HDC 候选取实时枚举，历史绑定独立。
- 控制动作按稳定 DUT ID 路由，人工接管在真实 I/O 处复核已入队写入。按住测试的继电器 ON/OFF 使用同一物理通道，失焦、离开或关闭时必须释放。采集基于已保存绑定，同一输入只由一个所有者打开。

## Agent 与接入

- MCP HTTP 一律强制 Bearer。全局 `lanAccess` 是局域网总开关（默认开启）：DUT 专用端点仅在总开关开启且该 DUT 不在 `mcpLoopbackOnlyDuts` 时绑 `0.0.0.0`，否则绑 `127.0.0.1`；总开关关闭时所有 MCP 监听器只绑回环。授权使用实际监听器和已绑定 DUT。Token、租约句柄和审批是不同凭据，设备派发前复核。Plan 白名单同时用于发现和分发。
- 新 MCP 工具同步检查注册、Skill 生成和 API 契约。MCP Skill 工具返回正文，GUI 导出才写文件。串口写回执表示入队，实际执行由设备回显确认。
- Agent 会话按稳定 DUT ID 绑定，恢复草稿、结果和告警时保持原目标。启动期、运行期与停止期都要有明确的资源所有者。后台结果回填前核对代数，停止时清理访问凭据、监听器和子进程。
- 沙箱由 mxc-sdk 提供 OS 强制边界。先校验策略再创建单元。Windows 无默认环境继承时仍需 SYSTEMROOT，并把 LOCALAPPDATA 指向单元内部。不要恢复手写提权路径或为验证而自动降级隔离。
- 架构与规范入口见 [docs/README.md](docs/README.md)、[constitution.md](.specify/memory/constitution.md)、[.specify/specs/README.md](.specify/specs/README.md) 与 [bot-gate.toml](bot-gate.toml)。补充规则只保留当前有效且会影响后续修改的约束。
