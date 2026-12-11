"""Deployment presets fill defaults without overriding explicit flags."""

import shlex

import pytest

import proofmesh.worker as worker_module
from proofmesh.presets import (REDACTED, WORKER_PRESETS, apply_preset, redact_url,
                               render_command, stated_options)
from proofmesh.worker import main, worker_parser


def parsed(argv=()):
    return worker_parser().parse_args(list(argv))


def test_stated_options_reads_both_spellings_and_stops_at_separator():
    assert stated_options(["--max-concurrency", "2", "--flag=value", "--", "--ignored"]) == {
        "--max-concurrency", "--flag", }


def test_preset_fills_only_the_options_the_operator_did_not_state():
    parser = worker_parser()
    args = parser.parse_args(["--preset", "node"])
    apply_preset(parser, args, ["--preset", "node"], WORKER_PRESETS, "node")
    assert args.max_concurrency == 1
    assert args.build is False

    args = parser.parse_args(["--preset", "node", "--max-concurrency", "4"])
    apply_preset(parser, args, ["--preset", "node", "--max-concurrency", "4"],
                 WORKER_PRESETS, "node")
    assert args.max_concurrency == 4


def test_unknown_preset_is_rejected():
    with pytest.raises(ValueError, match="unknown preset"):
        apply_preset(worker_parser(), parsed(), [], WORKER_PRESETS, "cluster")


def test_every_worker_preset_names_a_real_option():
    options = {action.dest for action in worker_parser()._actions}
    for name, table in WORKER_PRESETS.items():
        missing = set(table) - options
        assert not missing, f"worker preset {name} names unknown options {sorted(missing)}"


def test_worker_presets_split_operator_work_from_contributor_work():
    parser = worker_parser()
    node = parsed()
    apply_preset(parser, node, [], WORKER_PRESETS, "node")
    assert node.max_concurrency == 1
    assert node.build is False
    assert node.admission is False

    ops = parsed()
    apply_preset(parser, ops, [], WORKER_PRESETS, "ops")
    assert ops.reserve_short_slot is True
    assert ops.build is True
    assert ops.admission is False, "admission probes the Host, so it stays an explicit opt-in"


def test_render_command_round_trips_through_the_parser(monkeypatch):
    for variable in ("PROOFMESH_TOKEN", "PROOFMESH_URL"):
        monkeypatch.delenv(variable, raising=False)
    parser = worker_parser()
    args = parser.parse_args(["--preset", "ops", "--url", "https://host.example"])
    apply_preset(parser, args, ["--preset", "ops", "--url", "https://host.example"],
                 WORKER_PRESETS, "ops")
    rendered = render_command(parser, args, prog="proofmesh-worker")
    assert "\n" not in rendered
    again = parser.parse_args(shlex.split(rendered)[1:])
    for dest in ("url", "reserve_short_slot", "build", "admission"):
        assert getattr(again, dest) == getattr(args, dest)


def test_render_command_redacts_the_device_token():
    parser = worker_parser()
    args = parser.parse_args(["--token", "s3cret"])
    rendered = render_command(parser, args, prog="proofmesh verifier-worker")
    assert "s3cret" not in rendered
    assert REDACTED in rendered


def test_render_command_uses_the_negative_flag_for_an_unset_option():
    parser = worker_parser()
    args = parsed()
    apply_preset(parser, args, [], WORKER_PRESETS, "node")
    rendered = render_command(parser, args, prog="proofmesh verifier-worker")
    assert "--no-build" in rendered
    assert "--no-reserve-short-slot" in rendered


def test_render_command_omits_the_preset_and_inert_flags():
    parser = worker_parser()
    args = parser.parse_args(["--preset", "ops", "--backend", "lean"])
    apply_preset(parser, args, ["--preset", "ops", "--backend", "lean"], WORKER_PRESETS, "ops")
    rendered = render_command(parser, args, prog="proofmesh verifier-worker")
    assert "--preset" not in rendered
    # --backend is accepted for one release but inert; it must not be re-emitted.
    assert "--backend" not in rendered


