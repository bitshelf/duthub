# Client-Side Post-Reboot Terminal `resize` Hook

Duthub intentionally keeps VT100 `resize` support inside the **terminal layer** (`libghostty-vt` DSR `\033[6n` / XTWINOPS `\033[18t`) and keeps workflow guidance inside this **Skill** — **never** inside MCP tool logic and **never** via blind UART TX injection on connect/reboot.

For clients that support lifecycle hooks (such as **Claude Code**), you can install the optional `PostToolUse` reminder hook below. It **never** writes to the serial port itself; it only injects a short `additionalContext` reminder once a rebooted DUT reaches a normal Linux/Android shell prompt.

Other MCP clients (Codex, OpenCode, Cursor, Goose, Antigravity) follow the exact same rules directly from [`SKILL.md`](../SKILL.md) and [`recipes.md`](recipes.md).

## How the Hook Works

1. When you call a Duthub reboot action (`dut_control` `reset`/`power_cycle`/`power_on`, `dut_node` `reboot`, `adb_exec` `reboot`, or `serial_exec` rebooting into normal OS — excluding `reboot loader` / `reboot recovery` / `reboot bootloader`), the hook marks that `dutId` as `resize_pending` in a per-user private state file (`$XDG_STATE_HOME/duthub/`, `~/.cache/duthub/`, or `%LOCALAPPDATA%/duthub/`, mode `0700`/`0600`, written atomically without following symlinks).
2. When a subsequent `serial_exec`, `serial_read`, or `dut_status` runs for that `dutId`:
   - If the command already synced terminal size (`resize`, `stty rows`/`stty cols`, `TIOCSWINSZ`, or `export COLUMNS=`), `resize_pending` is cleared silently.
   - If the output looks like **U-Boot** (`=>`, `U-Boot`, `Hit any key`), **BootROM/MaskROM**, **Recovery/initramfs/rescue**, or **`login:`/`Password:`**, the hook stays **silent**.
   - If a **normal Linux/Android shell prompt** appears (or `dut_status` reports `serial.terminalContext` with `type == "shell"` and a changed `bootId` on systemd `>= 257`), the hook emits `hookSpecificOutput.additionalContext` **once** reminding the Agent to run Section 5b of `references/recipes.md` before debugging.

## 1. Save `.claude/hooks/duthub-post-reboot-resize.py`

