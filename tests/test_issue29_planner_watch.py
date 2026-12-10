import json

import pytest

from proofmesh import cli


@pytest.mark.parametrize("changes_only", [False, True])
def test_planner_watch_wakes_on_new_versions_and_proposals(monkeypatch, capsys, changes_only):
    # Three identical polls, a new version, a new proposal, a clear, then a recurrence.
    snapshots = iter([(1, "p1")] * 3 + [(2, "p1"), (2, "p2"), (None, None), (2, None)])
    wakeups = []

    def read_snapshot(args):
        try:
            version, proposal = next(snapshots)
        except StopIteration:
            pytest.fail("unexpected extra poll")
        return dict(nodes=[dict(node_id="root", version=version, status="NEEDS_REPLAN")] if version else [],
                    pending_proposals=[dict(task_id="t", target_node_id="root", proposal_id=proposal)] if proposal else [])

    polls = 0

    def wait(_):
        nonlocal polls
        polls += 1
        if polls == 7:
            raise KeyboardInterrupt

    monkeypatch.setattr(cli, "read_payload", read_snapshot)
    monkeypatch.setattr(cli.time, "sleep", wait)
    monkeypatch.setattr(cli.subprocess, "run", lambda command, *, env, check:
                        wakeups.append(json.loads(env["PROOFMESH_WATCH_EVENT_JSON"])))
    args = ["planner-watch", "--db", ":memory:", "--task-id", "t", "--on-event-cmd", "on-event"]
    assert cli.main(args + (["--changes-only"] if changes_only else [])) == 0
    assert [json.loads(line) for line in capsys.readouterr().out.splitlines()] == wakeups
    if changes_only:
        events = [([n["version"] for n in e["needs_replan_nodes"]],
                   [p["proposal_id"] for p in e["pending_replan_proposals"]]) for e in wakeups]
        assert events == [([1], ["p1"]), ([2], []), ([], ["p2"]), ([2], [])]
    else:
        assert len(wakeups) == 6 and wakeups[0] == wakeups[1] == wakeups[2]


def test_planner_watch_splits_command_with_args(monkeypatch):
    seen = []
    monkeypatch.setattr(cli, "read_payload", lambda args: [dict(task_id="t", needs_replan_nodes=1, pending_replan_proposals=0)]
                        if not getattr(args, "task_id", None) else dict(nodes=[dict(node_id="root", version=1, status="NEEDS_REPLAN")], pending_proposals=[]))
    monkeypatch.setattr(cli.subprocess, "run", lambda command, *, env, check: seen.append(command))
    assert cli.main(["planner-watch", "--db", ":memory:", "--once", "--on-event-cmd", "python hook.py --flag"]) == 0
    assert seen == [["python", "hook.py", "--flag"]]
