# 数据模型

这一页回答：**duthub 在磁盘上放了什么、每个字段什么意思**。
可直接复制的完整样例见 [examples/](examples/)（`settings.json`、`duts.json`）。

## 三类数据，三个地方

| 类别 | 位置 | 里面有什么 |
| --- | --- | --- |
| 配置 | exe 旁 `.duthub/` | `settings.json`（全局设置）、`duts.json`（主机与 DUT 清单） |
| 运行数据 | `.duthub/data/` | MCP 快照、`agents.json`、Agent 会话与沙箱、导出的 skill、exports |
| DUT 资料 | 工作目录根 | 每台 DUT 的串口日志、镜像、反馈、截图/录像 |
| 机密 | 系统凭据库 | 模型 API key、A2A token、MCP Bearer token —— **永不写进 JSON** |

工作目录怎么定（`crates/duthub-core/src/store.rs`）：
命令行 `--workdir` > `settings.json` 的 `workspaceDir` > exe 所在目录。
它只决定每台 DUT 目录的位置；运行数据固定放在 `.duthub/data/`。
stdio 子进程用同一套规则找 `.duthub/data/runtime/mcp-state.json` 快照，旧版
`duthub-data/` 快照只读兼容。旧 `duthub-data/` 不会被自动迁移或删除。

## settings.json：全局设置

| 键 | 人话 |
| --- | --- |
| `version` | 配置格式版本 |
| `appearance` | 主题、界面语言、平台 |
| `terminal` | 终端外观与行为：字体、输出时滚动、跳到最新、命令栏、标签页样式、ANSI 转义是否入库 |
| `commands` | 终端快捷命令按钮（`name`/`value`/`icon`），点一下就往串口发 |
| `flashTools` | 烧录工具**预设**（名字 + 可执行文件路径 + `testArgs`）。预设是数据不是代码，调整不碰核心库 |
| `agent` | LLM provider 清单和当前选中的模型。API key 不在这里——在系统凭据库 |
| `tools` | `adbExecutable`/`hdcExecutable` 路径、ffmpeg 捕获参数、工具下载代理策略 |
| `a2a` | A2A 互联：本机 Agent 名字、端口（默认 8790）、peers 列表。token 永不出现在这里 |
| `workspaceDir` | 运行数据根目录；不填就用 exe 目录 |
| `dutStorageGib` | 每台 DUT 的存储配额（GiB），默认 10 |
| `alerts` | 全局告警：静音时段、按来源屏蔽 |
| `agentAccess` | Agent 接入总开关：HTTP 端口（默认 8797）、局域网开关、租约时长、agents 与 listeners 清单 |
| `serial` | 串口终端行为：提示词高亮规则、退格键、回车结尾、右键粘贴、选中即复制、回滚行数 |

书写约定：键全部 camelCase；**等于默认值的字段直接不写**（serde `skip_serializing_if`），
所以配置文件里只出现你改过的东西，老配置文件永远不用迁移。

## duts.json：主机与 DUT

根对象字段：`version`、`hosts`、`relayBoards`、`alertsByDut`、`garbledByDut`、`disabledMcpDuts`、`duts`。

- `hosts`：一台电脑一条记录——串口列表（`id`/`detail`/`vid`）和 ADB 设备列表，只描述「硬件在哪」。
- `relayBoards`：多台 DUT 共享的继电器板。
- `alertsByDut` / `garbledByDut`：每台 DUT 独立的弹窗告警与乱码检测开关（乱码检测只判波特率）。
- `duts`：DUT 本尊，见下。

### DutConfig：一台 DUT 的全部

