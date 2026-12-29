//! Searchable index of Settings entries for the Settings overlay.
//!
//! The overlay sidebar search matches localized labels in both shipped
//! locales plus curated synonyms, so a Chinese query finds an English
//! label and vice versa. This module is pure data plus matching logic;
//! rendering lives in `settings_overlay`.

use crate::i18n::{self, Lang};
use crate::settings_overlay::SettingsPage;

/// One searchable Settings entry.
#[derive(Debug, Clone, Copy)]
pub struct SearchEntry {
    /// Settings page that owns the entry.
    pub page: SettingsPage,
    /// i18n key of the visible label.
    pub label_key: &'static str,
    /// Optional i18n key of a short description used for matching only.
    pub desc_key: Option<&'static str>,
    /// Lowercase synonyms in Chinese and English.
    pub keywords: &'static [&'static str],
}

impl SearchEntry {
    const fn new(
        page: SettingsPage,
        label_key: &'static str,
        desc_key: Option<&'static str>,
        keywords: &'static [&'static str],
    ) -> Self {
        Self {
            page,
            label_key,
            desc_key,
            keywords,
        }
    }
}

/// Page icon and title key shared by the navigation list and search results.
#[must_use]
pub const fn page_meta(page: SettingsPage) -> (&'static str, &'static str) {
    match page {
        SettingsPage::Domains => ("layers", "domainsTitle"),
        SettingsPage::Agent => ("spark", "agent"),
        SettingsPage::Mcp => ("link", "mcpSettingsTitle"),
        SettingsPage::Flash => ("hard-drive", "flashTitle"),
        SettingsPage::UsbDebug => ("usb", "usbDebugTitle"),
        SettingsPage::Relay => ("bolt", "relayTitle"),
        SettingsPage::Serial => ("terminal", "terminalTitle"),
        SettingsPage::Media => ("eye", "deviceMonitor"),
        SettingsPage::ToolDownloads => ("download", "toolsDownload"),
        SettingsPage::General => ("settings", "settings"),
        SettingsPage::RemoteHosts => ("globe", "remoteHostsTitle"),
        SettingsPage::About => ("info", "aboutTitle"),
    }
}

