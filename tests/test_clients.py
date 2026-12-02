"""Client adapters: registry integrity, registration snippets and the CLI."""

import json
import re
import shlex
import subprocess
import sys

import pytest

from proofmesh import cli, clients
from proofmesh.attribution import HARNESS_NAMES
from proofmesh.dashboard import PAGE


def test_registry_is_well_formed():
    ids = [client.id for client in clients.all_clients()]
    assert len(ids) == len(set(ids))
    assert ids[:3] == ["codex", "claude-code", "claude-desktop"]
    for client in clients.all_clients():
        assert client.harness_id in HARNESS_NAMES, client.id
        assert client.docs.startswith("https://"), client.id
        assert client.transport in ("command", "remote", "stdio")
        assert client.remote_entry or client.remote_yaml or client.argv or client.stdio_entry \
            or client.stdio_yaml or client.stdio_argv, client.id


def test_every_client_renders_a_tokenless_registration():
    for client in clients.all_clients():
        rendered = clients.render(client)
        if rendered["kind"] == "argv":
            text = clients.command_line(rendered["payload"])
        elif rendered["kind"] == "json":
            text = json.dumps(rendered["payload"])
        else:
            text = rendered["payload"]
        assert "http://127.0.0.1:8765/mcp" in text, client.id
        assert "<TOKEN>" not in text and "Bearer sk-" not in text, client.id
        if client.transport == "stdio":
            assert clients.STDIO_PROXY in text, client.id
        else:
            assert "PROOFMESH_TOKEN" in text, client.id


def test_normalize_url_and_token_env():
    assert clients.normalize_url("https://mesh.example.org") == "https://mesh.example.org/mcp"
    assert clients.normalize_url("https://mesh.example.org/mcp/") == "https://mesh.example.org/mcp"
    assert clients.normalize_url("http://127.0.0.1:8765") == "http://127.0.0.1:8765/mcp"
    assert clients.normalize_url(clients.URL) == clients.URL
    for bad in ("", "ftp://host", "https://user:pw@host", "https://host/?q=1", "https://host/#f"):
        with pytest.raises(ValueError):
            clients.normalize_url(bad)
    assert clients.normalize_token_env("PM_TOKEN") == "PM_TOKEN"
    assert clients.normalize_token_env("_MESH") == "_MESH"
    for bad in ("", "1TOKEN", "TO-KEN", "TO KEN", "令牌", "TOKEN\n"):
        with pytest.raises(ValueError):
            clients.normalize_token_env(bad)
    assert clients.normalize_token_file(None) is None
    assert clients.normalize_token_file("D:\\private\\token") == "D:\\private\\token"
    for bad in ("", "   ", "a\nb: c", "token\x00"):
        with pytest.raises(ValueError):
            clients.normalize_token_file(bad)


def test_undocumented_transport_is_refused_with_a_hint():
    gemini = clients.find("gemini-cli")
    with pytest.raises(ValueError, match="stdio"):
        clients.render(gemini, "remote")
    cursor = clients.find("cursor")
    with pytest.raises(ValueError, match="stdio"):
        clients.render(cursor, "remote")
    with pytest.raises(ValueError, match="available"):
        clients.find("no-such-client")


def _split_cmd(command):
    return [m.group(1) or m.group(2) for m in re.finditer(r'"([^"]*)"|(\S+)', command)]


def _split_powershell(command):
    return [m.group(1).replace("''", "'") if m.group(1) is not None else m.group(2)
            for m in re.finditer(r"'((?:[^']|'')*)'|(\S+)", command)]