# --print-command writes to stderr, so a URL credential must never reach it.

SECRET_URL = "https://laurel:hunter2@host.example:8443/api?job=1"
CLEAN_URL = "https://host.example:8443/api?job=1"
URL_PROG = "proofmesh verifier-worker"


def stop_after_print(monkeypatch):
    """Make the Worker fail right after --print-command rendered its command."""

    def stop(*args, **kwargs):
        raise ValueError("stop after printing the command")

    monkeypatch.setattr(worker_module, "load_verifier_config", stop)


def test_render_command_strips_url_userinfo():
    command = render_command(worker_parser(), parsed(["--url", SECRET_URL]), prog=URL_PROG)
    assert "hunter2" not in command
    assert "laurel" not in command
    assert f"https://{REDACTED}@host.example:8443/api?job=1" in shlex.split(command)


def test_render_command_strips_userinfo_from_the_update_source():
    args = parsed(["--update-source", "https://laurel:hunter2@host.example/repo"])
    command = render_command(worker_parser(), args, prog=URL_PROG)
    assert "hunter2" not in command
    assert f"https://{REDACTED}@host.example/repo" in shlex.split(command)


@pytest.mark.parametrize("value", [
    CLEAN_URL,
    "http://127.0.0.1:8765",
    "https://[::1]:8443/api",
    "https://host.example/repo.git",
    "/srv/proofmesh-updates",
    "C:\\proofmesh-updates",
])
def test_redact_url_leaves_a_credential_free_value_byte_for_byte(value):
    assert redact_url(value) == value


def test_render_command_keeps_a_clean_url_byte_for_byte():
    args = parsed(["--url", CLEAN_URL])
    assert CLEAN_URL in shlex.split(render_command(worker_parser(), args, prog=URL_PROG))


def test_render_command_redacts_only_the_userinfo_part():
    assert redact_url(SECRET_URL) == f"https://{REDACTED}@host.example:8443/api?job=1"
    assert redact_url("https://laurel@host.example/x") == f"https://{REDACTED}@host.example/x"


def test_invalid_url_fails_before_anything_is_rendered(capsys):
    with pytest.raises(SystemExit) as exit_code:
        main(["--print-command", "--url", SECRET_URL])
    assert exit_code.value.code == 2
    captured = capsys.readouterr()
    assert captured.out == ""
    assert captured.err.splitlines()[0].startswith("usage:")
    assert "hunter2" not in captured.err
    assert "laurel" not in captured.err
    assert "error: expected an HTTP(S) Host URL" in captured.err


def test_invalid_update_source_fails_before_anything_is_rendered(capsys):
    with pytest.raises(SystemExit) as exit_code:
        main(["--print-command", "--update-source", "https://laurel:hunter2@host.example/repo"])
    assert exit_code.value.code == 2
    captured = capsys.readouterr()
    assert captured.out == ""
    assert captured.err.splitlines()[0].startswith("usage:")
    assert "hunter2" not in captured.err
    assert "error: expected a trusted HTTPS git repository without credentials or a ref" in captured.err


def test_print_command_redacts_userinfo_even_if_validation_is_bypassed(monkeypatch, capsys):
    stop_after_print(monkeypatch)
    monkeypatch.setattr(worker_module, "validate_host_url", lambda *args, **kwargs: None)
    with pytest.raises(SystemExit):
        main(["--print-command", "--url", SECRET_URL])
    captured = capsys.readouterr()
    assert captured.out == ""
    assert "hunter2" not in captured.err
    assert f"https://{REDACTED}@host.example:8443/api?job=1" in shlex.split(captured.err.splitlines()[0])


def test_print_command_prints_its_command_after_validation(monkeypatch, capsys):
    stop_after_print(monkeypatch)
    with pytest.raises(SystemExit):
        main(["--print-command", "--url", CLEAN_URL])
    tokens = shlex.split(capsys.readouterr().err.splitlines()[0])
    assert tokens[:2] == ["proofmesh", "verifier-worker"]
    assert CLEAN_URL in tokens
