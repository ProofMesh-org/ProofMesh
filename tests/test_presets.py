"""Deployment presets fill defaults without overriding explicit flags."""

import shlex
import sys

import pytest

import proofmesh.worker as worker_module
from proofmesh.presets import (REDACTED, WORKER_PRESETS, apply_preset, redact_url,
                               render_command, stated_options)
from proofmesh.worker import main, parse_worker_arguments, replay_command, worker_parser

SECRET_URL = "https://laurel:hunter2@host.example:8443/api?job=1"
CLEAN_URL = "https://host.example:8443/api?job=1"
CONSOLE_SCRIPT = "python -m proofmesh.worker"


def parsed(argv=()):
    return worker_parser().parse_args(list(argv))


def preset_applied(argv=(), parser=None):
    """Parse ``argv`` the way ``main`` does: argparse first, then the preset."""
    return parse_worker_arguments(parser or worker_parser(), list(argv))


def rendered(argv=(), prog=CONSOLE_SCRIPT):
    parser = worker_parser()
    return render_command(parser, preset_applied(argv, parser), prog=prog)


def stop_after_print(monkeypatch):
    """Make the Worker fail right after --print-command rendered its command."""

    def stop(*args, **kwargs):
        raise ValueError("stop after printing the command")

    monkeypatch.setattr(worker_module, "load_verifier_config", stop)


# --------------------------------------------------------------------------
# Presets only fill what the operator did not state.
# --------------------------------------------------------------------------


def test_stated_options_uses_the_destinations_argparse_actually_parsed():
    parser = worker_parser()
    assert stated_options(parser, []) == set()
    assert stated_options(parser, ["--max-concurrency", "2"]) == {"max_concurrency"}
    assert stated_options(parser, ["--max-concurrency=2"]) == {"max_concurrency"}
    # argparse accepts unique abbreviations, so these are stated too.
    assert stated_options(parser, ["--no-bu"]) == {"build"}
    assert stated_options(parser, ["--reserve-sho"]) == {"reserve_short_slot"}
    assert stated_options(parser, ["--no-re"]) == {"reserve_short_slot"}


def test_abbreviated_negative_flag_is_not_overridden_by_the_preset():
    assert parsed(["--no-bu"]).build is False, "argparse really accepts the abbreviation"
    assert preset_applied(["--preset", "ops", "--no-bu"]).build is False


def test_spelled_out_negative_flag_is_not_overridden_by_the_preset():
    assert preset_applied(["--preset", "ops", "--no-build"]).build is False


def test_preset_still_fills_the_options_the_operator_did_not_state():
    ops = preset_applied(["--preset", "ops"])
    assert (ops.build, ops.reserve_short_slot) == (True, True)
    node = preset_applied(["--preset", "node"])
    assert (node.build, node.max_concurrency, node.reserve_short_slot) == (False, 1, False)


def test_abbreviated_value_and_positive_flags_are_not_overridden_by_the_preset():
    assert preset_applied(["--preset", "node", "--reserve-sho"]).reserve_short_slot is True
    assert preset_applied(["--preset", "node", "--max-conc", "3"]).max_concurrency == 3
    assert preset_applied(["--preset", "ops", "--no-re"]).reserve_short_slot is False


def test_apply_preset_skips_every_stated_destination():
    parser = worker_parser()
    args = parser.parse_args(["--preset", "node"])
    apply_preset(parser, args, {"build", "max_concurrency"}, WORKER_PRESETS, "node")
    assert args.build is None
    assert args.max_concurrency is None
    assert args.reserve_short_slot is False, "a destination that was not stated is filled"


def test_unknown_preset_is_rejected():
    with pytest.raises(ValueError, match="unknown preset"):
        apply_preset(worker_parser(), parsed(), set(), WORKER_PRESETS, "cluster")


def test_every_worker_preset_names_a_real_option():
    options = {action.dest for action in worker_parser()._actions}
    for name, table in WORKER_PRESETS.items():
        missing = set(table) - options
        assert not missing, f"worker preset {name} names unknown options {sorted(missing)}"


def test_worker_presets_split_operator_work_from_contributor_work():
    node = preset_applied(["--preset", "node"])
    assert node.max_concurrency == 1
    assert node.build is False
    assert node.admission is False

    ops = preset_applied(["--preset", "ops"])
    assert ops.reserve_short_slot is True
    assert ops.build is True
    assert ops.admission is False, "admission probes the Host, so it stays an explicit opt-in"


# --------------------------------------------------------------------------
# Rendering: validate first, then redact.
# --------------------------------------------------------------------------