def test_command_quoting_matches_the_requested_shell():
    path = r"C:\Program Files\My Token"
    expected = ["codex", "mcp", "add", "proofmesh", "--", "proofmesh-mcp-stdio",
                "--url", "http://127.0.0.1:8765/mcp", "--token-file", path]
    payload = clients.render(clients.find("codex"), "stdio", token_file=path)["payload"]
    assert clients.command_line(payload, "posix") == shlex.join(expected)
    assert _split_cmd(clients.command_line(payload, "cmd")) == expected
    assert _split_powershell(clients.command_line(payload, "powershell")) == expected
    with pytest.raises(ValueError):
        clients.command_line(expected, "fish")
    for bad in ("%TEMP%", "a\nb"):
        with pytest.raises(ValueError):
            clients.command_line(["cmd", bad], "cmd")


@pytest.mark.skipif(sys.platform != "win32", reason="cmd.exe only")
def test_cmd_quoting_round_trips_through_cmd_exe(tmp_path):
    recorder = tmp_path / "argv.py"
    recorder.write_text("import json, sys\nprint(json.dumps(sys.argv[1:]))\n", encoding="utf-8")
    expected = [r"C:\Program Files\My Token", "a&b", "c=d", '{"type":"http","url":"https://h/mcp"}']
    line = clients.command_line([sys.executable, str(recorder), *expected], "cmd")
    run = subprocess.run(line, shell=True, text=True, capture_output=True, timeout=30)
    assert run.returncode == 0, run.stderr
    assert json.loads(run.stdout) == expected


def test_connect_outputs_a_shell_specific_command(capsys):
    path = r"C:\Program Files\My Token"
    assert cli.main(["connect", "--client", "codex", "--mode", "stdio",
                     "--token-file", path, "--shell", "cmd"]) == 0
    out = capsys.readouterr().out.strip().splitlines()[0]
    assert '"C:\\Program Files\\My Token"' in out
    assert _split_cmd(out)[-1] == path
    assert cli.main(["connect", "--client", "codex", "--mode", "stdio",
                     "--token-file", path, "--shell", "powershell"]) == 0
    out = capsys.readouterr().out.strip().splitlines()[0]
    assert _split_powershell(out)[-1] == path
    assert cli.main(["connect", "--client", "codex", "--mode", "stdio",
                     "--token-file", path, "--shell", "posix"]) == 0
    assert shlex.split(capsys.readouterr().out.strip().splitlines()[0])[-1] == path
    assert cli.main(["connect", "--client", "codex", "--url", "https://team.example.org",
                     "--shell", "cmd"]) == 0
    assert "https://team.example.org/mcp" in capsys.readouterr().out


def test_connect_prints_registration_for_each_kind(capsys):
    assert cli.main(["connect", "--client", "codex", "--shell", "posix"]) == 0
    out = capsys.readouterr().out
    assert out.splitlines()[0] == (
        "codex mcp add proofmesh --url http://127.0.0.1:8765/mcp --bearer-token-env-var PROOFMESH_TOKEN")

    assert cli.main(["connect", "--client", "cursor", "--json"]) == 0
    payload = json.loads(capsys.readouterr().out)
    assert payload["client"] == "cursor" and payload["config_path"] == ".cursor/mcp.json"
    assert "proofmesh-mcp-stdio" in payload["snippet"]

    assert cli.main(["connect", "--client", "continue"]) == 0
    out = capsys.readouterr().out
    assert "mcpServers:" in out and "requestOptions:" in out

    assert cli.main(["connect", "--client", "codex", "--mode", "stdio"]) == 0
    out = capsys.readouterr().out.splitlines()[0]
    assert "-- proofmesh-mcp-stdio --url" in out


def test_windows_paths_and_quotes_survive_serialization():
    for path in (r"D:\private\token", "C:\\a b\\token#1", 'C:/a"b/token'):
        payload = clients.render(clients.find("cursor"), "stdio", token_file=path)["payload"]
        args = payload["mcpServers"]["proofmesh"]["args"]
        assert args[args.index("--token-file") + 1] == path
        assert json.loads(json.dumps(payload)) == payload
    yaml = clients.render(clients.find("goose"), "stdio", token_file=r"D:\private dir\token#1")["payload"]
    assert "''" not in yaml and "'D:\\private dir\\token#1'" in yaml


