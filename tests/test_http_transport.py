import email.message
import gzip
import json
import threading
import time
import tracemalloc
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
    _GzipDecoder,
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


# gzip scenario matrix: the pooled keep-alive path and the explicit-proxy fallback
# path must decode byte for byte identically, so most cases run on both.

_GZIP_PATHS = ("pooled", "proxied")
_POOL_KEY = ("http", "gzip.test", 0)


def _gzip_headers(body, encoding="gzip"):
    headers = email.message.Message()
    headers["Content-Encoding"] = encoding
    headers["Content-Length"] = str(len(body))
    return headers


class _FakeHTTPResponse:
    """Stand-in for http.client.HTTPResponse shared by both transport paths."""

    def __init__(self, body, *, encoding="gzip", headers=None, version=11, will_close=False,
                 read_size=None, status=200, reason="OK"):
        self._body = body
        self._offset = 0
        self._closed = False
        self._read_size = read_size
        self.headers = headers if headers is not None else _gzip_headers(body, encoding=encoding)
        self.version = version
        self.will_close = will_close
        self.status = status
        self.reason = reason

    def read(self, amt=None):
        if self._closed:
            return b""
        limit = len(self._body) - self._offset
        if amt is not None:
            limit = min(limit, amt)
        if self._read_size is not None:
            limit = min(limit, self._read_size)
        chunk = self._body[self._offset:self._offset + limit]
        self._offset += len(chunk)
        return chunk

    def isclosed(self):
        return self._offset >= len(self._body)

    def close(self):
        self._closed = True

    def geturl(self):
        return "http://gzip.test/"


class _RecordingPool:
    def __init__(self):
        self.released = []

    def release(self, key, conn):
        self.released.append((key, conn))


def _open_gzip(path, body, **kwargs):
    raw = _FakeHTTPResponse(body, **kwargs)
    if path == "pooled":
        conn = _FakePooledConnection()
        pool = _RecordingPool()
        response = _KeepAliveResponse(raw, conn, pool, _POOL_KEY, "http://gzip.test/")
        return SimpleNamespace(path=path, response=response, raw=raw, pool=pool, conn=conn)
    return SimpleNamespace(path=path, response=_ProxyGzipResponse(raw), raw=raw, pool=None, conn=None)


def _decoder(stream):
    return stream.response._decoder if stream.path == "proxied" else stream.response._raw._decoder


def _read_to_eof(stream, step):
    chunks = []
    while True:
        chunk = stream.response.read(step)
        if not chunk:
            return b"".join(chunks)
        chunks.append(chunk)


