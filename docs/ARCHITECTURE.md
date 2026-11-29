# 架构

这一页回答一个问题：**duthub 由哪些部分组成、它们怎么协作**。
字段和文件级的细节在[数据模型](DATA_MODEL.md)，对外接口的细节在 [MCP 与 A2A 契约](API_CONTRACT.md)。

## 一句话说明白

duthub 是一个**本地优先**的串口设备调试工作台：你自己插线、自己看日志，数据不离开你的电脑；
同时它把「读日志、敲命令、控电源、传文件」封装成标准接口，让 AI Agent 在你授权的范围内替你动手。

## 全景图

```
硬件：串口 / 继电器板 / ADB 设备 / HDMI 采集卡
   ▲
   │ 独占打开（同一输入只有一个所有者）
本地服务层：duthub-device（会话/日志/事件）、duthub-control（继电器）、
            duthub-flash（烧录）、duthub-adb（枚举）、duthub-agent（模型探测）
   ▲
   │ 同步函数调用，GUI 直调不绕弯
桌面应用：apps/desktop（gpui-kit）—— 你看到的一切
   │
   ├── 对外开口 → duthub-mcp（MCP 工具面）、duthub-a2a（A2A 端点）、
   │              duthub-transfer（镜像上传接收）
   │                  ▲
   │                  │ Bearer 凭据 + 租约 + 审批令牌
   └──────── AI Agent（goose 等，跑在 mxc 沙箱里）
```

## 每个 crate 干一件事

| crate | 一句话 | 依赖 |
| --- | --- | --- |
| `duthub-core` | DUT 状态、配置结构、事件与共享契约。禁止 unsafe、不碰网络 | 无（叶子） |
| `duthub-device` | 串口运行时：开会话、事件总线、日志落盘。真实硬件走 tokio-serial，无硬件时回放内置剧本 | core |
| `duthub-control` | 继电器板驱动（CH340 协议）：上电、断电、reset 脉冲、长按电源键 | core |
| `duthub-flash` | 烧录工具的**安全测试**（只允许 `--help`/`--version` 一类参数）与受控烧录调用 | core |
| `duthub-adb` | 只读枚举：调 `adb devices -l` 解析在线设备，顺便做安卓截屏预览 | core |
| `duthub-agent` | 无界面的 Agent 辅助：探测 LLM provider、校验模型 base URL | core |
| `duthub-mcp` | MCP 服务器：stdio 与 Streamable HTTP 两种传输，16 个工具（见下文白名单） | core |
| `duthub-a2a` | 每 DUT 一个 A2A 端点：Agent Card + 最小 JSON-RPC 任务门，只放行 5 个证据工具 | core、mcp |
| `duthub-transfer` | 板卡镜像**接收**端：tus 可续传上传，BLAKE3/SHA-256 按需校验 | core |
| `duthub-tooldown` | 外部工具**下载**内核：sha256 钉死校验、zip-slip 拒绝、原子安装。刻意不依赖任何内部 crate | 无（叶子） |
| `duthub-sandbox` | OS 级沙箱封装（mxc-sdk）：Windows PSEC / Linux Bubblewrap / macOS Seatbelt，fail-closed | 无（叶子） |
| `apps/desktop` | gpui-kit 桌面应用（二进制名 `duthub`）：装配上面所有东西 + goose Agent 宿主 | 全部 |

依赖方向一句话：`core` 是叶子，所有 crate 靠它；`a2a` 复用 `mcp` 的工具执行核心；`desktop` 把一切装配起来。
真实串口能力放在 `real-hardware` feature 里（桌面默认开启；不开时用 `demo` 剧本回放，供无硬件测试）。

## 一次典型使用走一遍

1. **添加 DUT**：在「连接」页填串口号和波特率。duthub 生成一个**稳定 DUT ID**——以后改显示名、换串口都不变，所有数据按这个 ID 归档。
2. **开会话**：`DeviceService` 起一个会话。真实硬件下，串口字节直接喂进 alacritty 终端模拟器；每个会话有一条**专门的日志写线程**负责落盘（零日志丢失是最高约束，串口读取侧绝不碰磁盘）。
3. **按下「重启」**：`duthub-control` 通过继电器板拉 RESET 通道。需要落盘确认的边界动作（供电前）会同步等日志写线程的回执，保证审计流完整。
4. **让 Agent 上**：桌面为每台 DUT 启动一个 goose Agent 进程，外加一个临时端口的**只读** MCP 监听。Agent 想写串口、断电、烧录，必须走审批令牌；想逃出沙箱？没有出口。

## 谁在哪个线程上跑

| 线程 | 干什么 |
| --- | --- |
| UI 主线程 | gpui 单线程渲染；事件泵从设备广播通道收事件后触发重绘 |
| 设备服务 runtime | 2 条 Tokio 线程跑全部会话任务 |
| 每会话日志写线程 | 唯一做日志磁盘 I/O 的地方（`std::mpsc` 收消息） |
| MCP HTTP | 每监听器一条线程，各带一个 4-8 worker 的小 Tokio runtime |
| 快照写线程 | 每 ~2 秒把 MCP 状态快照落盘，内容没变就跳过 |
| Agent 会话线程 | 每台 DUT 一个 Agent 进程 + transcript 异步写线程 |
| device_watch | 60 秒轮询 `adb devices -l` / `hdc list targets` / `ffmpeg` 设备清单 |

## 安全边界：四道门

1. **凭据不落盘**。模型 API key、每 DUT A2A token、MCP Bearer token 都放在系统凭据库（Windows Credential Manager），配置文件里只有元数据；导出配置时主动清空这些段。
2. **出口最小化**。认证监听器只暴露 11 个只读 Plan 工具（`dut_list`、`serial_read`、`log_segment_read` 等）；写类工具（写串口、断电、烧录）只出现在用户自己配置的监听器上。局域网模式强制 Bearer 并带滑动窗口限流。
3. **动作要审批**。危险动作需要一次性审批令牌：5 分钟有效，绑定 DUT + 动作 + 参数哈希，拒绝过期与重放。
4. **进程关笼子**。Agent 子进程跑在 mxc-sdk 沙箱里，所有入口 fail-closed，没有「无沙箱回退」这个选项。

## 怎么验证改动

在仓库根目录用 Git Bash 跑 `scripts/regression`：`cargo fmt` + clippy（pedantic，警告即错误）+ 全量测试。
涉及窗口渲染加 `--desktop-self-test`；真实串口行为另跑实机测试。完整规则见 [AGENTS.md](../AGENTS.md)。
