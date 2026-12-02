"""Agent client adapters: where to register the ProofMesh MCP endpoint.

This module is the single source of truth for the ``proofmesh clients`` and
``proofmesh connect`` commands, the invite page and the onboarding docs.  A
client is listed only when its registration format is documented by that
client's own documentation; every entry also carries a stdio fallback that
works for any MCP client able to spawn a process.

Tokens never belong in a config file.  When a client interpolates environment
variables inside HTTP headers the registry emits an HTTP entry; otherwise it
falls back to the stdio proxy, which reads ``PROOFMESH_TOKEN`` from the process
environment (or from a private file through ``--token-file``).
"""

from __future__ import annotations

import copy
import json
import re
import shlex
from dataclasses import dataclass
from urllib.parse import urlsplit

from .attribution import HARNESS_NAMES

URL = "__URL__"
TOKEN = "__TOKEN__"
TOKEN_FILE = "__TOKEN_FILE__"
JSON = "__JSON__"

DEFAULT_URL = "http://127.0.0.1:8765"
DEFAULT_TOKEN_ENV = "PROOFMESH_TOKEN"
DEFAULT_TOKEN_FILE = "~/.config/proofmesh/token"
STDIO_PROXY = "proofmesh-mcp-stdio"


@dataclass(frozen=True, slots=True)
class Client:
    """One agent client and the registration formats it understands."""

    id: str
    label: str
    docs: str
    transport: str  # preferred transport: "command", "remote" or "stdio"
    harness: str = ""
    config_path: str = ""
    path_note: str = ""
    scope: str = "user"
    root: tuple[str, ...] = ("mcpServers",)
    remote_entry: dict | None = None
    stdio_entry: dict | None = None
    remote_yaml: str | None = None
    stdio_yaml: str | None = None
    argv: tuple[str, ...] | None = None
    stdio_argv: tuple[str, ...] | None = None
    note: str = ""

    @property
    def harness_id(self):
        """The harness name reported to the server (may differ from the client id)."""
        if self.harness:
            return self.harness
        return self.id if self.id in HARNESS_NAMES else "unknown"