/// Searchable Settings catalog. Page-level entries are listed first.
pub const SEARCH_INDEX: &[SearchEntry] = &[
    // Domains
    SearchEntry::new(
        SettingsPage::Domains,
        "domainsTitle",
        Some("domainsSubtitle"),
        &[
            "domain",
            "domains",
            "group",
            "cgroup",
            "设备域",
            "分组",
            "共享镜像",
            "token",
        ],
    ),
    SearchEntry::new(
        SettingsPage::Domains,
        "domainImagesTitle",
        Some("domainImagesHint"),
        &["image", "firmware", "shared", "镜像", "共用", "固件"],
    ),
    // Agent
    SearchEntry::new(
        SettingsPage::Agent,
        "agent",
        None,
        &["acp", "goose", "智能体"],
    ),
    SearchEntry::new(
        SettingsPage::Agent,
        "agentSandboxTitle",
        Some("agentLocalTools"),
        &["sandbox", "mxc", "isolation", "隔离", "权限", "permission"],
    ),
    SearchEntry::new(
        SettingsPage::Agent,
        "agentRegistryTitle",
        None,
        &["registry", "注册表", "agent", "goose"],
    ),
    SearchEntry::new(
        SettingsPage::Agent,
        "agentRegistryProgram",
        Some("agentRegistryProgramPlaceholder"),
        &["program", "程序", "executable", "可执行文件", "path"],
    ),
    SearchEntry::new(
        SettingsPage::Agent,
        "agentRegistryArgs",
        Some("agentRegistryArgsPlaceholder"),
        &["args", "参数", "arguments"],
    ),
    SearchEntry::new(
        SettingsPage::Agent,
        "agentRegistryEnvKeys",
        Some("agentRegistryEnvPlaceholder"),
        &["env", "环境变量", "environment"],
    ),
    SearchEntry::new(
        SettingsPage::Agent,
        "agentEnvValueTitle",
        Some("agentEnvStateStored"),
        &["env", "环境变量", "keyring", "凭据库", "secret"],
    ),
    SearchEntry::new(
        SettingsPage::Agent,
        "agentModelProvider",
        Some("agentRuntimeActiveModel"),
        &["provider", "供应商", "llm", "model", "模型"],
    ),
    SearchEntry::new(
        SettingsPage::Agent,
        "providerName",
        None,
        &["provider", "供应商", "name", "名称"],
    ),
    SearchEntry::new(
        SettingsPage::Agent,
        "providerApiFormat",
        None,
        &["api", "format", "格式", "endpoint", "端点"],
    ),
    SearchEntry::new(
        SettingsPage::Agent,
        "providerModelList",
        None,
        &["model", "模型", "list", "列表"],
    ),
    SearchEntry::new(
        SettingsPage::Agent,
        "testProviderApi",
        None,
        &["test", "测试", "connection", "连接"],
    ),
    SearchEntry::new(
        SettingsPage::Agent,
        "agentModelName",
        Some("modelExample"),
        &["model", "模型", "name", "名称"],
    ),
    SearchEntry::new(
        SettingsPage::Agent,
        "agentModelToken",
        Some("agentModelTokenPlaceholder"),
        &["api key", "token", "密钥", "凭据"],
    ),
    // General settings
    SearchEntry::new(
        SettingsPage::General,
        "settings",
        Some("personalSettings"),
        &["general", "preferences", "偏好", "通用"],
    ),
    SearchEntry::new(
        SettingsPage::General,
        "displayAndInteraction",
        None,
        &["appearance", "显示", "交互", "ui"],
    ),
    SearchEntry::new(
        SettingsPage::General,
        "language",
        Some("languageDesc"),
        &["language", "语言", "i18n", "中文", "english", "英文"],
    ),
    SearchEntry::new(
        SettingsPage::General,
        "theme",
        Some("themeDesc"),
        &[
            "theme",
            "主题",
            "dark",
            "light",
            "暗色",
            "浅色",
            "外观",
            "mocha",
            "latte",
            "catppuccin",
            "tokyo",
            "one dark",
            "nord",
            "github",
            "配色",
            "护眼",
        ],
    ),
    SearchEntry::new(
        SettingsPage::General,
        "showCustomCommands",
        Some("showCustomCommandsDesc"),
        &["command", "命令", "按钮", "button", "toolbar"],
    ),
    SearchEntry::new(
        SettingsPage::General,
        "taskbarAlerts",
        Some("taskbarAlertsDesc"),
        &["taskbar", "任务栏", "alert", "告警", "托盘", "tray"],
    ),
    SearchEntry::new(
        SettingsPage::General,
        "workspaceDirTitle",
        Some("workspaceDirHint"),
        &["workspace", "workdir", "工作目录", "路径", "path", "dir"],
    ),
    SearchEntry::new(
        SettingsPage::General,
        "dutStorageGibTitle",
        Some("dutStorageGibHint"),
        &["storage", "存储", "配额", "quota", "disk", "磁盘", "容量"],
    ),
    SearchEntry::new(
        SettingsPage::General,
        "customCommands",
        None,
        &["command", "命令", "快捷", "quick", "按钮"],
    ),
    SearchEntry::new(
        SettingsPage::General,
        "addCommand",
        None,
        &["command", "命令", "添加", "add"],
    ),
    SearchEntry::new(
        SettingsPage::General,
        "commandName",
        None,
        &["command", "命令", "名称", "name"],
    ),
    SearchEntry::new(
        SettingsPage::General,
        "commandValue",
        None,
        &["command", "命令", "内容", "value"],
    ),
    SearchEntry::new(
        SettingsPage::General,
        "commandIcon",
        None,
        &["icon", "图标", "command", "命令"],
    ),
    SearchEntry::new(
        SettingsPage::Mcp,
        "mcpSettingsTitle",
        Some("mcpServiceSwitchDesc"),
        &["mcp", "agent", "access", "接入", "lan", "局域网"],
    ),
    SearchEntry::new(
        SettingsPage::Mcp,
        "mcpServicePanelTitle",
        Some("mcpServiceSwitchDesc"),
        &["mcp", "service", "服务", "access", "接入", "http"],
    ),
    SearchEntry::new(
        SettingsPage::Mcp,
        "agentAccessAuthSwitch",
        Some("mcpServiceSwitchDesc"),
        &["auth", "认证", "开关", "token", "enable", "启用"],
    ),
    SearchEntry::new(
        SettingsPage::Mcp,
        "agentAccessHttpPort",
        None,
        &["mcp", "http", "port", "端口", "监听", "random", "随机"],
    ),
    SearchEntry::new(
        SettingsPage::Mcp,
        "agentAccessLeaseTtl",
        None,
        &["lease", "租约", "ttl", "timeout", "超时"],
    ),
    SearchEntry::new(
        SettingsPage::Domains,
        "domainsTitle",
        Some("domainsSubtitle"),
        &[
            "domain",
            "域",
            "设备域",
            "credential",
            "凭据",
            "token",
            "密钥",
            "权限",
            "permission",
            "listener",
            "监听",
            "port",
            "端口",
        ],
    ),
    SearchEntry::new(
        SettingsPage::Mcp,
        "mcpLanAccess",
        Some("mcpLanAccessDesc"),
        &["mcp", "lan", "局域网", "network", "网络"],
    ),
    SearchEntry::new(
        SettingsPage::Mcp,
        "mcpLanAddress",
        Some("mcpLanNoIp"),
        &["mcp", "lan", "局域网", "ip", "地址"],
    ),
    SearchEntry::new(
        SettingsPage::Mcp,
        "mcpExperimentalFiles",
        Some("mcpFileTransferDesc"),
        &["mcp", "file", "文件", "transfer", "传输"],
    ),
    SearchEntry::new(
        SettingsPage::General,
        "agentCollaboration",
        Some("a2aGlobalDeprecated"),
        &["a2a", "agent", "协作", "collaboration"],
    ),
    SearchEntry::new(
        SettingsPage::General,
        "a2aAgentName",
        Some("a2aAgentNameLabel"),
        &["a2a", "agent", "名称", "name"],
    ),
    SearchEntry::new(
        SettingsPage::General,
        "a2aPort",
        None,
        &["a2a", "port", "端口"],
    ),
    SearchEntry::new(
        SettingsPage::General,
        "peerAgents",
        Some("peerCardUrl"),
        &["a2a", "peer", "远端", "remote", "agent card"],
    ),
    SearchEntry::new(
        SettingsPage::General,
        "alertsTitle",
        None,
        &["alert", "告警", "提醒", "notification", "弹窗"],
    ),
    SearchEntry::new(
        SettingsPage::General,
        "suppressedSourcesTitle",
        None,
        &["alert", "告警", "抑制", "mute", "忽略"],
    ),
    SearchEntry::new(
        SettingsPage::General,
        "configFiles",
        None,
        &["config", "配置", "json", "settings", "duts"],
    ),
    SearchEntry::new(
        SettingsPage::General,
        "saveConfig",
        None,
        &["save", "保存", "config", "配置"],
    ),
    SearchEntry::new(
        SettingsPage::General,
        "import",
        Some("importFailed"),
        &["import", "导入", "config", "配置"],
    ),
    SearchEntry::new(
        SettingsPage::General,
        "export",
        Some("exportFailed"),
        &["export", "导出", "config", "配置"],
    ),
    // Terminal
    SearchEntry::new(
        SettingsPage::Serial,
        "terminalTitle",
        Some("serialSub"),
        &["serial", "串口", "uart", "com", "terminal", "终端"],
    ),
    SearchEntry::new(
        SettingsPage::Serial,
        "terminalFont",
        Some("terminalFontShortcuts"),
        &["font", "字体", "terminal", "终端"],
    ),
    SearchEntry::new(
        SettingsPage::Serial,
        "fontFamilyLabel",
        Some("fontFamilyDesc"),
        &["font", "字体", "family", "mono", "等宽"],
    ),
    SearchEntry::new(
        SettingsPage::Serial,
        "fontSizeLabel",
        Some("fontSizeDesc"),
        &["font", "字号", "size", "zoom", "缩放"],
    ),
    SearchEntry::new(
        SettingsPage::Serial,
        "regexTitle",
        Some("regexHint"),
        &["highlight", "高亮", "regex", "正则", "prompt", "颜色"],
    ),
    SearchEntry::new(
        SettingsPage::Serial,
        "agentCommandMarker",
        Some("agentCommandMarkerHint"),
        &[
            "agent",
            "mcp",
            "marker",
            "标记",
            "注释",
            "高亮",
            "highlight",
        ],
    ),
    SearchEntry::new(
        SettingsPage::Serial,
        "regexPattern",
        None,
        &["regex", "正则", "pattern", "表达式"],
    ),
    SearchEntry::new(
        SettingsPage::Serial,
        "regexDescription",
        None,
        &["regex", "正则", "description", "说明"],
    ),
    SearchEntry::new(
        SettingsPage::Serial,
        "regexColor",
        None,
        &["color", "颜色", "regex", "高亮"],
    ),
    SearchEntry::new(
        SettingsPage::Serial,
        "serialAddRule",
        None,
        &["rule", "规则", "添加", "regex", "高亮"],
    ),
    SearchEntry::new(
        SettingsPage::Serial,
        "serialKeysTitle",
        None,
        &["keyboard", "键盘", "key", "按键", "mapping", "映射"],
    ),
    SearchEntry::new(
        SettingsPage::Serial,
        "serialEnterEnding",
        Some("serialEnterEndingHint"),
        &["enter", "回车", "crlf", "lf", "cr", "line ending", "行尾"],
    ),
    SearchEntry::new(
        SettingsPage::Serial,
        "serialBackspace",
        Some("serialBackspaceHint"),
        &["backspace", "退格", "ctrl-h", "0x08", "del", "0x7f"],
    ),
    SearchEntry::new(
        SettingsPage::Serial,
        "cursorTitle",
        None,
        &["cursor", "光标", "caret", "终端"],
    ),
    SearchEntry::new(
        SettingsPage::Serial,
        "cursorStyle",
        None,
        &[
            "cursor",
            "style",
            "光标",
            "样式",
            "block",
            "underline",
            "bar",
            "hollow",
            "方块",
            "下划线",
            "竖线",
        ],
    ),
    SearchEntry::new(
        SettingsPage::Serial,
        "cursorForceStyle",
        None,
        &["cursor", "force", "光标", "强制"],
    ),
    SearchEntry::new(
        SettingsPage::Serial,
        "cursorBlink",
        None,
        &["cursor", "blink", "光标", "闪烁"],
    ),
    SearchEntry::new(
        SettingsPage::Serial,
        "cursorBlinkSpeed",
        None,
        &["cursor", "blink", "speed", "光标", "闪烁", "速度"],
    ),
    SearchEntry::new(
        SettingsPage::Serial,
        "cursorBlinkInterval",
        None,
        &["cursor", "blink", "interval", "ms", "光标", "闪烁", "间隔"],
    ),
    SearchEntry::new(
        SettingsPage::Serial,
        "cursorThickness",
        None,
        &["cursor", "thickness", "width", "光标", "粗细", "宽度"],
    ),
    SearchEntry::new(
        SettingsPage::Serial,
        "cursorRoundedCorners",
        None,
        &["cursor", "rounded", "corners", "光标", "圆角"],
    ),
    SearchEntry::new(
        SettingsPage::Serial,
        "cursorShader",
        None,
        &[
            "cursor", "shader", "glow", "pulse", "fade", "光标", "着色", "光晕", "脉冲",
        ],
    ),
    SearchEntry::new(
        SettingsPage::Serial,
        "hideMouseWhileTyping",
        None,
        &["hide", "mouse", "typing", "隐藏", "鼠标", "打字"],
    ),
    SearchEntry::new(
        SettingsPage::Serial,
        "selectionTitle",
        None,
        &["selection", "选区", "选择", "mouse", "鼠标", "terminal"],
    ),
    SearchEntry::new(
        SettingsPage::Serial,
        "terminalCopyOnSelect",
        None,
        &[
            "copy",
            "复制",
            "select",
            "选中",
            "selection",
            "mouse",
            "鼠标",
        ],
    ),
    SearchEntry::new(
        SettingsPage::Serial,
        "terminalPlayAnimationOnCopy",
        None,
        &["copy", "animation", "flash", "复制", "动画", "闪烁"],
    ),
    SearchEntry::new(
        SettingsPage::Serial,
        "terminalPasteOnRightClick",
        Some("terminalPasteOnRightClickHint"),
        &["right click", "paste", "右键", "粘贴", "menu", "菜单"],
    ),
    SearchEntry::new(
        SettingsPage::Serial,
        "terminalPasteOnMiddleClick",
        None,
        &["middle click", "paste", "wheel", "中键", "粘贴"],
    ),
    SearchEntry::new(
        SettingsPage::Serial,
        "terminalTrimTrailingWhitespaceOnPaste",
        None,
        &[
            "trim",
            "trailing",
            "whitespace",
            "paste",
            "粘贴",
            "空白",
            "去除",
            "换行",
        ],
    ),
    SearchEntry::new(
        SettingsPage::Serial,
        "selectionColorsTitle",
        None,
        &["selection", "color", "colors", "选区", "颜色", "高亮"],
    ),
    SearchEntry::new(
        SettingsPage::Serial,
        "selectionForeground",
        None,
        &["selection", "foreground", "fg", "选区", "前景", "颜色"],
    ),
    SearchEntry::new(
        SettingsPage::Serial,
        "selectionBackground",
        None,
        &["selection", "background", "bg", "选区", "背景", "颜色"],
    ),
    SearchEntry::new(
        SettingsPage::Serial,
        "scrollingTitle",
        None,
        &["scrolling", "scroll", "滚动", "滚轮"],
    ),
    SearchEntry::new(
        SettingsPage::Serial,
        "smoothScrolling",
        None,
        &["smooth", "scroll", "scrolling", "平滑", "滚动"],
    ),
    SearchEntry::new(
        SettingsPage::Serial,
        "scrollSpeedMultiplier",
        None,
        &["scroll", "speed", "multiplier", "滚动", "速度", "倍率"],
    ),
    SearchEntry::new(
        SettingsPage::Serial,
        "scrollWithWheelClick",
        None,
        &[
            "scroll",
            "wheel",
            "click",
            "autoscroll",
            "滚轮",
            "点击",
            "自动滚动",
        ],
    ),
    SearchEntry::new(
        SettingsPage::Serial,
        "ctrlScrollChangesFontSize",
        None,
        &[
            "ctrl", "scroll", "font", "size", "zoom", "滚轮", "字号", "缩放",
        ],
    ),
    SearchEntry::new(
        SettingsPage::Serial,
        "serialBufferTitle",
        None,
        &["buffer", "缓冲", "scrollback", "历史", "回滚"],
    ),
    SearchEntry::new(
        SettingsPage::Serial,
        "serialScrollback",
        Some("serialScrollbackHint"),
        &["scrollback", "滚动", "缓冲", "行数", "history"],
    ),
    SearchEntry::new(
        SettingsPage::Serial,
        "scrollOnOutput",
        Some("scrollOnOutputHint"),
        &["scroll", "滚动", "output", "输出", "底部"],
    ),
    SearchEntry::new(
        SettingsPage::Serial,
        "jumpLatest",
        Some("jumpHint"),
        &["jump", "跳转", "latest", "最新", "底部", "scroll"],
    ),
    // Flash tools
    SearchEntry::new(
        SettingsPage::Flash,
        "flashTitle",
        None,
        &["flash", "烧录", "firmware", "固件", "burn"],
    ),
    SearchEntry::new(
        SettingsPage::Flash,
        "flashPresets",
        Some("noFlashPresets"),
        &["preset", "预设", "flash", "烧录"],
    ),
    SearchEntry::new(
        SettingsPage::Flash,
        "addFlashTool",
        None,
        &["add", "添加", "preset", "预设", "flash"],
    ),
    SearchEntry::new(
        SettingsPage::Flash,
        "presetName",
        None,
        &["preset", "预设", "name", "名称"],
    ),
    SearchEntry::new(
        SettingsPage::Flash,
        "presetExe",
        None,
        &["preset", "可执行文件", "exe", "program", "tool"],
    ),
    SearchEntry::new(
        SettingsPage::Flash,
        "flashDriver",
        Some("flashDriverHint"),
        &["driver", "驱动", "soc", "rockchip", "upgrade_tool"],
    ),
    SearchEntry::new(
        SettingsPage::Flash,
        "flashProbeRun",
        Some("flashProbeNoOutput"),
        &["probe", "测试", "test", "run", "运行"],
    ),
    // USB debug
    SearchEntry::new(
        SettingsPage::UsbDebug,
        "usbDebugTitle",
        Some("debugToolsHint"),
        &["usb", "debug", "调试", "adb", "hdc"],
    ),
    SearchEntry::new(
        SettingsPage::UsbDebug,
        "adbExecutable",
        None,
        &["adb", "android", "调试", "executable", "path"],
    ),
    SearchEntry::new(
        SettingsPage::UsbDebug,
        "hdcExecutable",
        None,
        &["hdc", "harmony", "鸿蒙", "executable", "path"],
    ),
    // Relay / control devices
    SearchEntry::new(
        SettingsPage::Relay,
        "relayTitle",
        None,
        &["relay", "继电器", "control", "控制设备", "power", "电源"],
    ),
    SearchEntry::new(
        SettingsPage::Relay,
        "relayBoard",
        Some("relayBindingHint"),
        &["board", "板卡", "设备", "list", "列表"],
    ),
    SearchEntry::new(
        SettingsPage::Relay,
        "addRelayBoard",
        None,
        &["add", "添加", "board", "板卡", "设备"],
    ),
    SearchEntry::new(
        SettingsPage::Relay,
        "name",
        None,
        &["name", "名称", "board", "板卡"],
    ),
    SearchEntry::new(
        SettingsPage::Relay,
        "channelCount",
        None,
        &["channel", "通道", "count", "数量", "板卡"],
    ),
    SearchEntry::new(
        SettingsPage::Relay,
        "relaySerialPort",
        None,
        &["serial", "串口", "port", "端口", "relay"],
    ),
    SearchEntry::new(
        SettingsPage::Relay,
        "controlDeviceDriver",
        Some("ch340RelayDriver"),
        &["driver", "驱动", "ch340", "适配", "adapter"],
    ),
    SearchEntry::new(
        SettingsPage::Relay,
        "relayDriver",
        Some("relayType"),
        &["driver", "驱动", "type", "类型", "relay"],
    ),
    SearchEntry::new(
        SettingsPage::Relay,
        "powerSupply",
        None,
        &["power", "电源", "供电", "supply"],
    ),
    SearchEntry::new(
        SettingsPage::Relay,
        "powerKey",
        Some("powerKeyShortSent"),
        &["power key", "电源键", "按键", "短按", "长按"],
    ),
    SearchEntry::new(
        SettingsPage::Relay,
        "reset",
        None,
        &["reset", "复位", "重启", "reboot"],
    ),
    SearchEntry::new(
        SettingsPage::Relay,
        "download",
        None,
        &["download", "maskrom", "recovery", "loader", "下载", "烧录"],
    ),
    SearchEntry::new(
        SettingsPage::Relay,
        "relayActions",
        Some("relayTest"),
        &["action", "动作", "relay", "继电器", "channel", "通道"],
    ),
    SearchEntry::new(
        SettingsPage::Relay,
        "deleteControlDevice",
        None,
        &["delete", "删除", "控制设备", "board", "板卡"],
    ),
    // Media / capture
    SearchEntry::new(
        SettingsPage::Media,
        "deviceMonitor",
        None,
        &[
            "monitor",
            "监控",
            "capture",
            "采集",
            "hdmi",
            "camera",
            "摄像头",
        ],
    ),
    SearchEntry::new(
        SettingsPage::Media,
        "ffmpegPath",
        None,
        &["ffmpeg", "video", "视频", "采集", "capture"],
    ),
    SearchEntry::new(
        SettingsPage::Media,
        "ffplayPath",
        Some("ffplayPathHint"),
        &["ffplay", "video", "视频", "预览", "preview"],
    ),
    SearchEntry::new(
        SettingsPage::Media,
        "listenAddress",
        Some("listenIpHint"),
        &["listen", "监听", "address", "地址", "ip", "port"],
    ),
    SearchEntry::new(
        SettingsPage::Media,
        "captureTools",
        None,
        &["capture", "采集", "tool", "工具", "ffmpeg"],
    ),
    SearchEntry::new(
        SettingsPage::Media,
        "captureDevicesTitle",
        Some("captureDevicesForDut"),
        &["capture", "采集", "device", "设备", "hdmi", "camera"],
    ),
    // Tool downloads
    SearchEntry::new(
        SettingsPage::ToolDownloads,
        "toolsDownload",
        None,
        &[
            "tool", "工具", "download", "下载", "goose", "ffmpeg", "adb", "hdc",
        ],
    ),
    SearchEntry::new(
        SettingsPage::ToolDownloads,
        "proxyTitle",
        Some("proxySaved"),
        &["proxy", "代理", "network", "网络", "download", "下载"],
    ),
    SearchEntry::new(
        SettingsPage::ToolDownloads,
        "proxyMode",
        Some("proxyModeCustom"),
        &["proxy", "代理", "mode", "模式", "策略"],
    ),
    SearchEntry::new(
        SettingsPage::ToolDownloads,
        "proxyUrlLabel",
        Some("proxyUrlPlaceholder"),
        &["proxy", "代理", "url", "http", "socks5", "地址"],
    ),
    SearchEntry::new(
        SettingsPage::ToolDownloads,
        "saveProxy",
        None,
        &["proxy", "代理", "save", "保存"],
    ),
    // Remote hosts
    SearchEntry::new(
        SettingsPage::RemoteHosts,
        "remoteHostsTitle",
        Some("remoteHostsSubtitle"),
        &["remote", "远程", "ssh", "host", "主机", "server", "服务端"],
    ),
    SearchEntry::new(
        SettingsPage::RemoteHosts,
        "remoteHostsSection",
        None,
        &["host", "主机", "list", "列表", "remote"],
    ),
    SearchEntry::new(
        SettingsPage::RemoteHosts,
        "remoteAddHost",
        None,
        &["add", "添加", "host", "主机", "remote", "ssh"],
    ),
    SearchEntry::new(
        SettingsPage::RemoteHosts,
        "remoteLabelField",
        None,
        &["label", "名称", "显示名称", "host"],
    ),
    SearchEntry::new(
        SettingsPage::RemoteHosts,
        "remoteAddressField",
        None,
        &["address", "地址", "ssh", "user", "host", "port"],
    ),
    SearchEntry::new(
        SettingsPage::RemoteHosts,
        "remoteAuthField",
        Some("remoteRememberSecret"),
        &["auth", "认证", "password", "密码", "key", "私钥"],
    ),
    SearchEntry::new(
        SettingsPage::RemoteHosts,
        "remoteKeyPathField",
        None,
        &["key", "私钥", "path", "路径", "ssh"],
    ),
    SearchEntry::new(
        SettingsPage::RemoteHosts,
        "remoteShellField",
        None,
        &["shell", "远端 shell", "ssh"],
    ),
    SearchEntry::new(
        SettingsPage::RemoteHosts,
        "remoteSshAgent",
        Some("remoteSshAgentSocket"),
        &["ssh", "agent", "代理", "socket", "套接字"],
    ),
    // About
    SearchEntry::new(
        SettingsPage::About,
        "aboutTitle",
        Some("trayTooltip"),
        &["about", "关于", "version", "版本", "info", "信息"],
    ),
    SearchEntry::new(
        SettingsPage::About,
        "aboutThirdPartyLicenses",
        None,
        &[
            "license", "licenses", "notice", "许可", "开源", "cascadia", "lucide",
        ],
    ),
];