| 键 | 人话 |
| --- | --- |
| `id` | **稳定 DUT ID**。一切的锚：数据按它归档、控制按它路由、Agent 会话按它绑定。显示名随便改，它不变 |
| `name` | 显示名 |
| `serial` | 串口：`host`+`port`+`baud`+`format`；可选 `referenceLog`（下次开机拿它当基准做启动分段）与 `splitLogs` |
| `adb` | USB 调试：`mode`、`host`、`serial`，`tool` 可选 `adb` 或 `hdc` |
| `relay` | 供电通道映射，三种形态二选一：`usb_serial`（串口直连继电器，如 CH340）/ `usb_board`（共享板）/ `snmp_pdu`（网络 PDU）。通道含 `power`/`reset`/`recovery`/`maskrom` |
| `mcp` | 这台 DUT 的 Agent 走哪种传输：`stdio`（本地子进程）或 `streamable_http`（URL） |
| `a2a` | 每 DUT A2A 端点：默认 `127.0.0.1:8790`，拒绝绑非 loopback 地址 |
| `flash` | 烧录：引用 `flashTools` 预设（`presetId`）或独立配置 |
| `media` | HDMI / 相机捕获开关与设备 |
| `heartbeat` | Agent 心跳探测命令组；Agent 可经 MCP `heartbeat.set` 更新 |

继电器按住测试的 ON/OFF 永远走同一物理通道；失焦、离开页面、关闭窗口时必须释放。

## 运行数据：`.duthub/data/` 与每 DUT 一个目录

```
.duthub/
├── settings.json  duts.json      ← 配置
├── tools/                        ← 下载的工具资产
├── logs/{audit,traces}/          ← 审计与 trace
└── data/                         ← 运行数据
    ├── runtime/mcp-state.json    ← 桌面写给 stdio 的快照（含 artifactRoot）
    ├── agents.json  agent-bindings.json
    ├── agent/dut/<hex>/          ← Agent 会话、沙箱、goose 配置
    ├── skill/                    ← 导出的 SKILL.md
    └── exports/                  ← 手动导出的配置副本

<工作目录>/
└── <DUT 目录>/
    ├── .duthub-dut-id          ← 归属锁：内容必须等于稳定 DUT ID，不符即拒绝访问
    ├── image/                  ← 固件镜像（.img / .bin / .iso）
    ├── 串口日志/
    │   ├── serial.txt          ← 持续日志：一直追加
    │   └── RK3576-001_20260918_114520.txt   ← 按开机分段：名字-序号-时间
    ├── feedback/               ← Agent 反馈（单条上限 64 KiB）
    ├── misc/、TEST/、压力&老化/
    └── images/                 ← duthub-transfer 传进来的镜像落这里
```

- **归属锁**：目录里有一个 `.duthub-dut-id` 文件；打开目录时校验内容与稳定 DUT ID 一致，
  防止两台 DUT 串数据。DUT ID 进路径时编码成十六进制，避开中文、Windows 保留名和路径分隔符。
- **日志文件命名**：
  - 持续模式：`串口日志/serial.txt` 一直追加。
  - 分段模式：`<DUT名>-<序号>_<时间>.txt`，序号由 `.log-sequence` 索引文件维护。
  - 归档模式：`dut-<hex>-<时间>-<pid>-<序号>.log`，文本 2 MiB 轮转、最多 20 份。
  - 旧的扁平 `sess-<dut>.log` 仍可读（只读兼容，不再新写）。
- **配额**：每 DUT 默认 10 GiB。空间不足时按文件名顺序淘汰最旧的、非活跃的文件；
  淘汰完还不够才报「容量已满」。用量统计缓存 2 秒，避免每次写入都全目录扫描。

## 凭据：永远不进 JSON

- 系统凭据库里三类条目：`duthub/model/<模型>`、`duthub/a2a/<dut>`、`duthub/mcp/<凭据>`
  （`crates/duthub-core/src/keys.rs`）。
- 保存配置走 `save_settings_secured`：先把非空 token 写进凭据库、清空字段、再原子落盘；
  启动时反向水合。导出配置时整个 agents 段直接清空，另有 fail-closed 扫描器兜底检查。
- SNMP PDU 密码、ACP 环境变量的**值**同理：配置里只存引用，明文只在凭据库。

## 持久化行为约定（改代码前必读）

- **原子写**：临时文件 + fsync + rename，不会出现写了一半的配置。
- 缺哪个配置文件就逐文件补默认值；**已有的文件绝不被重置**。
- `settings.json` 损坏：保留备份并向用户报告，不静默清空。
- 保存**空 DUT 列表是合法操作**，不要「帮忙」恢复。
- 独立编辑只提交目标记录；串口终端快照与审计流分离；原始日志保持顺序、字节与完整收尾。
