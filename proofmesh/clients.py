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
        label="Codex CLI",
        docs="https://developers.openai.com/codex/mcp/",
        transport="command",
        argv=("codex", "mcp", "add", "proofmesh", "--url", URL, "--bearer-token-env-var", TOKEN),
        stdio_argv=("codex", "mcp", "add", "proofmesh", "--", STDIO_PROXY),
        note="默认直接连 Streamable HTTP，令牌由 --bearer-token-env-var 指定的环境变量提供。",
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


def _substitute(text, url, token_env, token_file):
    return (text.replace(TOKEN_FILE, token_file or DEFAULT_TOKEN_FILE)
                .replace(TOKEN, token_env)
                .replace(URL, url))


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
    marker = f"      - {url}"
    if marker not in text:
        return text
    extra = ""
    if token_env != DEFAULT_TOKEN_ENV:
        extra += f"\n      - --token-env\n      - {token_env}"
    if token_file:
        extra += f"\n      - --token-file\n      - {_yaml_scalar(token_file)}"
    return text.replace(marker, marker + extra, 1)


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
    if client.config_path:
        return f"{client.config_path}（{client.scope}）"
    return ""


def invite_clients(token_env=DEFAULT_TOKEN_ENV):
    """Compact registrations for the invite page; JS replaces the URL sentinel."""
    specs = []
    for client in CLIENTS:
        mode = "stdio" if client.transport == "stdio" else "remote"
        rendered = render(client, mode, url=URL, token_env=token_env)
        spec = {"id": client.id, "label": client.label, "harness": client.harness_id,
                "path": client.config_path, "scope": client.scope, "transport": client.transport}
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