/// Return matching entries ordered by label relevance then catalog order.
///
/// An empty or whitespace-only query matches nothing. All whitespace-separated
/// terms must match one label, description, or keyword; labels in both shipped
/// locales participate so queries are language independent. A multi-term query
/// may also satisfy a term from the owning page title, which scopes queries
/// such as `串口 正则` without flooding single-word results with every setting
/// on a matching page.
#[must_use]
pub fn search(query: &str) -> Vec<&'static SearchEntry> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return Vec::new();
    }
    let terms: Vec<&str> = query.split_whitespace().collect();
    let allow_page_context = terms.len() > 1;
    let mut hits: Vec<(u8, usize, &'static SearchEntry)> = SEARCH_INDEX
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            let score = entry_score(entry, &query, &terms, allow_page_context)?;
            Some((score, index, entry))
        })
        .collect();
    hits.sort_by_key(|(score, index, _)| (*score, *index));
    hits.into_iter().map(|(_, _, entry)| entry).collect()
}

fn entry_score(
    entry: &SearchEntry,
    query: &str,
    terms: &[&str],
    allow_page_context: bool,
) -> Option<u8> {
    if !terms
        .iter()
        .all(|term| entry_matches(entry, term, allow_page_context))
    {
        return None;
    }
    let labels = [
        i18n::t(Lang::ZH_CN, entry.label_key).to_lowercase(),
        i18n::t(Lang::EN_US, entry.label_key).to_lowercase(),
    ];
    if labels.iter().any(|label| label.starts_with(query)) {
        Some(0)
    } else if labels.iter().any(|label| label.contains(query)) {
        Some(1)
    } else {
        Some(2)
    }
}

