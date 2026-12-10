"""Deployment presets and command rendering for the Verifier Worker.

A preset only fills in values the operator did **not** state on the command line.
An explicit flag always wins, and no preset changes an authorization decision: a
Worker still has to pass admission before it may claim team work, and ``--preset``
never enables admission on its own (it runs a compile probe against the Host, so
that stays an explicit opt-in).

``--print-command`` is the debug companion.  It renders the fully expanded command
line of the process that is about to run, so an issue report, a systemd unit or a
container command can reproduce the same configuration.  Credentials are redacted.
"""

import argparse
import shlex
from pathlib import Path

REDACTED = "REDACTED"

# Options whose value must never reach a log, an issue report or a unit file.
SECRET_DESTS = frozenset({"token", "db"})

WORKER_PRESETS = {
    # A contributor node: one compile at a time and no operator-only job classes
    # (extension module builds stay with nodes that opted in).
    "node": {"max_concurrency": 1, "reserve_short_slot": False, "build": False, "admission": False},
    # An operator-run node: keeps one slot free for short checks and also claims
    # extension module builds.  Admission is deliberately not implied here: it
    # probes the Host, so the operator opts in explicitly.
    "ops": {"reserve_short_slot": True, "build": True},
}


def preset_names(presets):
    """Return the accepted preset names of one table, for ``choices=``."""
    return tuple(presets)


def stated_options(argv):
    """Return the long options that appear literally on this command line.

    A preset is a default, not an override, so the only thing that outranks it is
    the operator spelling the flag out.  Both ``--flag value`` and ``--flag=value``
    count; everything after a bare ``--`` is positional and stops the scan.
    """
    stated = set()
    for token in argv:
        if token == "--":
            break
        if not token.startswith("--"):
            continue
        stated.add(token.split("=", 1)[0])
    return stated


def apply_preset(parser, namespace, argv, presets, name):
    """Apply one preset to ``namespace`` for every option ``argv`` did not state.

    ``parser`` supplies the option strings of each destination, so a preset entry
    whose name is not a real option fails loudly instead of being silently
    ignored.
    """
    if name is None:
        return namespace
    if name not in presets:
        raise ValueError(f"unknown preset {name!r}: expected {' or '.join(presets)}")
    options = {action.dest: set(action.option_strings) for action in actions(parser)}
    stated = stated_options(argv)
    for dest, value in presets[name].items():
        flags = options.get(dest)
        if not flags:
            raise ValueError(f"preset {name!r} names unknown option {dest!r}")
        if flags & stated:
            continue
        setattr(namespace, dest, value)
    return namespace


def actions(parser):
    """Yield a parser's argument actions across the argparse versions we support."""
    for action in getattr(parser, "_actions", ()):
        yield action


def _text(value):
    if isinstance(value, Path):
        return str(value)
    if isinstance(value, float):
        return f"{value:g}"
    return str(value)


def _rendered(action, value, default):
    """Return the argv fragment for one option, or None when it is at its default."""
    if action.dest in ("help",) or action.help is argparse.SUPPRESS:
        return None
    if action.dest == "preset":
        return None
    positive = [option for option in action.option_strings if option.startswith("--")]
    if not positive:
        return None
    if isinstance(action, argparse.BooleanOptionalAction):
        if value is True:
            return [positive[0]]
        if value is False and default is not False:
            return [positive[1]] if len(positive) > 1 else None
        return None
    if getattr(action, "nargs", None) == 0:
        return [positive[0]] if value is True and default is not True else None
    if value is None or value == default:
        return None
    if isinstance(value, (list, tuple)):
        if not value:
            return None
        out = []
        for item in value:
            out += [positive[0], REDACTED if action.dest in SECRET_DESTS else _text(item)]
        return out
    return [positive[0], REDACTED if action.dest in SECRET_DESTS else _text(value)]


def render_command(parser, namespace, *, prog):
    """Render the expanded command line of a parsed namespace as one string."""
    parts = [prog]
    for action in actions(parser):
        fragment = _rendered(action, getattr(namespace, action.dest, None), action.default)
        if fragment:
            parts += [shlex.quote(part) for part in fragment]
    return " ".join(parts)
