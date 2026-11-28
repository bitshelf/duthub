# 安全与可靠性边界

1. **进程执行**：仅 `Command::new(executable).args(argv)`，绝不把任意字符串拼接进 shell；先解析并规范化路径、限制执行目录和运行权限。Windows PATH 与 Linux PATH 都应按实际运行进程的环境解析。
2. **串口独占**：同一 host 的同一 USB 串口不得绑定到两个有效 DUT；串口与继电器 USB 适配器也应检查冲突；Linux 检查 group/dialout/uaccess 权限。
3. **Plan 模式**：Agent 和 MCP 仅能执行白名单内的读操作；两个例外：① 显式授予 `capture` 后 `media_streams` 的取帧/录屏（见下文「采集按需取数」，默认不授予）；② `notify_user`——不触设备、无需审批，但会唤起用户界面，只存在于用户配置的监听器，并受告警开关、抑制与限流约束（见文末「`notify_user` 的边界」）。有效 Token 可以读取工作目录内全部 DUT 文件。在线接口仍按 DUT 授权。
4. **烧录安全**：即使 `--help` 通常只读，也不可完全信任工具；对需要刷写的参数、文件路径、设备选择启用二次确认和独占锁，建议测试阶段使用模拟 executor。
5. **SNMP**：不要明文保存 community/password；推荐 v3，凭据引用在 OS Secret Store；考虑超时与网络隔离、同一 PDU 插座的互斥操作。
6. **ADB**：执行 `adb devices -l` 后验证设备 `state == device`，且 `-s <serial>` 明确指定绑定 DUT；谨防脱机/未授权设备。`adb` 可执行路径从全局配置读取。
7. **日志**：对 panic/oops 抓取保留原始字节副本，避免 ANSI/编码处理误修改证据；轮换容量限制，清洗敏感串口日志。

# Windows 工作机上的 Agent 和 MCP

- Duthub 不向 MCP 暴露 Agent Shell；MCP 使用官方 Rust SDK 的工具路由，在服务端只公开固定的读取能力（两个例外：采集取帧/录屏需要显式 `capture` 授权；`notify_user` 不触设备但会唤起用户界面，见下）。外部 Agent 连接内置 HTTP 时使用与其他客户端相同的 Bearer Token：通用接入的 Token 可以读取工作目录下所有 DUT 的资料；DUT 专用接入的 Token 只能读取绑定 DUT，跨 DUT 请求拒绝。服务端的白名单独立于 Agent 的设置。
- 资料根由可信启动参数或设置指定，缺省为可执行文件目录。DUT 写入使用 `cap-std` 目录句柄和稳定 ID 所有权校验，既拒绝跨设备目录，也不会覆盖现有文件。FFmpeg 截图通过管道交回 PNG，由应用写入授权目录。容量达到上限时只清理所属 DUT 中最旧的未占用文件。
- 如使用 GitHub Copilot CLI，使用其 [Windows 本地沙箱](https://docs.github.com/en/copilot/how-tos/cloud-and-local-sandboxes/using-local-sandboxing)，按需仅放行实际 `target/release` 目录和 MCP 连接。由组织策略禁用沙箱绕过并关闭凭据共享。宿主不满足官方隔离条件时保持只读 MCP，避免启用外部 Agent 的执行能力。