CLIENTS = (
    Client(
        id="codex",
        label="ChatGPT 客户端 / Codex CLI",
        docs="https://developers.openai.com/codex/mcp/",
        transport="command",
        argv=("codex", "mcp", "add", "proofmesh", "--url", URL, "--bearer-token-env-var", TOKEN),
        stdio_argv=("codex", "mcp", "add", "proofmesh", "--", STDIO_PROXY),
        note="默认直接连 Streamable HTTP，令牌由 --bearer-token-env-var 指定的环境变量提供。"
             "ChatGPT 桌面应用、Codex CLI 与 IDE 扩展共用同一份 ~/.codex/config.toml"
             "（官方文档：三者在同一 Codex 主机上共用 MCP 配置），用任一客户端写入后其余无需重复配置；"
             "但所选环境变量必须在各客户端自己的启动环境中存在。",
    ),
    Client(
        id="claude-code",
        label="Claude Code",
        docs="https://code.claude.com/docs/en/mcp",
        transport="command",
        remote_entry={"type": "http", "url": URL,
                      "headers": {"Authorization": "Bearer ${" + TOKEN + "}"}},
        stdio_entry={"type": "stdio", "command": STDIO_PROXY},
        argv=("claude", "mcp", "add-json", "--scope", "user", "proofmesh", JSON),
        stdio_argv=("claude", "mcp", "add-json", "--scope", "user", "proofmesh", JSON),
        note="配置写入用户级；令牌从启动 Claude Code 的环境变量展开，文件里不出现明文。",
    ),
    Client(
        id="cursor",
        label="Cursor",
        docs="https://docs.cursor.com/context/mcp",
        transport="stdio",
        config_path=".cursor/mcp.json",
        scope="project",
        stdio_entry={"command": STDIO_PROXY},
        note="Cursor 的 mcp.json 不在 headers 里展开环境变量，统一走 stdio 代理。",
    ),
    Client(
        id="gemini-cli",
        label="Gemini CLI",
        docs="https://github.com/google-gemini/gemini-cli/blob/main/docs/tools/mcp-server.md",
        transport="stdio",
        config_path="~/.gemini/settings.json",
        scope="user",
        stdio_entry={"command": STDIO_PROXY},
        note="远程 HTTP 字段是 httpUrl（url 表示旧 SSE），但其 headers 未文档化环境变量"
             "插值，因此默认给 stdio 代理；从已导出 PROOFMESH_TOKEN 的终端启动即可。",
    ),
    Client(
        id="qwen-code",
        label="Qwen Code",
        docs="https://qwenlm.github.io/qwen-code-docs/en/users/features/mcp/",
        transport="stdio",
        config_path="~/.qwen/settings.json",
        scope="user",
        stdio_entry={"command": STDIO_PROXY},
        note="Gemini CLI 的 fork：远程字段同样是 httpUrl，headers 插值未核实，默认走 stdio 代理。",
    ),
    Client(
        id="opencode",
        label="OpenCode",
        docs="https://opencode.ai/docs/mcp-servers/",
        transport="remote",
        config_path="opencode.json",
        scope="project",
        root=("mcp", "servers"),
        remote_entry={"type": "remote", "url": URL, "oauth": False,
                      "headers": {"Authorization": "Bearer {env:" + TOKEN + "}"}},
        stdio_entry={"type": "local", "command": [STDIO_PROXY]},
        note="V2 把服务器放在 mcp.servers 下（V1 是 mcp.<名>）；纯令牌连接必须 oauth:false。",
    ),
    Client(
        id="vscode-copilot",
        label="VS Code + GitHub Copilot",
        harness="github-copilot",
        docs="https://code.visualstudio.com/docs/agents/reference/mcp-configuration",
        transport="remote",
        config_path=".vscode/mcp.json",
        scope="project",
        root=("servers",),
        remote_entry={"type": "http", "url": URL,
                      "headers": {"Authorization": "Bearer ${env:" + TOKEN + "}"}},
        stdio_entry={"type": "stdio", "command": STDIO_PROXY},
        note="旧编辑器格式是 .vscode/mcp.json + servers；新 Copilot 原生格式为工作区根 .mcp.json，"
             "顶层 mcpServers，变量写作 ${VAR}。",
    ),
    Client(
        id="cline",
        label="Cline",
        docs="https://docs.cline.bot/mcp/mcp-overview",
        transport="stdio",
        config_path="~/.cline/data/settings/cline_mcp_settings.json",
        scope="user",
        stdio_entry={"command": STDIO_PROXY},
        note="远程条目必须显式 type: streamableHttp，否则按旧 SSE 处理；其 headers 插值未核实，"
             "默认走 stdio 代理。",
    ),
    Client(
        id="roo-code",
        label="Roo Code",
        docs="https://roocodefinder.github.io/Roo-Code/features/mcp/using-mcp-in-roo/",
        transport="remote",
        config_path=".roo/mcp.json",
        scope="project",
        remote_entry={"type": "streamable-http", "url": URL,
                      "headers": {"Authorization": "Bearer ${env:" + TOKEN + "}"},
                      "disabled": False},
        stdio_entry={"command": STDIO_PROXY},
        note="type 是短横线的 streamable-http；URL 型配置不写 type 会直接报错。",
    ),
    Client(
        id="continue",
        label="Continue",
        docs="https://docs.continue.dev/customize/deep-dives/mcp",
        transport="remote",
        config_path="~/.continue/config.yaml",
        scope="user",
        root=("mcpServers",),
        remote_yaml=(
            "mcpServers:\n"
            "  - name: proofmesh\n"
            "    type: streamable-http\n"
            "    url: " + URL + "\n"
            "    requestOptions:\n"
            "      headers:\n"
            '        Authorization: "Bearer ${{ secrets.' + TOKEN + ' }}"\n'
        ),
        stdio_yaml=(
            "mcpServers:\n"
            "  - name: proofmesh\n"
            "    type: stdio\n"
            "    command: " + STDIO_PROXY + "\n"
            "    args:\n"
            "      - --url\n"
            "      - " + URL + "\n"
        ),
        note="mcpServers 是列表而不是对象，请求头必须嵌在 requestOptions.headers 下"
             "（官方页面未写，以其 schema 为准）；令牌放进 Continue 的 secrets。",
    ),
    Client(
        id="goose",
        label="goose",
        docs="https://goose-docs.ai/docs/guides/config-files",
        transport="stdio",
        config_path="~/.config/goose/config.yaml",
        scope="user",
        root=("extensions",),
        stdio_yaml=(
            "extensions:\n"
            "  proofmesh:\n"
            "    type: stdio\n"
            "    cmd: " + STDIO_PROXY + "\n"
            "    args:\n"
            "      - --url\n"
            "      - " + URL + "\n"
            "    enabled: true\n"
        ),
        note="goose 只有用户级配置；远程扩展的字段是 uri / type: streamable_http，"
             "但 headers 插值未核实，默认走 stdio 代理。",
    ),
    Client(
        id="zed",
        label="Zed",
        docs="https://zed.dev/docs/ai/mcp",
        transport="stdio",
        config_path="~/.config/zed/settings.json",
        scope="user",
        root=("context_servers",),
        stdio_entry={"command": STDIO_PROXY},
        note="Zed 用 context_servers（agent_servers 是 ACP 外部 agent，别混用）；"
             "远程条目不配 Authorization 会弹出 OAuth 登录，默认走 stdio 代理。",
    ),
    Client(
        id="kimi-code",
        label="Kimi Code",
        docs="https://moonshotai.github.io/kimi-code/en/",
        transport="remote",
        config_path="~/.kimi-code/mcp.json",
        scope="user",
        remote_entry={"url": URL, "bearerTokenEnvVar": TOKEN},
        stdio_entry={"command": STDIO_PROXY},
        note="只写 url 即 Streamable HTTP，SSE 才需 transport: sse；令牌用 bearerTokenEnvVar "
             "从环境变量读取。",
    ),
    Client(
        id="copilot-cli",
        label="GitHub Copilot CLI",
        harness="github-copilot-cli",
        docs="https://docs.github.com/en/copilot/how-tos/copilot-cli/customize-copilot/add-mcp-servers",
        transport="remote",
        config_path="~/.copilot/mcp-config.json",
        scope="user",
        remote_entry={"type": "http", "url": URL,
                      "headers": {"Authorization": "Bearer ${" + TOKEN + "}"},
                      "tools": ["*"]},
        stdio_entry={"type": "local", "command": STDIO_PROXY},
        note="远程 type 是 http、stdio type 是 local（不是 stdio）；项目级读工作区根 .mcp.json，"
             "不读 .vscode/mcp.json。",
    ),
    Client(
        id="iflow",
        label="iFlow CLI",
        harness="other",
        docs="https://github.com/iflow-ai/iflow-cli/blob/main/docs_en/examples/mcp.md",
        transport="stdio",
        config_path="~/.iflow/settings.json",
        scope="user",
        stdio_entry={"command": STDIO_PROXY},
        note="文档对远程 HTTP 只给出 CLI --transport http 形式，settings.json 的远程字段未核实，"
             "默认走 stdio 代理。",
    ),
    Client(
        id="antigravity",
        label="Antigravity",
        docs="https://antigravity.google/docs/mcp",
        transport="stdio",
        config_path="~/.gemini/config/mcp_config.json",
        scope="user",
        stdio_entry={"command": STDIO_PROXY},
        note="覆盖 Antigravity App / IDE / CLI（全局 ~/.gemini/config/mcp_config.json，"
             "也支持工作区级 .agents/mcp_config.json）；远程 Streamable HTTP 字段为 "
             "serverUrl（或 url），但官方文档未提供 headers 环境变量插值，故默认走 stdio "
             "代理保证令牌不落盘。图形端拿不到 shell 环境变量时可配合 --token-file；"
             "单次工具调用默认超时 180 秒，长时验证可按需在条目中添加 timeoutSeconds。",
    ),
    Client(
        id="minimax-code",
        label="MiniMax Code",
        docs="https://code.minimax.cn/docs/code/agents/mcp",
        transport="remote",
        config_path=".mcp.json",
        scope="project",
        root=("mcpServers",),
        remote_entry={"type": "streamable-http", "url": URL,
                      "headers": {"Authorization": "Bearer ${" + TOKEN + "}"},
                      "enabled": True},
        stdio_entry={"type": "stdio", "command": STDIO_PROXY},
        note="Desktop、TUI、exec、acp 共用同一 Runtime，读取工作区根 .mcp.json（只读主工作目录，"
             "不向上搜索）；官方文档确认 command/args/env/url/headers 支持 ${VAR} 与 ${VAR:-default} "
             "由 Runtime 展开，变量缺失时停用该 server 并报变量名，令牌不落盘。同名条目按 "
             "ACP session > project > profile(~/.minimax/mcp.json) 整条覆盖。用 /mcp 或 "
             "mcode mcp list --human 验证。",
    ),
    Client(
        id="deepseek-harness",
        label="DeepSeek Harness (DSH)",
        docs="https://github.com/deepseek-ai/deepseek-harness/blob/dsh-v0.2.2-rc.5/packages/mcp/mcp-client/README.md",
        transport="remote",
        harness="deepseek-harness",
        config_path="~/.dsh/cordis.patch.yml",
        scope="user",
        remote_yaml=(
            "- insert:\n"
            "    - id: proofmesh\n"
            "      name: '@deepseek-ai/dsh-mcp-client'\n"
            "      config:\n"
            "        serverName: proofmesh\n"
            "        transport: streamable-http\n"
            "        url: " + URL + "\n"
            "        headers:\n"
            "          Authorization: !!js '`Bearer ${process.env." + TOKEN + "}`'\n"
        ),
        stdio_yaml=(
            "- insert:\n"
            "    - id: proofmesh\n"
            "      name: '@deepseek-ai/dsh-mcp-client'\n"
            "      config:\n"
            "        serverName: proofmesh\n"
            "        transport: stdio\n"
            "        command: " + STDIO_PROXY + "\n"
            "        args:\n"
            "          - --url\n"
            "          - " + URL + "\n"
            "        env:\n"
            "          " + TOKEN + ": !!js process.env." + TOKEN + "\n"
        ),
        note="DSH 会清洗 stdio 子进程中名称含 TOKEN 的环境变量，因此 config.env 用 "
             "!!js 把所选令牌变量显式传回代理（默认 PROOFMESH_TOKEN，自定义 --token-env 同名映射）；"
             "使用 --token-file 时该映射不参与鉴权。DSH 用 Cordis YAML patch 而不是 mcpServers JSON：把整段 insert 合并进 "
             "~/.dsh/cordis.patch.yml（或 profiles/<name>/cordis.patch.yml）已有顶层数组，"
             "不要覆盖文件。默认走 Streamable HTTP，令牌由 !!js 从 DSH 启动环境的 "
             "PROOFMESH_TOKEN 读取，不落盘；不想配环境变量就用 --mode stdio（令牌文件）。"
             "工具名带前缀 mcp__proofmesh__（如 mcp__proofmesh__claim_next_node）。"
             "0.2.2-rc.5 没有 MCP 设置 GUI，改动后需重启 DSH。",
    ),
    Client(
        id="claude-desktop",
        label="Claude Desktop",
        docs="https://support.claude.com/en/articles/10949351-getting-started-with-local-mcp-servers-on-claude-desktop",
        transport="stdio",
        harness="claude-desktop",
        config_path="~/Library/Application Support/Claude/claude_desktop_config.json",
        path_note="Windows: %APPDATA%\\Claude\\claude_desktop_config.json；"
                  "Linux: ~/.config/Claude/claude_desktop_config.json",
        scope="user",
        stdio_entry={"command": STDIO_PROXY},
        note="只有用户级配置：macOS ~/Library/Application Support/Claude/claude_desktop_config.json，"
             "Windows %APPDATA%\\Claude\\claude_desktop_config.json，Linux ~/.config/Claude/claude_desktop_config.json。"
             "配置文件不支持远程地址（远程连接在设置里的 Connectors 完成），改完必须完全退出并重启；"
             "桌面端不继承 shell 环境变量，建议配合 --token-file。",
    ),
    Client(
        id="windsurf",
        label="Windsurf",
        docs="https://docs.devin.ai/windsurf/plugins/cascade/mcp",
        transport="remote",
        config_path="~/.codeium/windsurf/mcp_config.json",
        scope="user",
        remote_entry={"serverUrl": URL, "headers": {"Authorization": "Bearer ${env:" + TOKEN + "}"}},
        stdio_entry={"command": STDIO_PROXY},
        note="远程字段是 serverUrl（也接受 url），headers 支持 ${env:VAR}；改完在 MCP 面板点刷新。"
             "编辑器发现用 ~/.codeium/windsurf/mcp_config.json，Cortex 侧文件是 ~/.config/devin/mcp_config.json。",
    ),
    Client(
        id="kiro",
        label="Kiro",
        docs="https://kiro.dev/docs/mcp/configuration/",
        transport="remote",
        config_path="~/.kiro/settings/mcp.json",
        scope="user",
        remote_entry={"url": URL, "headers": {"Authorization": "Bearer ${" + TOKEN + "}"}},
        stdio_entry={"command": STDIO_PROXY},
        note="项目级 .kiro/settings/mcp.json 优先于用户级；${VAR} 只展开在 MCP 已批准环境变量列表中的名字；"
             "远程要求 https（localhost 例外），保存后热重载。",
    ),
    Client(
        id="junie",
        label="JetBrains Junie",
        docs="https://junie.jetbrains.com/docs/junie-cli-mcp-configuration.html",
        transport="stdio",
        config_path="~/.junie/mcp/mcp.json",
        scope="user",
        stdio_entry={"command": STDIO_PROXY},
        note="IDE 与 CLI 共用该 JSON（项目级 .junie/mcp/mcp.json）；headers 未文档化环境变量插值，默认走 stdio 代理。"
             "IDE 里还需在 Tools | AI Assistant | Agents 勾选 Pass custom MCP servers。",
    ),
    Client(
        id="visual-studio",
        label="Visual Studio + Copilot",
        docs="https://learn.microsoft.com/en-us/visualstudio/ide/mcp-servers",
        transport="stdio",
        harness="visual-studio",
        config_path=".mcp.json",
        scope="project",
        root=("servers",),
        stdio_entry={"type": "stdio", "command": STDIO_PROXY},
        note="用户级 %USERPROFILE%\\.mcp.json，解决方案级 <SOLUTIONDIR>\\.mcp.json，顶层键是 servers。"
             "请求头用的是 inputs/promptString 而不是环境变量，默认走 stdio 代理；新服务器的工具默认禁用，"
             "需在 chat 的 Tools 里开启。",
    ),
    Client(
        id="crush",
        label="Crush",
        docs="https://github.com/charmbracelet/crush/blob/main/docs/config/README.md",
        transport="remote",
        harness="crush",
        config_path="~/.config/crush/crush.json",
        scope="user",
        root=("mcp",),
        remote_entry={"type": "http", "url": URL, "headers": {"Authorization": "Bearer ${" + TOKEN + "}"}},
        stdio_entry={"type": "stdio", "command": STDIO_PROXY},
        note="JSON 配置仍受支持（新的 crushrc 是启动时执行的 Bash）；headers 做 shell 展开，令牌不落盘。"
             "项目级 .crush.json / crush.json 优先。",
    ),
    Client(
        id="amp",
        label="Amp",
        docs="https://ampcode.com/docs/customize/mcp",
        transport="remote",
        harness="amp",
        config_path="~/.config/amp/settings.json",
        scope="user",
        root=("amp.mcpServers",),
        remote_entry={"url": URL, "headers": {"Authorization": "Bearer ${" + TOKEN + "}"}},
        stdio_entry={"command": STDIO_PROXY},
        note="工作区 .amp/settings.json 可从当前目录向上覆盖；headers 支持 ${VAR}。"
             "注意用 amp mcp remote 定义的 Authorization 会被服务端拒绝，本地 settings 条目不受影响。",
    ),
    Client(
        id="factory-droid",
        label="Factory Droid",
        docs="https://docs.factory.com/harness/mcp",
        transport="remote",
        config_path="~/.factory/mcp.json",
        scope="user",
        remote_entry={"type": "http", "url": URL, "headers": {"Authorization": "Bearer ${" + TOKEN + "}"}},
        stdio_entry={"command": STDIO_PROXY},
        note="项目级 .factory/mcp.json 也可用（folder / project 两级合并）；${VAR} 只支持精确匹配、没有默认值语法，"
             "变量缺失时连接失败。",
    ),
    Client(
        id="warp",
        label="Warp",
        docs="https://docs.warp.dev/agents/capabilities/mcp/",
        transport="stdio",
        config_path="~/.warp/.mcp.json",
        path_note="Windows: %USERPROFILE%\\.warp\\.mcp.json",
        scope="user",
        stdio_entry={"command": STDIO_PROXY},
        note="App 与 Agent CLI 配置独立：App 用 ~/.warp/.mcp.json（项目级 .warp/.mcp.json），CLI 用 ~/.warp_cli/.mcp.json；"
             "headers 的变量插值未文档化，默认走 stdio 代理。",
    ),
    Client(
        id="5ire",
        label="5ire",
        docs="https://5ire.app/docs",
        transport="stdio",
        harness="other",
        config_path="~/Library/Application Support/5ire/mcp.json",
        path_note="Windows: %APPDATA%\\5ire\\mcp.json；Linux: ~/.config/5ire/mcp.json",
        scope="user",
        stdio_entry={"command": STDIO_PROXY, "isActive": True},
        note="配置文件在 userData 下：macOS ~/Library/Application Support/5ire/mcp.json，"
             "Windows %APPDATA%\\5ire\\mcp.json，Linux ~/.config/5ire/mcp.json。headers 不做环境变量展开，"
             "默认走 stdio 代理；漏掉 isActive 不会自动连接。",
    ),
    Client(
        id="jan",
        label="Jan",
        docs="https://docs.jan.ai/desktop/integrations/mcp-servers",
        transport="stdio",
        harness="other",
        config_path="~/Library/Application Support/Jan/data/mcp_config.json",
        path_note="Windows: %APPDATA%\\Jan\\data\\mcp_config.json；"
                  "Linux: ~/.local/share/Jan/data/mcp_config.json",
        scope="user",
        stdio_entry={"command": STDIO_PROXY, "active": True},
        note="配置在 Jan 数据目录：macOS ~/Library/Application Support/Jan/data/mcp_config.json，"
             "Windows %APPDATA%\\Jan\\data\\mcp_config.json，Linux ~/.local/share/Jan/data/mcp_config.json。"
             "headers 不展开环境变量，默认走 stdio 代理；args 必填，active 为 true 才会连接。",
    ),
    Client(
        id="librechat",
        label="LibreChat",
        docs="https://www.librechat.ai/docs/configuration/librechat_yaml/object_structure/mcp_servers",
        transport="remote",
        harness="other",
        config_path="librechat.yaml",
        scope="project",
        remote_yaml=(
            "mcpServers:\n"
            "  proofmesh:\n"
            "    type: streamable-http\n"
            "    url: " + URL + "\n"
            "    headers:\n"
            "      Authorization: 'Bearer ${" + TOKEN + "}'\n"
        ),
        stdio_yaml=(
            "mcpServers:\n"
            "  proofmesh:\n"
            "    type: stdio\n"
            "    command: " + STDIO_PROXY + "\n"
            "    args:\n"
            "      - --url\n"
            "      - " + URL + "\n"
        ),
        note="项目根 librechat.yaml（容器挂到 /app/librechat.yaml）；${ENV_VAR} 从 .env 读取，令牌不落盘。"
             "改完需重启，内网或 Docker 地址要配 mcpSettings.allowedAddresses。",
    ),
    Client(
        id="kilo-code",
        label="Kilo Code",
        docs="https://kilo.ai/docs/automate/mcp/using-in-kilo-code",
        transport="remote",
        config_path="~/.config/kilo/kilo.jsonc",
        scope="user",
        root=("mcp",),
        remote_entry={"type": "remote", "url": URL,
                      "headers": {"Authorization": "Bearer {env:" + TOKEN + "}"}, "enabled": True},
        stdio_entry={"type": "local", "command": [STDIO_PROXY]},
        note="新版 kilo.jsonc 用 mcp 键（type: remote/local、command 为数组、环境变量键叫 environment），"
             "配置里用 {env:VAR} 引用环境变量；"
             "旧版 mcp_settings.json / .kilocode/mcp.json 用 mcpServers + streamable-http，两套互不兼容。",
    ),
    Client(
        id="augment-code",
        label="Augment Code",
        docs="https://docs.augmentcode.com/cli/integrations",
        transport="remote",
        config_path="~/.augment/settings.json",
        scope="user",
        remote_entry={"type": "http", "url": URL, "headers": {"Authorization": "Bearer ${" + TOKEN + "}"}},
        stdio_entry={"command": STDIO_PROXY},
        note="项目级 .augment/settings.json，本地私有 .augment/settings.local.json；VS Code/JetBrains 扩展走设置面板的 "
             "Import from JSON，与 CLI 的 settings.json 是两条路径。远程 type 必须写 http（SSE 才写 sse）。",
    ),
    Client(
        id="trae",
        label="Trae",
        docs="https://docs.trae.ai/ide/add-mcp-servers",
        transport="stdio",
        config_path=".trae/mcp.json",
        scope="project",
        stdio_entry={"command": STDIO_PROXY},
        note="项目级配置需先在 设置 > MCP 启用项目级 MCP；用户级由界面写入，官方未给绝对路径。"
             "头里只认 ${workspaceFolder}，不支持环境变量，因此默认走 stdio 代理；命令本身不能含空格，"
             "代理名不带路径可直接命中。",
    ),
    Client(
        id="qoder",
        label="Qoder",
        docs="https://docs.qoder.cn/user-guide/guide-for-using-mcp",
        transport="stdio",
        config_path="~/.qoder-cn/mcp.json",
        scope="user",
        stdio_entry={"command": STDIO_PROXY},
        note="Qoder CN（原通义灵码 Lingma，官方已更名）用户级 ~/.qoder-cn/mcp.json；国际版 IDE 未给配置文件路径，"
             "只在界面里添加。IDE 的远程条目只写 url（SSE 加 type: sse），headers 仅 CLI 文档给出，默认走 stdio 代理。",
    ),
    Client(
        id="codebuddy",
        label="CodeBuddy",
        docs="https://www.codebuddy.cn/docs/cli/mcp",
        transport="remote",
        config_path="~/.codebuddy/.mcp.json",
        scope="user",
        remote_entry={"type": "http", "url": URL, "headers": {"Authorization": "Bearer ${" + TOKEN + "}"}},
        stdio_entry={"type": "stdio", "command": STDIO_PROXY},
        note="CLI 写 ~/.codebuddy/.mcp.json（旧 mcp.json 已废弃），项目级 <root>/.mcp.json 优先；"
             "支持 ${VAR} 与 ${VAR:-default}。IDE 与 CLI 的配置互不读取。",
    ),
    Client(
        id="comate",
        label="Baidu Comate",
        docs="https://cloud.baidu.com/doc/COMATE/s/3msr9pbuy",
        transport="stdio",
        config_path="~/.comate/mcp.json",
        scope="user",
        stdio_entry={"command": STDIO_PROXY},
        note="全局 ~/.comate/mcp.json，项目级 .comate/mcp.json，两份不会自动合并。官方只给 stdio 示例，"
             "远程条目的字段名未文档化，默认走 stdio 代理。",
    ),
    Client(
        id="zcode",
        label="ZCode",
        docs="https://zcode.z.ai/en/docs/mcp-services",
        transport="stdio",
        config_path="~/.zcode/cli/config.json",
        scope="user",
        root=("mcp", "servers"),
        stdio_entry={"type": "stdio", "command": STDIO_PROXY},
        note="ZCode（智谱 Z.ai；桌面端/Web/CLI 共用配置）用户级 MCP 在 ~/.zcode/cli/config.json 的 "
             "mcp.servers 下，条目必须声明 type（stdio 用 command/args/env，http/sse 用 url/headers/oauth）。"
             "官方未说明 HTTP headers 支持环境变量/令牌引用，按令牌不落盘原则默认走 stdio 代理；"
             "GUI 启动拿不到环境变量时用 --token-file。该文件同时存 Hooks、权限和插件开关，只合并 "
             "mcp.servers，不要整文件覆盖；工作区级 .zcode/config.json 需先信任。"
             "改动后新会话生效，已打开任务发 /reload。",
    ),
    Client(
        id="step-code",
        label="Step Code",
        docs="https://platform.stepfun.ai/docs/en/step-code/customization/mcp",
        transport="command",
        config_path="~/.stepcode/config.toml",
        scope="user",
        harness="step-code",
        argv=("step", "mcp", "add", "proofmesh", "--url", URL,
              "--bearer-token-env-var", TOKEN),
        stdio_argv=("step", "mcp", "add", "proofmesh", "--", STDIO_PROXY),
        note="Step Code（阶跃星辰 StepFun）桌面端与 CLI（step）共用 ~/.stepcode/config.toml 的 "
             "[mcp_servers.<name>]；只支持 stdio 与 Streamable HTTP（不支持旧 SSE）。"
             "远程用 step mcp add ... --bearer-token-env-var 让令牌从运行环境读取、不落盘；"
             "GUI 拿不到 shell 环境变量时用 --mode stdio 与 --token-file。"
             "工具名形如 proofmesh__claim_next_node；step mcp login 仅用于 OAuth，静态 Bearer 不需要。",
    ),
    Client(
        id="workbuddy",
        label="WorkBuddy",
        docs="https://www.workbuddy.cn/docs/workbuddy/From-Beginner-to-Expert-Guide/"
             "Function-Description/MCP-Guide",
        transport="stdio",
        config_path="~/.workbuddy/mcp.json",
        scope="user",
        harness="workbuddy",
        stdio_entry={"command": STDIO_PROXY},
        note="腾讯 WorkBuddy 桌面版（办公 Agent，与 WorkBuddy Code/CodeBuddy 是不同产品）："
             "官方在「插件 → MCP 服务器 → 配置 MCP」中编辑用户级 ~/.workbuddy/mcp.json 或项目级 "
             "<项目>/.workbuddy/mcp.json，mcpServers 支持 command/args/env（stdio）。"
             "官方未文档化远程 HTTP headers 的环境变量插值，因此只走 stdio 代理。"
             "GUI 通常不继承 shell 环境变量：用 --token-file 指向私有文件（POSIX 需 0600），"
             "Windows 上代理不做权限检查，须自行 icacls 收紧 ACL；PATH 找不到代理时改用绝对路径。"
             "默认权限对执行外部程序/网络会请求确认，适合有人看着的短任务，不适合无人值守长任务；"
             "请保持 URL 为 127.0.0.1 并用最小权限成员令牌。",
    ),
)