def test_render_command_round_trips_through_the_parser(monkeypatch):
    for variable in ("PROOFMESH_TOKEN", "PROOFMESH_URL"):
        monkeypatch.delenv(variable, raising=False)
    parser = worker_parser()
    args = preset_applied(["--preset", "ops", "--url", "https://host.example"], parser)
    command = render_command(parser, args, prog="proofmesh-worker")
    assert "\n" not in command
    again = parser.parse_args(shlex.split(command)[1:])
    for dest in ("url", "reserve_short_slot", "build", "admission"):
        assert getattr(again, dest) == getattr(args, dest)


def test_render_command_redacts_the_device_token():
    rendered_command = rendered(["--token", "s3cret"])
    assert "s3cret" not in rendered_command
    assert REDACTED in rendered_command


def test_render_command_strips_url_userinfo():
    command = rendered(["--url", SECRET_URL])
    assert "hunter2" not in command
    assert "laurel" not in command
    tokens = shlex.split(command)
    assert f"https://{REDACTED}@host.example:8443/api?job=1" in tokens


def test_render_command_strips_userinfo_from_the_update_source():
    command = rendered(["--update-source", "https://laurel:hunter2@host.example/repo"])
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
    assert CLEAN_URL in shlex.split(rendered(["--url", CLEAN_URL]))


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


def test_print_command_prints_a_replayable_command_after_validation(monkeypatch, capsys):
    stop_after_print(monkeypatch)
    with pytest.raises(SystemExit):
        main(["--print-command", "--url", CLEAN_URL])
    tokens = shlex.split(capsys.readouterr().err.splitlines()[0])
    assert tokens[:3] == ["python", "-m", "proofmesh.worker"]
    assert CLEAN_URL in tokens


def test_render_command_uses_the_negative_flag_for_an_unset_option():
    command = rendered(["--preset", "node"])
    assert "--no-build" in command
    assert "--no-reserve-short-slot" in command


def test_render_command_omits_the_preset_and_inert_flags():
    command = rendered(["--preset", "ops", "--backend", "lean"])
    assert "--preset" not in command
    # --backend is accepted for one release but inert; it must not be re-emitted.
    assert "--backend" not in command


# --------------------------------------------------------------------------
# The printed command must be replayable in both deployment shapes.
# --------------------------------------------------------------------------


def test_installed_worker_replay_prefix_is_the_module(monkeypatch):
    monkeypatch.setattr(worker_module, "running_zipapp", lambda: False)
    monkeypatch.setattr(sys, "argv", ["/usr/local/bin/proofmesh"])
    assert replay_command() == CONSOLE_SCRIPT

    parser = worker_parser()
    args = parser.parse_args(["--url", "https://host.example", "--reserve-short-slot"])
    tokens = shlex.split(render_command(parser, args, prog=replay_command()))
    assert tokens[:3] == ["python", "-m", "proofmesh.worker"]
    again = parser.parse_args(tokens[3:])
    assert (again.url, again.reserve_short_slot) == ("https://host.example", True)


def test_zipapp_replay_prefix_names_the_running_archive(monkeypatch, tmp_path):
    archive = tmp_path / "worker build" / "worker.pyz"
    monkeypatch.setattr(worker_module, "running_zipapp", lambda: False)
    monkeypatch.setattr(sys, "argv", [str(archive)])
    assert replay_command() == f"python {shlex.quote(str(archive))}"

    parser = worker_parser()
    args = parser.parse_args(["--url", "https://host.example", "--max-concurrency", "2"])
    tokens = shlex.split(render_command(parser, args, prog=replay_command()))
    assert tokens[:2] == ["python", str(archive)]
    again = parser.parse_args(tokens[2:])
    assert (again.url, again.max_concurrency) == ("https://host.example", 2)


def test_module_loader_alone_detects_an_archived_worker():
    """The detector keys off this module's loader, never __main__'s.

    Under ``python -m pytest`` some environments load ``__main__`` through a
    zipimporter; checking it made the console-script form render as ``python
    <pytest path>`` on the Windows CI runner.
    """
    assert worker_module.running_zipapp() is False


def test_zipimport_detection_alone_selects_the_zipapp_prefix(monkeypatch):
    monkeypatch.setattr(worker_module, "running_zipapp", lambda: True)
    monkeypatch.setattr(sys, "argv", ["worker.pyz"])
    assert replay_command() == "python worker.pyz"


def test_print_command_uses_the_zipapp_prefix(monkeypatch, capsys):
    stop_after_print(monkeypatch)
    monkeypatch.setattr(worker_module, "running_zipapp", lambda: True)
    monkeypatch.setattr(sys, "argv", ["/opt/proofmesh/worker.pyz"])
    with pytest.raises(SystemExit):
        main(["--print-command", "--url", "https://host.example"])
    tokens = shlex.split(capsys.readouterr().err.splitlines()[0])
    assert tokens[:2] == ["python", "/opt/proofmesh/worker.pyz"]