def _corrupt_payload(member):
    data = bytearray(member)
    data[len(data) // 2] ^= 0xFF
    return bytes(data)


def _corrupt_trailer(member):
    data = bytearray(member)
    data[-8] ^= 0xFF
    return bytes(data)


@pytest.mark.parametrize("path", _GZIP_PATHS)
@pytest.mark.parametrize("encoding", ["gzip", "x-gzip"])
def test_gzip_single_member_decodes_on_both_paths(path, encoding):
    payload = json.dumps({"ok": True, "items": [f"lemma-{i}" for i in range(20)]}).encode()
    stream = _open_gzip(path, gzip.compress(payload), encoding=encoding)

    assert stream.response.read() == payload
    assert stream.response.headers.get("Content-Encoding") is None
    assert stream.response.headers.get("Content-Length") is None
    assert _decoder(stream).members == 1
    assert _decoder(stream).complete is True


@pytest.mark.parametrize("path", _GZIP_PATHS)
@pytest.mark.parametrize(
    "members",
    [
        (b"first", b"second"),
        (b"alpha", b"beta", b"gamma"),
        (b"first", b"", b"second"),
    ],
)
def test_gzip_concatenated_members_decode_every_member(path, members):
    stream = _open_gzip(path, b"".join(gzip.compress(member) for member in members))

    assert stream.response.read() == b"".join(members)
    assert _decoder(stream).members == len(members)


@pytest.mark.parametrize("path", _GZIP_PATHS)
@pytest.mark.parametrize("read_size", [1, 3, 7, 1024])
def test_gzip_members_split_across_transport_chunks(path, read_size):
    members = (b"first-member" * 4, b"", b"second-member" * 4)
    body = b"".join(gzip.compress(member) for member in members)
    stream = _open_gzip(path, body, read_size=read_size)

    assert stream.response.read() == b"".join(members)
    assert _decoder(stream).members == len(members)


@pytest.mark.parametrize("path", _GZIP_PATHS)
@pytest.mark.parametrize(
    "truncated",
    [
        gzip.compress(b'{"ok":true}')[:-8],  # trailer (CRC32 + ISIZE) cut off
        gzip.compress(b'{"ok":true}')[:12],  # header plus a fragment of the deflate data
    ],
)
def test_gzip_truncated_body_raises_incomplete_read(path, truncated):
    stream = _open_gzip(path, truncated)

    with pytest.raises(IncompleteRead):
        stream.response.read()


@pytest.mark.parametrize("path", _GZIP_PATHS)
def test_gzip_truncated_later_member_raises_incomplete_read(path):
    body = gzip.compress(b"first") + gzip.compress(b"second")[:-6]
    stream = _open_gzip(path, body)

    with pytest.raises(IncompleteRead):
        stream.response.read()


@pytest.mark.parametrize("path", _GZIP_PATHS)
@pytest.mark.parametrize("corrupt", [_corrupt_payload, _corrupt_trailer])
def test_gzip_corruption_in_later_member_raises_oserror(path, corrupt):
    # Only validating the first member would silently return b"first" here.
    body = gzip.compress(b"first") + corrupt(gzip.compress(b"second"))
    stream = _open_gzip(path, body)

    with pytest.raises(OSError) as captured:
        stream.response.read()
    assert not isinstance(captured.value, zlib.error)
    assert not isinstance(captured.value, IncompleteRead)


@pytest.mark.parametrize("path", _GZIP_PATHS)
def test_gzip_corrupt_checksum_raises_oserror_not_zlib_error(path):
    body = bytearray(gzip.compress(b'{"ok":true}'))
    body[-8] ^= 0xFF  # CRC32 mismatch, trailer still structurally complete
    stream = _open_gzip(path, bytes(body))

    with pytest.raises(OSError) as captured:
        stream.response.read()
    assert not isinstance(captured.value, zlib.error)
    assert "invalid gzip response" in str(captured.value)


@pytest.mark.parametrize("path", _GZIP_PATHS)
def test_gzip_trailing_garbage_is_rejected(path):
    stream = _open_gzip(path, gzip.compress(b"ok") + b"not-a-member")

    with pytest.raises(OSError) as captured:
        stream.response.read()
    assert not isinstance(captured.value, IncompleteRead)


@pytest.mark.parametrize("path", _GZIP_PATHS)
def test_gzip_partial_trailing_member_is_rejected(path):
    stream = _open_gzip(path, gzip.compress(b"ok") + gzip.compress(b"next")[:6])

    with pytest.raises(IncompleteRead):
        stream.response.read()


@pytest.mark.parametrize("path", _GZIP_PATHS)
def test_gzip_empty_body_with_gzip_header_is_complete(path):
    stream = _open_gzip(path, b"")

    assert stream.response.read() == b""
    assert stream.response.read() == b""
    assert _decoder(stream).complete is True


@pytest.mark.parametrize("path", _GZIP_PATHS)
def test_gzip_empty_member_only_body_decodes_to_empty(path):
    stream = _open_gzip(path, gzip.compress(b""))

    assert stream.response.read() == b""
    assert _decoder(stream).members == 1


@pytest.mark.parametrize("path", _GZIP_PATHS)
def test_gzip_bounded_read_does_not_inflate_the_whole_body(path):
    payload = b"Z" * (8 * 1024 * 1024)
    stream = _open_gzip(path, gzip.compress(payload))
    decoder = _decoder(stream)

    tracemalloc.start()
    try:
        first = stream.response.read(4096)
        _, peak = tracemalloc.get_traced_memory()
    finally:
        tracemalloc.stop()

    assert first == payload[:4096]
    # Inflating one 16 KiB compressed block unbounded would allocate the whole 8 MiB here.
    assert peak < 512 * 1024
    assert decoder.has_pending is True
    assert _read_to_eof(stream, 32 * 1024) == payload[4096:]
    assert decoder.complete is True


@pytest.mark.parametrize("path", _GZIP_PATHS)
def test_gzip_concatenated_members_survive_bounded_reads(path):
    members = (b"alpha" * 512, b"", b"beta" * 1024, b"gamma" * 7)
    body = b"".join(gzip.compress(member) for member in members)
    stream = _open_gzip(path, body)

    assert _read_to_eof(stream, 7) == b"".join(members)
    assert _decoder(stream).members == len(members)


@pytest.mark.parametrize("path", _GZIP_PATHS)
def test_gzip_zero_length_read_is_harmless(path):
    payload = b"payload"
    stream = _open_gzip(path, gzip.compress(payload))

    assert stream.response.read(0) == b""
    assert stream.response.read() == payload


@pytest.mark.parametrize("path", _GZIP_PATHS)
def test_gzip_decoder_keeps_output_bounded_per_feed(path):
    decoder = _GzipDecoder()
    payload = b"Q" * (4 * 1024 * 1024)
    body = gzip.compress(payload)

    assert decoder.feed(body, 10) == payload[:10]
    assert decoder.has_pending is True
    assert decoder._buffered == bytearray()
    assert decoder.members == 0

    collected = [decoder.feed(b"", 10)]
    while decoder.has_pending:
        collected.append(decoder.feed(b"", 65536))
    collected.append(decoder.finish())
    assert b"".join(collected) == payload[10:]
    assert decoder.members == 1
    assert decoder.complete is True


def test_gzip_pooled_complete_read_returns_connection_to_pool():
    payload = b"returned to the pool" * 100
    stream = _open_gzip("pooled", gzip.compress(payload))

    assert stream.response.read() == payload
    assert stream.pool.released == [(_POOL_KEY, stream.conn)]
    assert stream.conn.closed is False
    assert stream.raw._closed is False


@pytest.mark.parametrize("read_size", [1, 3, 1024])
def test_gzip_pooled_early_close_does_not_return_connection_to_pool(read_size):
    payload = b"x" * 50000
    stream = _open_gzip("pooled", gzip.compress(payload), read_size=read_size)

    assert stream.response.read(16) == payload[:16]
    stream.response.close()

    assert stream.pool.released == []
    assert stream.conn.closed is True
    assert stream.raw._closed is True


def test_gzip_pooled_truncated_body_drops_connection():
    stream = _open_gzip("pooled", gzip.compress(b'{"ok":true}')[:-8])

    with pytest.raises(IncompleteRead):
        stream.response.read()

    assert stream.pool.released == []
    assert stream.conn.closed is True


def test_gzip_pooled_corrupt_body_drops_connection():
    body = bytearray(gzip.compress(b'{"ok":true}'))
    body[-8] ^= 0xFF
    stream = _open_gzip("pooled", bytes(body))

    with pytest.raises(OSError):
        stream.response.read()

    assert stream.pool.released == []
    assert stream.conn.closed is True


def test_gzip_pooled_connection_close_response_is_not_pooled():
    stream = _open_gzip("pooled", gzip.compress(b"close me"), will_close=True)

    assert stream.response.read() == b"close me"
    assert stream.pool.released == []
    assert stream.conn.closed is True


def test_gzip_pooled_response_without_content_encoding_is_untouched():
    compressed = gzip.compress(b'{"plain":true}')
    stream = _open_gzip("pooled", compressed, headers=email.message.Message())

    assert stream.response.read() == compressed
    assert _decoder(stream) is None


@pytest.mark.parametrize("status", [404, 503])
def test_proxy_gzip_error_response_body_is_decoded(status):
    payload = json.dumps({"error": HOST_UPGRADE_MESSAGE}).encode()
    raw = _FakeHTTPResponse(gzip.compress(payload), status=status, reason="upstream failed")
    response = _ProxyGzipResponse(raw)

    assert response.status == status
    assert response.reason == "upstream failed"
    assert response.read() == payload
    assert response.getcode() == status
    assert response.headers.get("Content-Encoding") is None


@pytest.mark.parametrize("status", [204, 304])
def test_proxy_gzip_bodyless_status_decodes_to_empty(status):
    response = _ProxyGzipResponse(_FakeHTTPResponse(b"", status=status, reason=""))

    assert response.status == status
    assert response.read() == b""
    assert response.read() == b""


def test_proxy_gzip_handler_decodes_only_gzip_responses():
    handler = _ProxyGzipHandler()
    gzip_raw = _FakeHTTPResponse(gzip.compress(b"proxied"))
    wrapped = handler.http_response(Request("http://gzip.test/"), gzip_raw)
    assert isinstance(wrapped, _ProxyGzipResponse)
    assert wrapped.read() == b"proxied"

    plain_raw = _FakeHTTPResponse(b"plain", headers=email.message.Message())
    assert handler.http_response(Request("http://gzip.test/"), plain_raw) is plain_raw


def _gzip_bodyless_server():
    compressed = gzip.compress(b"x" * 32)

    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, fmt, *args):
            pass

        def do_GET(self):
            self.server.request_count += 1
            if self.path == "/no-content":
                self.send_response(204)
                self.send_header("Content-Encoding", "gzip")
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            if self.path == "/not-modified":
                self.send_response(304)
                self.send_header("Content-Encoding", "gzip")
                self.end_headers()
                return
            body = gzip.compress(json.dumps({"path": self.path}).encode())
            self.send_response(200)
            self.send_header("Content-Encoding", "gzip")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_HEAD(self):
            self.server.request_count += 1
            self.send_response(200)
            self.send_header("Content-Encoding", "gzip")
            self.send_header("Content-Length", str(len(compressed)))
            self.end_headers()

    return _start_server(Handler)