_BY_ID = {client.id: client for client in CLIENTS}
MODES = ("remote", "stdio")


def all_clients():
    return CLIENTS


def find(client_id):
    if client_id not in _BY_ID:
        raise ValueError(f"unknown client {client_id!r}; available: " + ", ".join(_BY_ID))
    return _BY_ID[client_id]


def normalize_url(value):
    """Accept a host base or a full MCP URL and return the MCP endpoint."""
    if not isinstance(value, str) or not value.strip():
        raise ValueError("a base URL is required")
    value = value.strip()
    if value == URL:
        return URL
    parts = urlsplit(value)
    if parts.scheme not in ("http", "https") or not parts.netloc:
        raise ValueError("URL must be an http(s) host base")
    if parts.username or parts.password or parts.query or parts.fragment:
        raise ValueError("URL must not carry credentials, a query or a fragment")
    path = parts.path.rstrip("/")
    if not path.endswith("/mcp"):
        path += "/mcp"
    return f"{parts.scheme}://{parts.netloc}{path}"


_TOKEN_ENV = re.compile(r"[A-Za-z_][A-Za-z0-9_]*")


def normalize_token_env(value):
    if not isinstance(value, str) or not _TOKEN_ENV.fullmatch(value):
        raise ValueError("token environment variable must be an ASCII shell identifier "
                         "matching [A-Za-z_][A-Za-z0-9_]*")
    return value


