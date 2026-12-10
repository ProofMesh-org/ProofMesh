import email.message
import gzip
import json
import threading
import time
import zlib
from http.client import IncompleteRead
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from types import SimpleNamespace
from urllib.error import HTTPError
from urllib.request import Request

import pytest

from proofmesh import cli, server
from proofmesh.rpc import HOST_UPGRADE_MESSAGE
from proofmesh.db import ProofMeshDB
from proofmesh.demo_task import seed_demo
from proofmesh.http_transport import (
    ConnectionPool,
    _KeepAliveResponse,
    _ProxyGzipHandler,
    _ProxyGzipResponse,
    build_opener,
    close_idle_connections,
)
from proofmesh.import_gap import NoRedirect
from proofmesh.service import ProofMeshService
from proofmesh.verifier import Verifier


class _CountingHTTP11Server(ThreadingHTTPServer):
    allow_reuse_address = True

    def __init__(self, address, handler_cls):
        self.accept_count = 0
        self.request_count = 0
        self.seen_headers = []
        super().__init__(address, handler_cls)

    def get_request(self):
        sock, addr = super().get_request()
        self.accept_count += 1
        return sock, addr


def _start_server(handler_cls):
    httpd = _CountingHTTP11Server(("127.0.0.1", 0), handler_cls)
    thread = threading.Thread(target=httpd.serve_forever, daemon=True)
    thread.start()
    return httpd, thread, f"http://127.0.0.1:{httpd.server_port}"


class _FakePooledConnection:
    sock = object()

    def __init__(self):
        self.closed = False

    def close(self):
        self.closed = True


def _pool_state(pool):
    return sum(len(bucket) for bucket in pool._idle.values())


def test_pool_release_at_global_capacity_prunes_empty_new_bucket(monkeypatch):
    monkeypatch.setattr("proofmesh.http_transport._socket_is_stale", lambda conn: False)
    pool = ConnectionPool(max_per_host=2, max_total=1)
    first = _FakePooledConnection()
    second = _FakePooledConnection()

    pool.release("first", first)
    pool.release("second", second)

    assert first.closed is True
    assert pool._total == 1 == _pool_state(pool)
    assert pool.acquire("second") is second
    assert pool._total == 0 == _pool_state(pool)


def test_pool_release_same_key_keeps_replacement_reachable(monkeypatch):
    monkeypatch.setattr("proofmesh.http_transport._socket_is_stale", lambda conn: False)
    pool = ConnectionPool(max_per_host=8, max_total=1)
    first = _FakePooledConnection()
    replacement = _FakePooledConnection()

    pool.release("same", first)
    pool.release("same", replacement)

    assert first.closed is True
    assert pool._total == 1 == _pool_state(pool)
    assert pool.acquire("same") is replacement
    assert pool._total == 0 == _pool_state(pool)


def test_pool_release_enforces_per_host_capacity(monkeypatch):
    monkeypatch.setattr("proofmesh.http_transport._socket_is_stale", lambda conn: False)
    pool = ConnectionPool(max_per_host=2, max_total=10)
    connections = [_FakePooledConnection() for _ in range(3)]

    for conn in connections:
        pool.release("host", conn)

    assert connections[0].closed is True
    assert pool._total == 2 == _pool_state(pool)
    assert pool.acquire("host") is connections[2]
    assert pool.acquire("host") is connections[1]
    assert pool.acquire("host") is None


def test_pool_release_expires_idle_connections(monkeypatch):
    monkeypatch.setattr("proofmesh.http_transport._socket_is_stale", lambda conn: False)
    ticks = iter((0.0, 11.0, 11.0))
    monkeypatch.setattr("proofmesh.http_transport.time.monotonic", lambda: next(ticks))
    pool = ConnectionPool(idle_timeout=10, max_per_host=2, max_total=10)
    expired = _FakePooledConnection()
    fresh = _FakePooledConnection()

    pool.release("host", expired)
    pool.release("host", fresh)

    assert expired.closed is True
    assert pool._total == 1 == _pool_state(pool)
    assert pool.acquire("host") is fresh


