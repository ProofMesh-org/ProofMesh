"""Deployment presets and command rendering for the Verifier Worker.

A preset only fills in values the operator did **not** state on the command line.
An explicit flag always wins, and no preset changes an authorization decision: a
Worker still has to pass admission before it may claim team work, and ``--preset``
never enables admission on its own (it runs a compile probe against the Host, so
that stays an explicit opt-in).

``--print-command`` is the debug companion.  It renders the fully expanded command
line of the process that is about to run, so an issue report, a systemd unit or a
container command can reproduce the same configuration.  Credentials are redacted:
a secret becomes a fixed placeholder, and a URL keeps its scheme, host, port, path
and query but loses any userinfo.
"""

import argparse
import copy
import shlex
from pathlib import Path
from urllib.parse import urlsplit, urlunsplit

REDACTED = "REDACTED"

# Options whose value must never reach a log, an issue report or a unit file.
SECRET_DESTS = frozenset({"token", "db"})

# Options that carry a URL.  ``https://user:pass@host`` puts a credential in the
# URL itself, so the renderer replaces that part and leaves the rest untouched.
URL_DESTS = frozenset({"url", "update_source"})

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


def stated_options(parser, argv):
    """Return the ``dest`` values this command line states, as argparse read it.

    A preset is a default, not an override, so the only thing that outranks it is
    the operator passing an option.  Scanning raw tokens cannot answer that:
    argparse also accepts unique abbreviations, so ``--no-bu`` already means
    ``--no-build`` and ``--reserve-sho`` already means ``--reserve-short-slot``.
    The question is therefore asked of a throwaway copy of ``parser`` whose every
    action defaults to ``argparse.SUPPRESS``: a destination only lands in the
    resulting namespace when the command line itself set it.
    """
    probe = copy.deepcopy(parser)
    for action in actions(probe):
        # ``--help``/``--version`` already default to SUPPRESS and exit the real
        # parse before a preset is applied, so they never reach this probe.
        action.default = argparse.SUPPRESS
    return set(vars(probe.parse_args(list(argv))))


def apply_preset(parser, namespace, stated, presets, name):
    """Apply one preset to ``namespace`` for every destination ``stated`` lacks.

    ``stated`` comes from :func:`stated_options`, so an abbreviation argparse
    accepted counts as stated.  ``parser`` supplies the destinations, so a preset
    entry whose name is not a real option fails loudly instead of being silently
    ignored.
    """
    if name is None:
        return namespace
    if name not in presets:
        raise ValueError(f"unknown preset {name!r}: expected {' or '.join(presets)}")
    known = {action.dest for action in actions(parser)}
    for dest, value in presets[name].items():
        if dest not in known:
            raise ValueError(f"preset {name!r} names unknown option {dest!r}")
        if dest in stated:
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


def redact_url(value):
    """Return ``value`` with any URL userinfo replaced by ``REDACTED``.

    The scheme, host, port, path, query and fragment survive, so a rendered
    command still describes the deployment.  A value without userinfo is returned
    unchanged, byte for byte: a local ``--update-source`` directory, or an HTTPS
    repository URL that carries no credentials, must stay replayable.
    """
    text = _text(value)
    try:
        parts = urlsplit(text)
        if parts.username is None and parts.password is None:
            return text
        host = parts.hostname or ""
        port = parts.port
    except ValueError:
        # Not a parseable URL.  If it still looks like it embeds userinfo, drop it
        # wholesale rather than risk echoing a credential.
        return REDACTED if "@" in text else text
    if ":" in host:
        host = f"[{host}]"
    if port is not None:
        host = f"{host}:{port}"
    return urlunsplit((parts.scheme, f"{REDACTED}@{host}", parts.path, parts.query, parts.fragment))


def _display(dest, value):
    """Return one option's argv value with credentials removed."""
    if dest in SECRET_DESTS:
        return REDACTED
    if dest in URL_DESTS:
        return redact_url(value)
    return _text(value)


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
            out += [positive[0], _display(action.dest, item)]
        return out
    return [positive[0], _display(action.dest, value)]


def render_command(parser, namespace, *, prog):
    """Render the expanded command line of a parsed namespace as one string.

    The result is meant to be replayed by a shell: ``prog`` is the program prefix
    (already shell-quoted by the caller when it is an interpreter plus a zipapp
    path) and every credential is redacted.
    """
    parts = [prog]
    for action in actions(parser):
        fragment = _rendered(action, getattr(namespace, action.dest, None), action.default)
        if fragment:
            parts += [shlex.quote(part) for part in fragment]
    return " ".join(parts)