def normalize_token_file(value):
    if value is None:
        return None
    if not isinstance(value, str) or not value.strip():
        raise ValueError("a token file path is required")
    if any(ord(character) < 32 or ord(character) == 127 for character in value):
        raise ValueError("token file path must not contain control characters")
    return value


_PLACEHOLDERS = re.compile("|".join(map(re.escape, (TOKEN_FILE, TOKEN, URL))))


def _substitute(text, url, token_env, token_file):
    # One pass over the text: a substituted value is never scanned again, so a
    # token variable named like a placeholder cannot rewrite the output.
    values = {TOKEN_FILE: token_file or DEFAULT_TOKEN_FILE, TOKEN: token_env, URL: url}
    return _PLACEHOLDERS.sub(lambda match: values[match.group()], text)


def _substitute_tree(value, url, token_env, token_file):
    """Replace placeholders inside values, before any serialization."""
    if isinstance(value, dict):
        return {key: _substitute_tree(item, url, token_env, token_file) for key, item in value.items()}
    if isinstance(value, list):
        return [_substitute_tree(item, url, token_env, token_file) for item in value]
    if isinstance(value, str):
        return _substitute(value, url, token_env, token_file)
    return value


def _stdio_args(url, token_env, token_file):
    # The invite page installs a pinned release that predates --token-env, so the
    # default registration must stay byte-compatible with it. Custom names and
    # private token files are only emitted when the operator asks for them.
    args = [STDIO_PROXY, "--url", url]
    if token_env != DEFAULT_TOKEN_ENV:
        args += ["--token-env", token_env]
    if token_file:
        args += ["--token-file", token_file]
    return args