def test_stdio_commands_carry_the_token_file():
    codex = clients.render(clients.find("codex"), "stdio", token_file="D:/private/token")["payload"]
    assert codex[codex.index("--token-file") + 1] == "D:/private/token"
    claude = clients.render(clients.find("claude-code"), "stdio", token_file="D:/private/token")["payload"]
    entry = json.loads(claude[-1])
    assert entry["args"][-2:] == ["--token-file", "D:/private/token"]
    opencode = clients.render(clients.find("opencode"), "stdio", token_file="D:/private/token")["payload"]
    command = opencode["mcp"]["servers"]["proofmesh"]["command"]
    assert command[-2:] == ["--token-file", "D:/private/token"]


RELEASE_FLAGS = {"--db", "--url", "--token", "--verifier-backend", "--max-minutes", "--max-calls",
                 "--allow-agent-approve-replan"}


def _stdio_text(rendered, client):
    if rendered["kind"] == "argv":
        for item in rendered["payload"]:
            if item.startswith("{") and clients.STDIO_PROXY in item:
                return " ".join(json.loads(item).get("args") or [])
        argv = rendered["payload"]
        if clients.STDIO_PROXY in argv:
            return " ".join(argv[argv.index(clients.STDIO_PROXY):])
        return " ".join(argv)
    if rendered["kind"] == "yaml":
        return rendered["payload"]
    node = rendered["payload"]
    for key in client.root:
        node = node[key]
    entry = node["proofmesh"]
    return " ".join(entry.get("args") or entry["command"])


def test_default_stdio_output_parses_on_the_pinned_release():
    # The invite page installs a pinned release whose proxy only accepts these
    # flags; a default registration must not introduce anything newer.
    for client in clients.all_clients():
        text = _stdio_text(clients.render(client, "stdio"), client)
        flags = {part for part in text.replace("\n", " ").split()
                 if part.startswith("--") and part != "--"}
        assert flags <= RELEASE_FLAGS, (client.id, flags - RELEASE_FLAGS)
        assert "--token-env" not in text and "--token-file" not in text, client.id
    for spec in clients.invite_clients():
        if spec["kind"] == "snippet":
            assert "--token-env" not in spec["snippet"], spec["id"]


@pytest.mark.parametrize("client_id,kind", [("cursor", "json"), ("gemini-cli", "json"),
                                             ("continue", "yaml"), ("goose", "yaml")])
def test_json_and_yaml_default_configs_parse_on_the_release(client_id, kind):
    client = clients.find(client_id)
    rendered = clients.render(client, "stdio")
    assert rendered["kind"] == kind
    flags = {part for part in _stdio_text(rendered, client).replace("\n", " ").split()
             if part.startswith("--") and part != "--"}
    assert flags <= RELEASE_FLAGS, flags - RELEASE_FLAGS


def test_custom_token_env_and_file_are_opt_in():
    for client in clients.all_clients():
        custom = _stdio_text(clients.render(client, "stdio", token_env="MESH_TOKEN"), client)
        assert "--token-env" in custom and "MESH_TOKEN" in custom, client.id
        private = _stdio_text(clients.render(client, "stdio", token_file="D:/private/token"), client)
        assert "--token-file" in private and "D:/private/token" in private, client.id


def test_custom_token_env_reaches_every_stdio_form():
    for client in clients.all_clients():
        rendered = clients.render(client, "stdio", token_env="MESH_TOKEN")
        text = clients.command_line(rendered["payload"]) if rendered["kind"] == "argv" \
            else rendered["payload"] if rendered["kind"] == "yaml" \
            else json.dumps(rendered["payload"])
        assert "--token-env" in text and "MESH_TOKEN" in text, client.id
        if rendered["kind"] == "json":
            node = rendered["payload"]
            for key in client.root:
                node = node[key]
            entry = node["proofmesh"]
            args = entry.get("args") or entry["command"]
            assert args[args.index("--token-env") + 1] == "MESH_TOKEN", client.id