```python
#!/usr/bin/env python3
"""Advisory Claude Code PostToolUse hook reminding Agents to resize after OS boot."""

import json
import os
import re
import sys
import tempfile
from pathlib import Path


def resolve_state_dir() -> Path:
    if os.name == "nt":
        local = os.environ.get("LOCALAPPDATA")
        base = Path(local) if local and os.path.isabs(local) else Path.home() / "AppData" / "Local"
        return base / "duthub"
    xdg_state = os.environ.get("XDG_STATE_HOME")
    if xdg_state and os.path.isabs(xdg_state):
        return Path(xdg_state) / "duthub"
    return Path.home() / ".cache" / "duthub"


STATE_DIR = resolve_state_dir()
STATE_FILE = STATE_DIR / "duthub-resize-state.json"

REBOOT_ACTIONS = {"reset", "power_cycle", "power_on"}
REBOOT_MODES = {"soft", "reset", "powerCycle"}

EXCLUDE_RE = re.compile(
    r"(?im)(?:^=>\s|U-Boot|Hit (?:any )?key to stop autoboot|\(initramfs\)|"
    r"\brecovery\b|\brescue\b|\bfastboot\b|\bMaskrom\b|\bLoader\b|"
    r"(?:^|\n)\s*[\w.-]*\s*login:\s*$|(?:^|\n)\s*Password:\s*$)"
)
PROMPT_RE = re.compile(
    r"(?m)(?:[\w.-]+@[\w.-]+:[^\r\n#$]*[$#]\s*$|(?:\d+\|)?console:[^\r\n#$]*[$#]\s*$|/\s*#\s*$)"
)
RESIZE_CMD_RE = re.compile(
    r"\b(?:resize|stty\s+(?:rows|cols)|TIOCSWINSZ|export\s+COLUMNS=)"
)
SOFT_REBOOT_RE = re.compile(
    r"(?:^|[;&|]\s*)(?:(?:busybox|systemctl|sudo)\s+)?(?:reboot|poweroff|halt|shutdown)\b"
)
SPECIAL_REBOOT_RE = re.compile(
    r"\breboot\s+(?:loader|bootloader|recovery|fastboot|maskrom)\b", re.I
)


def ensure_private_dir() -> bool:
    try:
        if STATE_DIR.is_symlink():
            return False
        STATE_DIR.mkdir(parents=True, exist_ok=True, mode=0o700)
        if os.name != "nt":
            flags = os.O_RDONLY | getattr(os, "O_DIRECTORY", 0) | getattr(os, "O_NOFOLLOW", 0)
            fd = os.open(STATE_DIR, flags)
            try:
                st = os.fstat(fd)
                if hasattr(os, "getuid") and st.st_uid != os.getuid():
                    return False
                if hasattr(os, "fchmod"):
                    os.fchmod(fd, 0o700)
            finally:
                os.close(fd)
        return True
    except OSError:
        return False


def load_state() -> dict:
    try:
        if STATE_FILE.is_symlink():
            return {}
        flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0)
        fd = os.open(STATE_FILE, flags)
        with os.fdopen(fd, "r", encoding="utf-8") as handle:
            data = json.load(handle)
        return data if isinstance(data, dict) else {}
    except (OSError, ValueError):
        return {}


def save_state(state: dict) -> None:
    if not ensure_private_dir():
        return
    tmp_path = None
    try:
        fd, raw_tmp = tempfile.mkstemp(prefix=".resize-state-", suffix=".tmp", dir=STATE_DIR)
        tmp_path = Path(raw_tmp)
        if os.name != "nt":
            os.chmod(tmp_path, 0o600)
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            json.dump(state, handle)
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(tmp_path, STATE_FILE)
        tmp_path = None
    except OSError:
        if tmp_path is not None:
            try:
                tmp_path.unlink(missing_ok=True)
            except OSError:
                pass


def iter_serial_commands(tool_input: dict) -> list[str]:
    cmds: list[str] = []
    for key in ("text", "rebootCommand"):
        val = tool_input.get(key)
        if isinstance(val, str) and val:
            cmds.append(val)
    seq = tool_input.get("commands")
    if isinstance(seq, list):
        cmds.extend(item for item in seq if isinstance(item, str) and item)
    return cmds


def extract_text(tool_response) -> str:
    if isinstance(tool_response, str):
        return tool_response
    if isinstance(tool_response, dict):
        parts = []
        for key in ("output", "screen", "screenTail", "text"):
            val = tool_response.get(key)
            if isinstance(val, str):
                parts.append(val)
        lines = tool_response.get("lines")
        if isinstance(lines, list):
            parts.extend(str(item.get("text", "")) for item in lines if isinstance(item, dict))
        return "\n".join(parts)
    return ""


def emit_reminder(message: str) -> None:
    print(json.dumps({
        "hookSpecificOutput": {
            "hookEventName": "PostToolUse",
            "additionalContext": message,
        }
    }))


def main() -> None:
    try:
        event = json.load(sys.stdin)
    except ValueError:
        return
    if not isinstance(event, dict):
        return

    tool_name = str(event.get("tool_name", "")).rsplit("__", 1)[-1]
    tool_input = event.get("tool_input")
    if not isinstance(tool_input, dict):
        return
    tool_response = event.get("tool_response")
    dut_id = tool_input.get("dutId")
    if not isinstance(dut_id, str) or not dut_id:
        return

    state = load_state()
    entry = state.get(dut_id)
    if not isinstance(entry, dict):
        entry = {"pending": False, "bootId": None, "bootChanged": False}
        state[dut_id] = entry

    # Track reboot triggers and return immediately so we never remind on the reboot call itself.
    if tool_name == "dut_control" and tool_input.get("action") in REBOOT_ACTIONS:
        entry["pending"] = True
        entry["bootChanged"] = False
        save_state(state)
        return
    if tool_name == "dut_node" and tool_input.get("action") == "run" and tool_input.get("recipe") == "reboot":
        entry["pending"] = True
        entry["bootChanged"] = False
        save_state(state)
        return
    if tool_name == "adb_exec" and tool_input.get("op") == "reboot":
        entry["pending"] = True
        entry["bootChanged"] = False
        save_state(state)
        return
    if tool_name == "serial_exec":
        reboot_mode = tool_input.get("reboot")
        cmds = iter_serial_commands(tool_input)
        is_reboot = reboot_mode in REBOOT_MODES or any(
            SOFT_REBOOT_RE.search(cmd) and not SPECIAL_REBOOT_RE.search(cmd) for cmd in cmds
        )
        if is_reboot:
            entry["pending"] = True
            entry["bootChanged"] = False
            save_state(state)
            return
        if any(RESIZE_CMD_RE.search(cmd) for cmd in cmds):
            entry["pending"] = False
            entry["bootChanged"] = False
            save_state(state)
            return

    # Optional systemd >= 257 OSC 3008 bootId signal from dut_status.
    if tool_name == "dut_status" and isinstance(tool_response, dict):
        serial = tool_response.get("serial")
        ctx = serial.get("terminalContext") if isinstance(serial, dict) else None
        if isinstance(ctx, dict):
            boot_id = ctx.get("bootId")
            prev_boot_id = entry.get("bootId")
            if isinstance(boot_id, str) and boot_id:
                if isinstance(prev_boot_id, str) and prev_boot_id and prev_boot_id != boot_id:
                    entry["pending"] = True
                    entry["bootChanged"] = True
                entry["bootId"] = boot_id
            if entry.get("pending") and entry.get("bootChanged") and ctx.get("type") == "shell":
                active_boot_id = boot_id if isinstance(boot_id, str) and boot_id else entry.get("bootId")
                entry["pending"] = False
                entry["bootChanged"] = False
                save_state(state)
                if isinstance(active_boot_id, str) and active_boot_id:
                    emit_reminder(
                        f"DUT '{dut_id}' entered a normal shell with new bootId {active_boot_id[:8]}. "
                        "Before further debugging, sync terminal width using the resize recipe "
                        "(references/recipes.md Section 5b)."
                    )
                return
        save_state(state)
        return

    if not entry.get("pending") or tool_name not in {"serial_read", "serial_exec"}:
        save_state(state)
        return

    text = extract_text(tool_response)
    if not text or EXCLUDE_RE.search(text):
        save_state(state)
        return
    if PROMPT_RE.search(text):
        entry["pending"] = False
        entry["bootChanged"] = False
        save_state(state)
        emit_reminder(
            f"DUT '{dut_id}' rebooted and now appears to be at a shell prompt. "
            "Confirm it is a normal OS userspace shell (NOT U-Boot, Recovery, or initramfs), "
            "then run the terminal resize recipe (references/recipes.md Section 5b) before debugging."
        )
        return

    save_state(state)


if __name__ == "__main__":
    main()
```

## 2. Register in `.claude/settings.json`

```json
{
  "hooks": {
    "PostToolUse": [
      {
        "matcher": ".*__(dut_control|dut_node|adb_exec|dut_status|serial_exec|serial_read)$",
        "hooks": [
          {
            "type": "command",
            "command": "python3 .claude/hooks/duthub-post-reboot-resize.py"
          }
        ]
      }
    ]
  }
}
```