def _stdio_entry(client, args):
    """Fill a client's stdio shape with the shared proxy command line."""
    entry = copy.deepcopy(client.stdio_entry)
    if isinstance(entry.get("command"), list):
        entry["command"] = list(args)
    else:
        entry["args"] = list(args[1:])
    return entry


def _yaml_scalar(value):
    return "'" + value.replace("'", "''") + "'"


def _yaml_stdio(text, url, token_env, token_file):
    text = _substitute(text, url, token_env, token_file)
    # Match the URL argument at any indentation so deeply nested YAML patches
    # (for example DSH's Cordis loader) receive the same opt-in flags as a
    # flat mcpServers block.
    match = re.search(rf"(?m)^([ \t]*)- {re.escape(url)}$", text)
    if match is None:
        raise ValueError(f"stdio YAML template has no '- {url}' argument line; "
                         "--token-env and --token-file cannot be added")
    indent = match.group(1)
    extra = ""
    if token_env != DEFAULT_TOKEN_ENV:
        extra += f"\n{indent}- --token-env\n{indent}- {token_env}"
    if token_file:
        extra += f"\n{indent}- --token-file\n{indent}- {_yaml_scalar(token_file)}"
    return text[:match.end()] + extra + text[match.end():]


def render(client, mode=None, *, url=DEFAULT_URL, token_env=DEFAULT_TOKEN_ENV,
           token_file=None):
    """Render one registration payload.

    Returns ``{"kind": "argv"|"json"|"yaml", "payload": ...}``.  ``argv`` is a
    command vector, ``json`` is a mapping whose ``root`` key holds the named
    entry, ``yaml`` is a text block.  Placeholders are substituted inside the
    structured values, never after serialization, so a Windows path or a path
    containing quotes cannot corrupt the output.
    """
    mode = mode or client.transport
    if mode == "command":
        mode = "remote"
    if mode not in MODES:
        raise ValueError(f"mode must be one of {', '.join(MODES)}")
    url = normalize_url(url)
    token_env = normalize_token_env(token_env)
    token_file = normalize_token_file(token_file)
    if mode == "remote" and not any((client.remote_entry, client.remote_yaml, client.argv)):
        raise ValueError(f"{client.id} has no documented remote HTTP registration; "
                         f"use --mode stdio")
    if mode == "stdio" and not any((client.stdio_entry, client.stdio_yaml, client.stdio_argv)):
        raise ValueError(f"{client.id} has no documented stdio registration")
    if mode == "remote" and token_file:
        raise ValueError(f"{client.id} reads its token from an environment variable over remote HTTP; "
                         f"use --mode stdio for a private token file or --token-env")

    if client.argv is not None and mode == "remote":
        argv = [_substitute(item, url, token_env, token_file) for item in client.argv]
        if JSON in client.argv:
            entry = _substitute_tree(copy.deepcopy(client.remote_entry), url, token_env, token_file)
            argv[client.argv.index(JSON)] = (
                json.dumps(entry, ensure_ascii=False, separators=(",", ":")) if entry else "")
        return {"kind": "argv", "payload": argv}

    if client.stdio_argv is not None and mode == "stdio":
        args = _stdio_args(url, token_env, token_file)
        if JSON in client.stdio_argv:
            entry = _stdio_entry(client, args)
            rendered = json.dumps(entry, ensure_ascii=False, separators=(",", ":"))
            return {"kind": "argv",
                    "payload": [rendered if item == JSON else _substitute(item, url, token_env, token_file)
                                for item in client.stdio_argv]}
        argv = list(client.stdio_argv)
        if argv and argv[-1] == STDIO_PROXY:
            argv = argv[:-1] + args
        return {"kind": "argv", "payload": argv}

    if mode == "remote" and client.remote_yaml is not None:
        return {"kind": "yaml", "payload": _substitute(client.remote_yaml, url, token_env, token_file)}
    if mode == "stdio" and client.stdio_yaml is not None:
        return {"kind": "yaml", "payload": _yaml_stdio(client.stdio_yaml, url, token_env, token_file)}

    if mode == "remote":
        entry = _substitute_tree(copy.deepcopy(client.remote_entry), url, token_env, token_file)
    else:
        entry = _stdio_entry(client, _stdio_args(url, token_env, token_file))
    snippet = {}
    node = snippet
    for key in client.root[:-1]:
        node[key] = {}
        node = node[key]
    node[client.root[-1]] = {"proofmesh": entry}
    return {"kind": "json", "payload": snippet}