def test_connect_honours_url_token_and_token_file(capsys):
    assert cli.main(["connect", "--client", "opencode", "--url", "https://mesh.example.org",
                     "--token-env", "MESH_TOKEN"]) == 0
    out = capsys.readouterr().out
    assert "https://mesh.example.org/mcp" in out and "env:MESH_TOKEN" in out
    assert cli.main(["connect", "--client", "zed", "--token-file", "/private/pm-token"]) == 0
    out = capsys.readouterr().out
    assert "--token-file" in out and "/private/pm-token" in out
    assert cli.main(["connect", "--client", "goose", "--token-file", "/private/pm-token"]) == 0
    out = capsys.readouterr().out
    assert "--token-file" in out and "/private/pm-token" in out
    assert cli.main(["connect", "--client", "cursor", "--token-file", "D:\\private\\token", "--json"]) == 0
    payload = json.loads(capsys.readouterr().out)
    args = json.loads(payload["snippet"])["mcpServers"]["proofmesh"]["args"]
    assert args[args.index("--token-file") + 1] == "D:\\private\\token"
    assert cli.main(["connect", "--client", "gemini-cli", "--mode", "remote"]) == 1
    assert "stdio" in capsys.readouterr().err
    assert cli.main(["connect", "--client", "absent"]) == 1
    assert "available" in capsys.readouterr().err


def test_remote_registration_refuses_a_private_token_file(capsys):
    for client in clients.all_clients():
        with pytest.raises(ValueError, match="stdio"):
            clients.render(client, "remote", token_file="D:/private/token")
        assert "--token-file" in _stdio_text(clients.render(client, "stdio", token_file="D:/private/token"), client), client.id
    assert cli.main(["connect", "--client", "claude-code", "--token-file", "D:/private/token"]) == 1
    assert "stdio" in capsys.readouterr().err


def test_placeholder_values_are_never_substituted_again():
    assert clients._substitute(clients.TOKEN, "http://127.0.0.1:8765/mcp", "__URL__", None) == "__URL__"
    assert clients._substitute(clients.TOKEN_FILE, "http://127.0.0.1:8765/mcp", "MESH_TOKEN", "__TOKEN__") == "__TOKEN__"
    payload = clients.render(clients.find("codex"), token_env="__URL__")["payload"]
    assert payload[-2:] == ["--bearer-token-env-var", "__URL__"]
    entry = json.loads(clients.render(clients.find("claude-code"), token_env="__URL__")["payload"][-1])
    assert entry == {"type": "http", "url": "http://127.0.0.1:8765/mcp",
                     "headers": {"Authorization": "Bearer ${__URL__}"}}


def test_stdio_yaml_without_a_url_line_is_refused():
    fake = clients.Client(id="fake", label="Fake", docs="https://example.invalid", transport="stdio",
                          stdio_yaml="mcpServers:\n  - name: proofmesh\n    command: " + clients.STDIO_PROXY + "\n")
    with pytest.raises(ValueError, match="argument line"):
        clients.render(fake, "stdio", token_env="MESH_TOKEN")


def test_clients_command_lists_every_entry(capsys):
    assert cli.main(["clients", "--json"]) == 0
    rows = json.loads(capsys.readouterr().out)["clients"]
    assert [row["id"] for row in rows] == [client.id for client in clients.all_clients()]
    assert all(row["harness"] in HARNESS_NAMES for row in rows)
    assert cli.main(["clients"]) == 0
    out = capsys.readouterr().out
    header = out.splitlines()[0]
    assert "HARNESS" in header
    for client in clients.all_clients():
        assert client.id in out
    for client_id, harness in (("vscode-copilot", "github-copilot"),
                               ("copilot-cli", "github-copilot-cli"), ("iflow", "other")):
        row = next(line for line in out.splitlines() if line.startswith(client_id))
        assert harness in row
    assert "认领时 harness 参数应填的值" in out


