"""Deployment presets fill defaults without overriding explicit flags."""

import shlex

import pytest

from proofmesh.presets import (REDACTED, WORKER_PRESETS, apply_preset, render_command,
                               stated_options)
from proofmesh.worker import worker_parser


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