@pytest.mark.parametrize(
    "pool_kwargs",
    [{"max_per_host": 0, "max_total": 10}, {"max_per_host": 10, "max_total": 0}],
)
def test_pool_release_with_zero_capacity_closes_connection(monkeypatch, pool_kwargs):
    monkeypatch.setattr("proofmesh.http_transport._socket_is_stale", lambda conn: False)
    pool = ConnectionPool(**pool_kwargs)
    conn = _FakePooledConnection()

    pool.release("host", conn)

    assert conn.closed is True
    assert pool._idle == {}
    assert pool._total == 0


def test_pool_close_all_remains_reachable_during_concurrent_releases(monkeypatch):
    monkeypatch.setattr("proofmesh.http_transport._socket_is_stale", lambda conn: False)
    pool = ConnectionPool(max_per_host=2, max_total=4)
    connections = [_FakePooledConnection() for _ in range(8)]
    barrier = threading.Barrier(len(connections) + 1)
    errors = []

    def release(index):
        try:
            barrier.wait()
            pool.release(f"host-{index % 3}", connections[index])
        except BaseException as exc:  # pragma: no cover - assertion below reports failures
            errors.append(exc)

    threads = [threading.Thread(target=release, args=(index,)) for index in range(len(connections))]
    for thread in threads:
        thread.start()
    barrier.wait()
    pool.close_all()
    for thread in threads:
        thread.join(timeout=2)

    pool.close_all()
    assert errors == []
    assert pool._idle == {}
    assert pool._total == 0
    assert all(conn.closed for conn in connections)


def test_keepalive_reuses_single_tcp_connection_and_decodes_gzip():
    big_payload = {"items": [f"lemma-{i}-" + "x" * 60 for i in range(60)]}
    raw_json = json.dumps(big_payload).encode()
    gz_json = gzip.compress(raw_json)
    assert len(gz_json) < len(raw_json) // 4

    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, fmt, *args):
            pass

        def do_GET(self):
            self.server.request_count += 1
            self.server.seen_headers.append(dict(self.headers.items()))
            if self.path == "/empty":
                self.send_response(204)
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Encoding", "gzip")
            self.send_header("Content-Length", str(len(gz_json)))
            self.end_headers()
            self.wfile.write(gz_json)

        def do_POST(self):
            self.server.request_count += 1
            length = int(self.headers.get("Content-Length", "0"))
            body = self.rfile.read(length)
            self.server.seen_headers.append(dict(self.headers.items()))
            reply = gzip.compress(body)
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Encoding", "gzip")
            self.send_header("Content-Length", str(len(reply)))
            self.end_headers()
            self.wfile.write(reply)

    httpd, thread, base = _start_server(Handler)
    pool = ConnectionPool()
    opener = build_opener(NoRedirect(), pool=pool)
    try:
        for i in range(3):
            with opener.open(Request(base + "/big"), timeout=5) as resp:
                assert resp.status == 200
                assert resp.headers.get("Content-Encoding") is None
                assert json.load(resp) == big_payload
        with opener.open(Request(base + "/empty"), timeout=5) as resp:
            assert resp.status == 204
            assert resp.read() == b""
        payload = {"ping": "pong", "n": 42}
        req = Request(base + "/echo", data=json.dumps(payload).encode(),
                      headers={"Content-Type": "application/json"})
        with opener.open(req, timeout=5) as resp:
            assert json.load(resp) == payload

        assert httpd.request_count == 5
        assert httpd.accept_count == 1
        for hdrs in httpd.seen_headers:
            lower = {k.lower(): v.lower() for k, v in hdrs.items()}
            assert "gzip" in lower["accept-encoding"]
            assert lower["connection"] == "keep-alive"
    finally:
        pool.close_all()
        httpd.shutdown()
        httpd.server_close()
        thread.join(timeout=2)