def test_invite_specs_reuse_the_registry():
    specs = clients.invite_clients()
    assert [spec["id"] for spec in specs] == [client.id for client in clients.all_clients()]
    for spec in specs:
        if spec["kind"] == "command":
            assert clients.URL in " ".join(spec["argv"])
        else:
            assert clients.URL in spec["snippet"]
            assert spec["path"]
    assert json.loads(json.dumps(specs)) == specs


def test_dashboard_embeds_registry_and_pops_the_selector():
    assert "<option value=\"codex\">" not in PAGE
    for client in clients.all_clients():
        assert client.id in PAGE
    marker = "const PM_CLIENTS = "
    start = PAGE.index(marker) + len(marker)
    embedded, _ = json.JSONDecoder().raw_decode(PAGE[start:])
    assert [entry["id"] for entry in embedded] == [client.id for client in clients.all_clients()]
    assert "el('invite-client').appendChild(option)" in PAGE
    assert 'id="client-config"' in PAGE and 'id="client-config-section"' in PAGE
    assert "el('client-config-section').hidden = !clientConfig" in PAGE
    for sink in ("innerHTML", "outerHTML", "insertAdjacentHTML", "document.write", "eval("):
        assert sink not in PAGE


def test_docs_list_every_client():
    root = __import__("pathlib").Path(__file__).resolve().parent.parent
    for name in ("README.md", "docs/MEMBER_ONBOARDING.md"):
        text = (root / name).read_text(encoding="utf-8")
        missing = [client.id for client in clients.all_clients() if client.id not in text]
        assert not missing, f"{name} is missing {missing}"


def test_antigravity_adapter_contract(capsys):
    from proofmesh.attribution import normalize_harness

    client = clients.find("antigravity")
    assert client.label == "Antigravity"
    assert client.docs == "https://antigravity.google/docs/mcp"
    assert client.transport == "stdio"
    assert client.config_path == "~/.gemini/config/mcp_config.json"
    assert client.scope == "user"
    assert client.harness_id == "antigravity"
    assert normalize_harness("Antigravity") == "antigravity"

    default_entry = clients.render(client)["payload"]["mcpServers"]["proofmesh"]
    assert default_entry == {
        "command": clients.STDIO_PROXY,
        "args": ["--url", "http://127.0.0.1:8765/mcp"],
    }

    custom_entry = clients.render(
        client,
        url="https://team.example.org/proofmesh",
        token_env="TEAM_PM_TOKEN",
        token_file=r"C:\Program Files\ProofMesh\token",
    )["payload"]["mcpServers"]["proofmesh"]
    assert custom_entry == {
        "command": clients.STDIO_PROXY,
        "args": [
            "--url", "https://team.example.org/proofmesh/mcp",
            "--token-env", "TEAM_PM_TOKEN",
            "--token-file", r"C:\Program Files\ProofMesh\token",
        ],
    }

    assert cli.main(["connect", "--client", "antigravity", "--url", "https://team.example.org", "--json"]) == 0
    payload = json.loads(capsys.readouterr().out)
    assert payload["client"] == "antigravity"
    assert payload["config_path"] == "~/.gemini/config/mcp_config.json"
    assert json.loads(payload["snippet"])["mcpServers"]["proofmesh"]["args"] == [
        "--url", "https://team.example.org/mcp"
    ]

    assert cli.main(["connect", "--client", "antigravity", "--mode", "remote"]) == 1
    assert "stdio" in capsys.readouterr().err

    assert cli.main(["clients"]) == 0
    row = next(line for line in capsys.readouterr().out.splitlines() if line.startswith("antigravity"))
    assert "antigravity" in row and "~/.gemini/config/mcp_config.json" in row


