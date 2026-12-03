"""A truncated HTTP reply must not terminate the line-delimited MCP proxy."""

import io
import json
import sys
from http.client import IncompleteRead

from proofmesh import mcp_stdio


def test_truncated_remote_reply_preserves_following_request(monkeypatch):
    requests = [dict(jsonrpc="2.0", id=i, method="ping") for i in (1, 2)]
    source = io.BytesIO(b"".join((json.dumps(item) + "\n").encode() for item in requests))
    output = io.BytesIO()
    calls = []

    def remote(url, token, message):
        calls.append(message["id"])
        if message["id"] == 1:
            raise IncompleteRead(b'{"jsonrpc":', 30)
        return dict(jsonrpc="2.0", id=message["id"], result={"ok": True}), {"tools_hash": None}

    monkeypatch.setattr(mcp_stdio, "remote", remote)
    monkeypatch.setattr(sys, "argv", ["mcp_stdio", "--url", "http://127.0.0.1:8765/mcp"])
    monkeypatch.setattr(sys, "stdin", io.TextIOWrapper(source, encoding="utf-8"))
    monkeypatch.setattr(sys, "stdout", io.TextIOWrapper(output, encoding="utf-8"))

    mcp_stdio.main()

    replies = [json.loads(line) for line in output.getvalue().splitlines()]
    assert calls == [1, 2]  # The uncertain first request is never replayed.
    assert replies[0]["id"] == 1 and replies[0]["error"]["code"] == -32603
    assert replies[1] == dict(jsonrpc="2.0", id=2, result={"ok": True})