def test_gzip_error_body_and_bounded_read_and_truncated_gzip():
    err_body = gzip.compress(json.dumps({"error": HOST_UPGRADE_MESSAGE}).encode())
    big_gz = gzip.compress(b"A" * 65536)
    truncated_gz = big_gz[:-12]

    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, fmt, *args):
            pass

        def do_POST(self):
            length = int(self.headers.get("Content-Length", "0"))
            self.rfile.read(length)
            self.send_response(503)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Encoding", "gzip")
            self.send_header("Retry-After", "2")
            self.send_header("Content-Length", str(len(err_body)))
            self.end_headers()
            self.wfile.write(err_body)

        def do_GET(self):
            if self.path == "/big":
                self.send_response(200)
                self.send_header("Content-Encoding", "gzip")
                self.send_header("Content-Length", str(len(big_gz)))
                self.end_headers()
                self.wfile.write(big_gz)
            elif self.path == "/truncated":
                self.send_response(200)
                self.send_header("Content-Encoding", "gzip")
                self.send_header("Content-Length", str(len(truncated_gz)))
                self.end_headers()
                self.wfile.write(truncated_gz)
            else:
                ok = b'{"ok":true}'
                self.send_response(200)
                self.send_header("Content-Length", str(len(ok)))
                self.end_headers()
                self.wfile.write(ok)

    httpd, thread, base = _start_server(Handler)
    pool = ConnectionPool()
    opener = build_opener(NoRedirect(), pool=pool)
    try:
        # Bounded read returns exact prefix without blowing memory, and closing mid-stream drops conn cleanly.
        with opener.open(Request(base + "/big"), timeout=5) as resp:
            assert resp.read(100) == b"A" * 100
        # Truncated gzip raises IncompleteRead and does not poison the pool.
        with pytest.raises(IncompleteRead):
            with opener.open(Request(base + "/truncated"), timeout=5) as resp:
                resp.read()
        with opener.open(Request(base + "/ok"), timeout=5) as resp:
            assert json.load(resp) == {"ok": True}

        # Gzip-encoded 503 HTTPError is transparently decoded by the pooled HTTP transport.
        req = Request(base + "/mcp", data=json.dumps({"jsonrpc": "2.0", "id": 1, "method": "ping"}).encode(),
                      headers={"Content-Type": "application/json"}, method="POST")
        with pytest.raises(HTTPError) as exc:
            opener.open(req, timeout=5)
        assert exc.value.code == 503
        assert json.loads(exc.value.read()) == {"error": HOST_UPGRADE_MESSAGE}
        exc.value.close()
    finally:
        pool.close_all()
        close_idle_connections()
        httpd.shutdown()
        httpd.server_close()
        thread.join(timeout=2)