def test_deepseek_harness_and_minimax_code_adapters():
    minimax = clients.find("minimax-code")
    assert minimax.transport == "remote"
    assert minimax.config_path == ".mcp.json"
    assert minimax.scope == "project"
    assert minimax.harness_id == "minimax-code"
    entry = clients.render(minimax)["payload"]["mcpServers"]["proofmesh"]
    assert entry["type"] == "streamable-http"
    assert entry["url"] == "http://127.0.0.1:8765/mcp"
    assert entry["headers"]["Authorization"] == "Bearer ${PROOFMESH_TOKEN}"
    assert entry["enabled"] is True
    default_stdio = _stdio_text(clients.render(minimax, "stdio"), minimax)
    assert "--token-env" not in default_stdio and "--token-file" not in default_stdio
    custom = _stdio_text(clients.render(minimax, "stdio", token_env="MESH_TOKEN",
                                        token_file="D:/private/token"), minimax)
    assert "--token-env" in custom and "MESH_TOKEN" in custom
    assert "--token-file" in custom and "D:/private/token" in custom

    dsh = clients.find("deepseek-harness")
    assert dsh.transport == "remote"
    assert dsh.harness_id == "deepseek-harness"
    assert dsh.config_path == "~/.dsh/cordis.patch.yml"
    patch = clients.render(dsh)["payload"]
    assert "- insert:" in patch
    assert "@deepseek-ai/dsh-mcp-client" in patch
    assert "transport: streamable-http" in patch
    assert "http://127.0.0.1:8765/mcp" in patch
    assert "${process.env.PROOFMESH_TOKEN}" in patch
    default_stdio = _stdio_text(clients.render(dsh, "stdio"), dsh)
    assert clients.STDIO_PROXY in default_stdio
    assert "--token-env" not in default_stdio and "--token-file" not in default_stdio
    # DSH scrubs ambient *TOKEN* names for stdio children, so config.env must
    # explicitly re-export the selected variable (and only that variable).
    assert "PROOFMESH_TOKEN: !!js process.env.PROOFMESH_TOKEN" in default_stdio
    custom_stdio = _stdio_text(clients.render(dsh, "stdio", token_env="MESH_TOKEN",
                                              token_file="D:/private dir/o'brien token"), dsh)
    assert "--token-env" in custom_stdio and "MESH_TOKEN" in custom_stdio
    assert "MESH_TOKEN: !!js process.env.MESH_TOKEN" in custom_stdio
    assert "--token-file" in custom_stdio
    assert "o''brien token" in custom_stdio  # YAML single-quote escaping
    assert "D:/private dir/o'brien token" not in custom_stdio.replace("o''brien", "X")


def test_new_harness_names_are_accepted_by_the_server_contract():
    from proofmesh.attribution import normalize_harness

    assert normalize_harness("DeepSeek Harness") == "deepseek-harness"
    assert normalize_harness("MiniMax Code") == "minimax-code"
    for bad in ("DeepSeek", "MiniMax"):
        with pytest.raises(ValueError):
            normalize_harness(bad)


ADDED_CLIENTS = [
    ("claude-desktop", "stdio", "~/Library/Application Support/Claude/claude_desktop_config.json", "claude-desktop"),
    ("windsurf", "remote", "~/.codeium/windsurf/mcp_config.json", "windsurf"),
    ("kiro", "remote", "~/.kiro/settings/mcp.json", "kiro"),
    ("junie", "stdio", "~/.junie/mcp/mcp.json", "junie"),
    ("visual-studio", "stdio", ".mcp.json", "visual-studio"),
    ("crush", "remote", "~/.config/crush/crush.json", "crush"),
    ("amp", "remote", "~/.config/amp/settings.json", "amp"),
    ("factory-droid", "remote", "~/.factory/mcp.json", "factory-droid"),
    ("warp", "stdio", "~/.warp/.mcp.json", "warp"),
    ("5ire", "stdio", "~/Library/Application Support/5ire/mcp.json", "other"),
    ("jan", "stdio", "~/Library/Application Support/Jan/data/mcp_config.json", "other"),
    ("librechat", "remote", "librechat.yaml", "other"),
    ("kilo-code", "remote", "~/.config/kilo/kilo.jsonc", "kilo-code"),
    ("augment-code", "remote", "~/.augment/settings.json", "augment-code"),
    ("trae", "stdio", ".trae/mcp.json", "trae"),
    ("qoder", "stdio", "~/.qoder-cn/mcp.json", "qoder"),
    ("codebuddy", "remote", "~/.codebuddy/.mcp.json", "codebuddy"),
    ("comate", "stdio", "~/.comate/mcp.json", "comate"),
]


