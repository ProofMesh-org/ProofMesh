"""The canonical-origin redirect never splits response headers or leaves the origin (#345, CodeQL py/http-response-splitting)."""

import socket
from urllib.error import HTTPError
from urllib.parse import urlsplit
from urllib.request import Request, build_opener

import pytest

from proofmesh.import_gap import NoRedirect
from proofmesh.server import _same_origin_redirect_suffix
from suite_helpers import mock_service
from test_v02_ops import team_server


@pytest.fixture(autouse=True)
def github_login(monkeypatch):
    monkeypatch.setenv("PROOFMESH_GITHUB_CLIENT_ID", "fixture")
    monkeypatch.setenv("PROOFMESH_GITHUB_CLIENT_SECRET", "private-fixture")
    monkeypatch.setenv("PROOFMESH_ORIGIN", "https://host.example")


@pytest.mark.parametrize("path, query, expected", [
    ("/auth/github/start", "", "/auth/github/start"),
    ("/auth/github/start", "next=%2Fjoin&x=1", "/auth/github/start?next=%2Fjoin&x=1"),
    ("/auth/github/start", "a=%0d%0aSet-Cookie:%20x", "/auth/github/start?a=%0d%0aSet-Cookie:%20x"),
    ("/auth/github/start", "a=1\r\nSet-Cookie: x=1", None),
    ("/auth/github/start", "a=1\rX: y", None),
    ("/auth/github/start", "a=1\nX: y", None),
    ("/auth/github/start", "a=\x00", None),
    ("/auth/github/start", "a=\x7f", None),
    ("/auth/\r\nX: y", "", None),
    ("//evil.example/x", "", None),
    ("/\\evil.example", "", None),
    ("auth/github/start", "", None),
])
def test_redirect_suffix_rejects_control_characters_and_foreign_paths(path, query, expected):
    assert _same_origin_redirect_suffix(path, query) == expected


def test_percent_encoded_crlf_stays_encoded_in_location(tmp_path):
    opener = build_opener(NoRedirect())
    with mock_service(tmp_path / "team.db") as svc, team_server(svc) as base:
        with pytest.raises(HTTPError) as redirected:
            opener.open(Request(base + "/auth/github/start?a=%0d%0aSet-Cookie:%20injected=1",
                                headers={"Host": "alias.example"}))
        with redirected.value as res:
            assert res.code == 302
            assert res.headers["Location"] == "https://host.example/auth/github/start?a=%0d%0aSet-Cookie:%20injected=1"
            assert res.headers.get("Set-Cookie") is None


def raw_request(base, target, host):
    address = urlsplit(base)
    with socket.create_connection((address.hostname, address.port), timeout=10) as conn:
        conn.sendall(f"GET {target} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n".encode("latin-1"))
        chunks = []
        while chunk := conn.recv(65536):
            chunks.append(chunk)
    head = b"".join(chunks).split(b"\r\n\r\n", 1)[0].decode("latin-1")
    status, *headers = head.split("\r\n")
    return status, headers


def test_raw_control_characters_in_request_target_never_reach_location(tmp_path):
    # http.server already rejects a raw CR in the request line as bad syntax; \x01 reaches the handler
    # and used to be copied into Location verbatim.
    with mock_service(tmp_path / "team.db") as svc, team_server(svc) as base:
        for path in ("/auth/github/start", "/auth/github/account"):
            for query in ("a=1\rSet-Cookie: injected=1", "a=1\x01injected"):
                status, headers = raw_request(base, f"{path}?{query}", "alias.example")
                assert status.split(" ")[1] == "400"
                assert not any(line.lower().startswith(("location:", "set-cookie:")) for line in headers)
                assert all("injected" not in line for line in headers)
        with svc.db.transaction(write=False) as conn:
            assert conn.execute("SELECT count(*) FROM github_flows").fetchone()[0] == 0