fn entry_matches(entry: &SearchEntry, term: &str, allow_page_context: bool) -> bool {
    let (_, page_title_key) = page_meta(entry.page);
    contains_in_both(entry.label_key, term)
        || entry
            .desc_key
            .is_some_and(|key| contains_in_both(key, term))
        || entry.keywords.iter().any(|keyword| keyword.contains(term))
        || (allow_page_context && contains_in_both(page_title_key, term))
}

fn contains_in_both(key: &str, term: &str) -> bool {
    i18n::t(Lang::ZH_CN, key).to_lowercase().contains(term)
        || i18n::t(Lang::EN_US, key).to_lowercase().contains(term)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chinese_query_finds_english_label_and_vice_versa() {
        assert!(search("代理").iter().any(|entry| {
            entry.page == SettingsPage::ToolDownloads && entry.label_key == "proxyTitle"
        }));
        assert!(search("sandbox").iter().any(|entry| {
            entry.page == SettingsPage::Agent && entry.label_key == "agentSandboxTitle"
        }));
    }

    #[test]
    fn matching_is_case_insensitive() {
        assert_eq!(search("PROXY").len(), search("proxy").len());
        assert!(!search("PROXY").is_empty());
    }

    #[test]
    fn multi_term_requires_every_term() {
        let hits = search("终端 正则");
        assert!(hits.iter().any(|entry| entry.label_key == "regexTitle"));
        assert!(hits.iter().all(|entry| entry.page == SettingsPage::Serial));
        assert!(
            !hits
                .iter()
                .any(|entry| entry.label_key == "serialScrollback")
        );
    }

    #[test]
    fn page_title_ranks_first() {
        let hits = search("终端");
        let first = hits.first().expect("terminal page hit");
        assert_eq!(first.page, SettingsPage::Serial);
        assert_eq!(first.label_key, "terminalTitle");
        assert!(
            !hits
                .iter()
                .any(|entry| entry.label_key == "serialScrollback"),
            "single-term queries must not flood results with page-wide entries"
        );
        let serial_hits = search("串口");
        assert!(
            serial_hits
                .iter()
                .any(|entry| entry.page == SettingsPage::Serial
                    && entry.label_key == "terminalTitle")
        );
    }

    #[test]
    fn blank_and_unknown_queries_match_nothing() {
        assert!(search("   ").is_empty());
        assert!(search("zzz-no-such-setting").is_empty());
    }

    #[test]
    fn catalog_covers_every_page() {
        const PAGES: [SettingsPage; 11] = [
            SettingsPage::Agent,
            SettingsPage::Mcp,
            SettingsPage::Flash,
            SettingsPage::UsbDebug,
            SettingsPage::Relay,
            SettingsPage::Serial,
            SettingsPage::Media,
            SettingsPage::ToolDownloads,
            SettingsPage::General,
            SettingsPage::RemoteHosts,
            SettingsPage::About,
        ];
        for page in PAGES {
            assert!(
                SEARCH_INDEX.iter().any(|entry| entry.page == page),
                "missing search entries for {page:?}"
            );
            let (_, title_key) = page_meta(page);
            assert_ne!(i18n::t(Lang::ZH_CN, title_key), "(i18n missing)");
            assert_ne!(i18n::t(Lang::EN_US, title_key), "(i18n missing)");
        }
    }

    #[test]
    fn catalog_keys_exist_in_both_locales() {
        for entry in SEARCH_INDEX {
            for key in std::iter::once(entry.label_key).chain(entry.desc_key) {
                assert_ne!(
                    i18n::t(Lang::ZH_CN, key),
                    "(i18n missing)",
                    "missing zh-CN key {key}"
                );
                assert_ne!(
                    i18n::t(Lang::EN_US, key),
                    "(i18n missing)",
                    "missing en-US key {key}"
                );
            }
            for keyword in entry.keywords {
                assert_eq!(
                    keyword.to_lowercase(),
                    *keyword,
                    "keywords must be lowercase: {keyword}"
                );
            }
        }
    }
}