@pytest.mark.parametrize("client_id,transport,config_path,harness", ADDED_CLIENTS)
def test_added_client_contracts(client_id, transport, config_path, harness):
    client = clients.find(client_id)
    assert client.transport == transport
    assert client.config_path == config_path
    assert client.harness_id == harness
    assert client.docs.startswith("https://")
    rendered = clients.render(client)
    payload = rendered["payload"]
    text = payload if isinstance(payload, str) else json.dumps(payload, ensure_ascii=False)
    assert "http://127.0.0.1:8765/mcp" in text, client_id


def test_added_client_specific_shapes():
    windsurf = clients.render(clients.find("windsurf"))["payload"]["mcpServers"]["proofmesh"]
    assert windsurf["serverUrl"] == "http://127.0.0.1:8765/mcp"
    assert windsurf["headers"]["Authorization"] == "Bearer ${env:PROOFMESH_TOKEN}"

    amp = clients.render(clients.find("amp"))["payload"]
    assert set(amp) == {"amp.mcpServers"}
    assert amp["amp.mcpServers"]["proofmesh"]["url"] == "http://127.0.0.1:8765/mcp"

    visual_studio = clients.render(clients.find("visual-studio"))["payload"]["servers"]["proofmesh"]
    assert visual_studio["type"] == "stdio"
    assert visual_studio["args"][:1] == ["--url"]

    crush = clients.render(clients.find("crush"))["payload"]["mcp"]["proofmesh"]
    assert crush["type"] == "http" and crush["url"].endswith("/mcp")

    kilo = clients.render(clients.find("kilo-code"))["payload"]["mcp"]["proofmesh"]
    assert kilo["headers"]["Authorization"] == "Bearer {env:PROOFMESH_TOKEN}"
    assert kilo["type"] == "remote" and kilo["enabled"] is True
    kilo_stdio = clients.render(clients.find("kilo-code"), "stdio")["payload"]["mcp"]["proofmesh"]
    assert kilo_stdio["type"] == "local"
    assert kilo_stdio["command"][0] == clients.STDIO_PROXY

    librechat = clients.render(clients.find("librechat"))["payload"]
    assert "type: streamable-http" in librechat
    assert "Bearer ${PROOFMESH_TOKEN}" in librechat

    desktop = clients.render(clients.find("claude-desktop"))["payload"]["mcpServers"]["proofmesh"]
    assert desktop == {"command": clients.STDIO_PROXY, "args": ["--url", "http://127.0.0.1:8765/mcp"]}

    codebuddy = clients.render(clients.find("codebuddy"))["payload"]["mcpServers"]["proofmesh"]
    assert codebuddy["type"] == "http" and codebuddy["url"].endswith("/mcp")


def test_cross_platform_path_notes(capsys):
    desktop = clients.find("claude-desktop")
    assert "APPDATA" in desktop.path_note and "Linux" in desktop.path_note
    spec = next(spec for spec in clients.invite_clients() if spec["id"] == "claude-desktop")
    assert "APPDATA" in spec["path_note"]
    assert cli.main(["connect", "--client", "claude-desktop"]) == 0
    assert "APPDATA" in capsys.readouterr().out