def test_head_and_bodyless_responses_with_gzip_headers_do_not_raise():
    httpd, thread, base = _gzip_bodyless_server()
    pool = ConnectionPool()
    opener = build_opener(NoRedirect(), pool=pool)
    try:
        for path in ("/no-content", "/not-modified"):
            try:
                with opener.open(Request(base + path), timeout=5) as resp:
                    assert resp.read() == b""
            except HTTPError as exc:
                # urllib turns 304 into HTTPError; what matters is that the transport
                # hands over an empty, undecoded body instead of raising decoding errors.
                assert exc.code == 304
                assert exc.read() == b""
                exc.close()
        head = Request(base + "/head", method="HEAD")
        with opener.open(head, timeout=5) as resp:
            assert resp.status == 200
            assert resp.read() == b""

        # The same pooled connection keeps working after the bodyless responses.
        with opener.open(Request(base + "/after"), timeout=5) as resp:
            assert json.load(resp) == {"path": "/after"}
        assert httpd.accept_count == 1
    finally:
        pool.close_all()
        httpd.shutdown()
        httpd.server_close()
        thread.join(timeout=2)


def test_keepalive_decodes_concatenated_gzip_members_over_a_real_socket():
    parts = (b'{"page":1,"items":["a"]}', b'{"page":2,"items":["b"]}')
    body = b"".join(gzip.compress(part) for part in parts)
    payload = b"".join(parts)

    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, fmt, *args):
            pass

        def do_GET(self):
            self.server.request_count += 1
            self.send_response(200)
            self.send_header("Content-Encoding", "gzip")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    httpd, thread, base = _start_server(Handler)
    pool = ConnectionPool()
    opener = build_opener(NoRedirect(), pool=pool)
    try:
        for _ in range(2):
            with opener.open(Request(base + "/stream"), timeout=5) as resp:
                assert resp.read() == payload
        assert httpd.request_count == 2
        assert httpd.accept_count == 1
    finally:
        pool.close_all()
        httpd.shutdown()
        httpd.server_close()
        thread.join(timeout=2)


def test_http_error_body_with_gzip_is_still_decoded():
    missing = gzip.compress(json.dumps({"error": "no such task"}).encode())

    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, fmt, *args):
            pass

        def do_GET(self):
            self.send_response(404)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Encoding", "gzip")
            self.send_header("Content-Length", str(len(missing)))
            self.end_headers()
            self.wfile.write(missing)

    httpd, thread, base = _start_server(Handler)
    pool = ConnectionPool()
    opener = build_opener(NoRedirect(), pool=pool)
    try:
        with pytest.raises(HTTPError) as exc:
            opener.open(Request(base + "/missing"), timeout=5)
        assert exc.value.code == 404
        assert json.loads(exc.value.read()) == {"error": "no such task"}
        exc.value.close()
    finally:
        pool.close_all()
        httpd.shutdown()
        httpd.server_close()
        thread.join(timeout=2)
