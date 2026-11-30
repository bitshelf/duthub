# Renovate 双周 crate 升级检查

## 组成

| 文件 | 作用 |
| --- | --- |
| `.github/renovate.jsonc` | Renovate 仓库配置：只启用 cargo 管理器，minor+patch 升级归并为一个 PR，major 独立 PR，每轮随批次刷新 `Cargo.lock`，不自动合并。刻意不写 `schedule` 字段——self-hosted 模式下节奏由 workflow 的 cron 独占控制，两处都写会错位跳轮 |
| `.github/workflows/renovate.yml` | self-hosted Renovate：每月 1 日与 15 日 03:00 UTC（北京时间 11:00）运行；`RENOVATE_TOKEN` secret 未配置时跳过并提示，不会产生红叉 |
| `.github/workflows/crate-compile.yml` | 跨版本编译矩阵 `[MSRV(1.100), stable, nightly]`，全部 `windows-latest`：每条腿跑 `cargo check --workspace --all-targets --all-features`，stable 腿额外 `cargo build --workspace --all-features` |

## 触发节奏

1. **每月 1 日 / 15 日 03:00 UTC**：Renovate 检查 crates.io 新版本，创建或更新升级 PR（minor+patch 合并、major 独立、lockfile 维护单独一个）。
2. **Renovate 推送 `renovate/**` 分支或开 PR 时**：自动触发跨版本编译矩阵。
3. **每月 1 日 / 15 日 03:30 UTC**：`crate-compile.yml` 对已提交的 `Cargo.lock` 兜底编译一次，没有升级也会跑。
4. 两个 workflow 均支持 Actions 页手动 `workflow_dispatch`。

## 凭据（RENOVATE_TOKEN）

Renovate 使用 fine-grained PAT `duthub-renovate-bot`，以仓库 secret `RENOVATE_TOKEN` 注入。

- **权限**：Contents 读写、Pull requests 读写、Issues 读写、Metadata 只读。
- **为什么不能用内置 GITHUB_TOKEN**：`GITHUB_TOKEN` 创建的 PR 与 push 不会触发其他 workflow（GitHub 的防递归规则），PAT 创建的才会——编译矩阵依赖 Renovate 分支的 push 事件触发，所以必须用 PAT。

### 续期流程

1. GitHub → Settings → Personal access tokens → Fine-grained tokens，新建同权限 PAT（或对旧 token 续期，GitHub 支持对已有 fine-grained token 执行 Regenerate/更新到期时间）。
2. 仓库 Settings → Secrets and variables → Actions → 编辑 `RENOVATE_TOKEN`，替换为新值。
3. Actions → Renovate → Run workflow 手动首跑确认。

## 已知限制与遗留

- **FXC 依赖 runner 镜像**：gpui 构建脚本需要 `fxc.exe`，回退链依赖 `windows-latest`/`windows-2025` 镜像恰好安装 SDK 10.0.26100.0。镜像换代时编译矩阵会 panic，届时参照 `release.yml` 的 "Locate fxc.exe" 步骤加探测兜底（`release.yml` 已内置该步骤）。
- **双触发**：Renovate 批次的 push 与 pull_request 各触发一次矩阵（每批 6 个 job）。可接受；想减半可只留 PR 触发。
- fork 场景 `.github/renovate.jsonc` 可能不被读取（Renovate 已知行为）；本仓库直推 main 不受影响。