def test_zcode_and_step_code_adapters():
    zcode = clients.find("zcode")
    assert zcode.transport == "stdio"
    assert zcode.config_path == "~/.zcode/cli/config.json"
    assert zcode.scope == "user"
    assert zcode.root == ("mcp", "servers")
    assert zcode.harness_id == "zcode"
    rendered = clients.render(zcode)["payload"]
    entry = rendered["mcp"]["servers"]["proofmesh"]
    assert entry["type"] == "stdio"
    assert entry["command"] == clients.STDIO_PROXY
    assert entry["args"] == ["--url", "http://127.0.0.1:8765/mcp"]
    default_text = _stdio_text(clients.render(zcode, "stdio"), zcode)
    assert "--token-env" not in default_text and "--token-file" not in default_text
    custom = _stdio_text(clients.render(zcode, "stdio", token_env="MESH_TOKEN",
                                        token_file="D:/private/token"), zcode)
    assert "--token-env" in custom and "MESH_TOKEN" in custom
    assert "--token-file" in custom and "D:/private/token" in custom
    with pytest.raises(ValueError, match="stdio"):
        clients.render(zcode, "remote")

    step = clients.find("step-code")
    assert step.transport == "command"
    assert step.config_path == "~/.stepcode/config.toml"
    assert step.harness_id == "step-code"
    remote = clients.render(step)["payload"]
    assert remote[:4] == ["step", "mcp", "add", "proofmesh"]
    assert "--url" in remote and "http://127.0.0.1:8765/mcp" in remote
    assert "--bearer-token-env-var" in remote and "PROOFMESH_TOKEN" in remote
    default_stdio = clients.render(step, "stdio")["payload"]
    assert clients.STDIO_PROXY in default_stdio
    assert "--token-env" not in default_stdio and "--token-file" not in default_stdio
    custom_stdio = clients.render(step, "stdio", token_env="MESH_TOKEN",
                                  token_file="D:/private/token")["payload"]
    assert "--token-env" in custom_stdio and "MESH_TOKEN" in custom_stdio
    assert "--token-file" in custom_stdio and "D:/private/token" in custom_stdio


def test_step_code_harness_is_accepted_by_the_server_contract():
    from proofmesh.attribution import normalize_harness

    assert normalize_harness("Step Code") == "step-code"
    for bad in ("StepCode", "Step"):
        with pytest.raises(ValueError):
            normalize_harness(bad)


def test_workbuddy_adapter_contract():
    client = clients.find("workbuddy")
    assert client.transport == "stdio"
    assert client.config_path == "~/.workbuddy/mcp.json"
    assert client.scope == "user"
    assert client.harness_id == "workbuddy"
    rendered = clients.render(client)["payload"]
    entry = rendered["mcpServers"]["proofmesh"]
    assert entry["command"] == clients.STDIO_PROXY
    assert entry["args"] == ["--url", "http://127.0.0.1:8765/mcp"]
    default_text = _stdio_text(clients.render(client, "stdio"), client)
    assert "--token-env" not in default_text and "--token-file" not in default_text
    custom = _stdio_text(clients.render(client, "stdio", token_env="MESH_TOKEN",
                                        token_file="D:/private/token"), client)
    assert "--token-env" in custom and "MESH_TOKEN" in custom
    assert "--token-file" in custom and "D:/private/token" in custom
    with pytest.raises(ValueError, match="stdio"):
        clients.render(client, "remote")


def test_workbuddy_harness_is_accepted_by_the_server_contract():
    from proofmesh.attribution import normalize_harness

    assert normalize_harness("WorkBuddy") == "workbuddy"
    for bad in ("Work Buddy", "WorkBuddy Code"):
        with pytest.raises(ValueError):
            normalize_harness(bad)


def test_codex_label_covers_chatgpt_desktop_and_codex_cli():
    codex = clients.find("codex")
    assert codex.harness_id == "codex"
    assert "ChatGPT" in codex.label and "Codex" in codex.label
    assert "config.toml" in codex.note
    assert codex.transport == "command"
    remote = clients.render(codex)["payload"]
    assert remote[:4] == ["codex", "mcp", "add", "proofmesh"]
    assert "--bearer-token-env-var" in remote and "PROOFMESH_TOKEN" in remote