def test_stale_pooled_connection_recovers_transparently():
    state = {"calls": 0}

    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, fmt, *args):
            pass

        def do_GET(self):
            state["calls"] += 1
            body = json.dumps({"call": state["calls"]}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            # After the first response, close the socket server-side without advertising Connection: close.
            if state["calls"] == 1:
                self.close_connection = True

    httpd, thread, base = _start_server(Handler)
    pool = ConnectionPool()
    opener = build_opener(NoRedirect(), pool=pool)
    try:
        with opener.open(Request(base + "/one"), timeout=5) as resp:
            assert json.load(resp) == {"call": 1}
        time.sleep(0.05)
        with opener.open(Request(base + "/two"), timeout=5) as resp:
            assert json.load(resp) == {"call": 2}
        assert httpd.accept_count == 2
    finally:
        pool.close_all()
        httpd.shutdown()
        httpd.server_close()
        thread.join(timeout=2)


def test_proofmesh_server_compresses_large_responses_for_gzip_clients(tmp_path):
    db = ProofMeshDB(tmp_path / "gzip.db")
    service = ProofMeshService(db, Verifier("mock"))
    seed_demo(service)
    httpd = server.ProofMeshHTTPServer(("127.0.0.1", 0), service, public_dashboard=True)
    thread = threading.Thread(target=httpd.serve_forever, daemon=True)
    thread.start()
    base = f"http://127.0.0.1:{httpd.server_port}"
    try:
        # Raw HTTP check: Accept-Encoding: gzip yields Content-Encoding: gzip and smaller wire bytes.
        import http.client
        raw_conn = http.client.HTTPConnection("127.0.0.1", httpd.server_port, timeout=5)
        raw_conn.request("GET", "/api/cluster/live", headers={"Accept-Encoding": "identity"})
        plain_resp = raw_conn.getresponse()
        plain_bytes = plain_resp.read()
        assert plain_resp.getheader("Content-Encoding") is None
        assert len(plain_bytes) >= 1024
        raw_conn.close()

        gz_conn = http.client.HTTPConnection("127.0.0.1", httpd.server_port, timeout=5)
        gz_conn.request("GET", "/api/cluster/live", headers={"Accept-Encoding": "gzip"})
        gz_resp = gz_conn.getresponse()
        wire_bytes = gz_resp.read()
        assert gz_resp.getheader("Content-Encoding") == "gzip"
        assert "Accept-Encoding" in (gz_resp.getheader("Vary") or "")
        assert len(wire_bytes) < len(plain_bytes)
        assert gzip.decompress(wire_bytes) == plain_bytes
        gz_conn.close()

        # Respect gzip;q=0 opt-out.
        optout_conn = http.client.HTTPConnection("127.0.0.1", httpd.server_port, timeout=5)
        optout_conn.request("GET", "/api/cluster/live", headers={"Accept-Encoding": "gzip;q=0"})
        optout_resp = optout_conn.getresponse()
        assert optout_resp.getheader("Content-Encoding") is None
        assert optout_resp.read() == plain_bytes
        optout_conn.close()

        # ProofMesh CLI client transparently decodes the compressed response.
        data = cli.request_json(SimpleNamespace(url=base, token=None), "/api/cluster/live")
        assert data == json.loads(plain_bytes)
    finally:
        close_idle_connections()
        httpd.shutdown()
        httpd.server_close()
        thread.join(timeout=2)


# gzip 契约矩阵：直连（keep-alive 池）与显式代理两条路径断言同一组性质，
# 所以每个场景只写一次并按 _GZIP_PATHS 参数化，断言只落在对外行为上。

_GZIP_PATHS = ("pooled", "proxied")
_POOL_KEY = ("http", "gzip.test", 0)


def _fake_raw(body, *, encoding="gzip", read_size=None, status=200, reason="OK"):
    """http.client.HTTPResponse 替身；read_size 模拟传输层把 gzip 流切碎。"""
    headers = email.message.Message()
    headers["Content-Encoding"] = encoding
    headers["Content-Length"] = str(len(body))
    cursor = [0]

    def read(amt=None):
        limits = [len(body) - cursor[0]] + [x for x in (amt, read_size) if x is not None]
        chunk = body[cursor[0]:cursor[0] + min(limits)]
        cursor[0] += len(chunk)
        return chunk

    return SimpleNamespace(
        read=read, close=lambda: None, isclosed=lambda: cursor[0] >= len(body),
        geturl=lambda: "http://gzip.test/", headers=headers, version=11,
        status=status, reason=reason, will_close=False,
    )


class _RecordingPool:
    def __init__(self):
        self.released = []

    def release(self, key, conn):
        self.released.append((key, conn))


def _open_gzip(path, body, **kwargs):
    raw = _fake_raw(body, **kwargs)
    if path != "pooled":
        return SimpleNamespace(response=_ProxyGzipResponse(raw), pool=None, conn=None)
    conn, pool = _FakePooledConnection(), _RecordingPool()
    response = _KeepAliveResponse(raw, conn, pool, _POOL_KEY, "http://gzip.test/")
    return SimpleNamespace(response=response, pool=pool, conn=conn)


def _decoder(stream):
    return getattr(stream.response, "_raw", stream.response)._decoder


def _drain(response, step):
    return b"".join(iter(lambda: response.read(step), b""))


def _corrupt(member, at):
    data = bytearray(member)
    data[at] ^= 0xFF
    return bytes(data)


@pytest.mark.parametrize("path", _GZIP_PATHS)
def test_gzip_single_member_and_alias_decode(path):
    for payload in (b"", b'{"ok":true,"items":[1,2,3]}', b"Z" * 50000):
        for encoding in ("gzip", "x-gzip"):
            stream = _open_gzip(path, gzip.compress(payload), encoding=encoding)
            assert stream.response.read() == payload
            assert all(stream.response.headers.get(h) is None for h in ("Content-Encoding", "Content-Length"))


@pytest.mark.parametrize("path", _GZIP_PATHS)
def test_gzip_concatenated_members_decode_exactly(path):
    for members in ((b"first", b"second"), (b"alpha", b"", b"gamma"), (b"page-1" * 512, b"page-2" * 512)):
        body = b"".join(gzip.compress(member) for member in members)
        expected = b"".join(members)
        for read_size in (None, 1, 7, 1024):
            stream = _open_gzip(path, body, read_size=read_size)
            assert (stream.response.read() if read_size is None else _drain(stream.response, read_size)) == expected


@pytest.mark.parametrize("path", _GZIP_PATHS)
def test_gzip_truncated_body_raises_incomplete_read(path):
    single = gzip.compress(b'{"ok":true}')
    for body in (single[:-8], single[:12], gzip.compress(b"first") + gzip.compress(b"second")[:-6],
                 gzip.compress(b"ok") + gzip.compress(b"next")[:6]):
        with pytest.raises(IncompleteRead):
            _open_gzip(path, body).response.read()


@pytest.mark.parametrize("path", _GZIP_PATHS)
def test_gzip_damaged_member_raises_oserror_not_zlib_error(path):
    second = gzip.compress(b"second")
    for body in (_corrupt(gzip.compress(b'{"ok":true}'), -8),
                 gzip.compress(b"first") + _corrupt(second, len(second) // 2),
                 gzip.compress(b"first") + _corrupt(second, -8),
                 gzip.compress(b"first") + b"not-a-member"):
        with pytest.raises(OSError) as captured:
            _open_gzip(path, body).response.read()
        assert not isinstance(captured.value, (zlib.error, IncompleteRead))
        assert "invalid gzip response" in str(captured.value)


@pytest.mark.parametrize("path", _GZIP_PATHS)
def test_gzip_bounded_read_streams_without_inflating_whole_body(path):
    payload = b"Z" * (8 * 1024 * 1024)
    stream = _open_gzip(path, gzip.compress(payload))
    assert stream.response.read(4096) == payload[:4096]
    # 只解出 4096 字节，解码器仍挂着未消费的压缩输入：没有整块膨胀。
    assert _decoder(stream)._decompressor.unconsumed_tail
    assert _drain(stream.response, 64 * 1024) == payload[4096:]


def test_gzip_connection_ownership():
    payload = b"x" * 50000
    stream = _open_gzip("pooled", gzip.compress(payload))
    assert stream.response.read() == payload
    assert stream.pool.released == [(_POOL_KEY, stream.conn)] and stream.conn.closed is False
    for read_size in (1, 3, 1024):
        stream = _open_gzip("pooled", gzip.compress(payload), read_size=read_size)
        assert stream.response.read(16) == payload[:16]
        stream.response.close()
        assert stream.pool.released == [] and stream.conn.closed is True
    for body, error in ((gzip.compress(b'{"ok":true}')[:-8], IncompleteRead),
                        (_corrupt(gzip.compress(b'{"ok":true}'), -8), OSError)):
        stream = _open_gzip("pooled", body)
        with pytest.raises(error):
            stream.response.read()
        assert stream.pool.released == [] and stream.conn.closed is True


@pytest.mark.parametrize("path", _GZIP_PATHS)
def test_gzip_bodyless_responses_are_complete(path):
    for status in (204, 304):
        stream = _open_gzip(path, b"", status=status)
        assert stream.response.status == status and stream.response.read() == b""
    if path == "pooled":
        assert stream.pool.released == [(_POOL_KEY, stream.conn)]


@pytest.mark.parametrize("status", [404, 503])
def test_proxy_gzip_error_body_is_decoded(status):
    payload = json.dumps({"error": HOST_UPGRADE_MESSAGE}).encode()
    raw = _fake_raw(gzip.compress(payload), status=status, reason="upstream failed")
    wrapped = _ProxyGzipHandler().http_response(Request("http://gzip.test/"), raw)
    assert isinstance(wrapped, _ProxyGzipResponse)
    assert (wrapped.status, wrapped.reason) == (status, "upstream failed")
    assert wrapped.read() == payload and wrapped.headers.get("Content-Encoding") is None