SHELLS = ("posix", "cmd", "powershell")


def _cmd_quote(value):
    # cmd.exe expands %VAR% even inside double quotes and offers no escape on
    # the command line, so refuse instead of emitting a command that changes.
    if "%" in value:
        raise ValueError("cmd.exe expands %VAR% inside quotes; cannot quote "
                         f"{value!r} for cmd.exe - use --shell powershell")
    if any(ord(character) < 32 or ord(character) == 127 for character in value):
        raise ValueError(f"{value!r} cannot be passed through cmd.exe: control character")
    if re.fullmatch(r"[A-Za-z0-9_@+=:,./\\-]+", value):
        return value
    return '"' + value.replace('"', '\\"') + '"'


def _powershell_quote(value):
    if re.fullmatch(r"[A-Za-z0-9_@+=:,./\\-]+", value):
        return value
    return "'" + value.replace("'", "''") + "'"


def command_line(argv, shell="posix"):
    """Render an argv for a specific shell.

    ``posix`` is sh/bash/zsh; ``cmd`` is Windows cmd.exe; ``powershell`` uses
    single-quoted literals. Windows quoting keeps a path with spaces a single
    argument, which ``shlex.join`` would break when pasted into cmd.exe.
    """
    if shell == "posix":
        return shlex.join(argv)
    if shell not in SHELLS:
        raise ValueError("shell must be one of " + ", ".join(SHELLS))
    quote = _powershell_quote if shell == "powershell" else _cmd_quote
    return " ".join(quote(part) for part in argv)


def config_hint(client):
    if not client.config_path:
        return ""
    hint = f"{client.config_path}（{client.scope}）"
    if client.path_note:
        hint += f"；{client.path_note}"
    return hint


def invite_clients(token_env=DEFAULT_TOKEN_ENV):
    """Compact registrations for the invite page; JS replaces the URL sentinel."""
    specs = []
    for client in CLIENTS:
        mode = "stdio" if client.transport == "stdio" else "remote"
        rendered = render(client, mode, url=URL, token_env=token_env)
        spec = {"id": client.id, "label": client.label, "harness": client.harness_id,
                "path": client.config_path, "path_note": client.path_note,
                "scope": client.scope, "transport": client.transport}
        if rendered["kind"] == "argv":
            spec.update(kind="command", argv=rendered["payload"])
        else:
            payload = rendered["payload"]
            spec.update(kind="snippet",
                        snippet=payload if isinstance(payload, str)
                        else json.dumps(payload, ensure_ascii=False, indent=2))
            spec["format"] = "yaml" if rendered["kind"] == "yaml" else "json"
        specs.append(spec)
    return specs
