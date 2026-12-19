"""A lost response on a reused connection does not imply the request was lost."""

from http.client import RemoteDisconnected
from unittest.mock import Mock
from urllib.error import URLError
from urllib.request import Request

import pytest

from proofmesh.http_transport import KeepAliveHTTPHandler


@pytest.mark.parametrize(('method', 'body', 'attempts'), [
    ('POST', b'{"worker_id":"fixture"}', 1),
    ('POST', None, 1),
    ('PATCH', b'patch', 1),
    ('GET', None, 2),
    ('HEAD', None, 2),
    ('PUT', b'replacement', 2),
    ('PUT', iter([b'stream']), 1),
])
def test_disconnect_after_send_limits_replay(method, body, attempts):
    pooled, fresh = Mock(), Mock()
    for connection in (pooled, fresh):
        # request() has already succeeded when reading the response fails.
        connection.getresponse.side_effect = RemoteDisconnected('response lost')
    pool = Mock()
    pool.acquire.side_effect = [pooled, None]
    request = Request('https://fixture.invalid/job', data=body, method=method)
    request.timeout = 1
    with pytest.raises(URLError):
        KeepAliveHTTPHandler(pool=pool).do_open(Mock(return_value=fresh), request)
    assert pooled.request.call_count == 1
    pooled.close.assert_called_once()
    assert fresh.request.call_count == attempts - 1


def test_https_pool_keys_keep_the_exact_tls_context_alive():
    import ssl
    from proofmesh.http_transport import KeepAliveHTTPSHandler

    pool = Mock()
    pool.acquire.return_value = None
    handler = KeepAliveHTTPSHandler(pool=pool)
    first = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    second = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    for context in (first, first, second):
        request = Request('https://fixture.invalid/jobs')
        request.timeout = 1
        connection = Mock()
        connection.getresponse.side_effect = RemoteDisconnected('no reply')
        with pytest.raises(URLError):
            handler.do_open(Mock(return_value=connection), request, context=context)
    keys = [entry.args[0] for entry in pool.acquire.call_args_list]
    assert keys[0] == keys[1] and keys[0] != keys[2]
    assert keys[0][-1] is first and keys[2][-1] is second


def proxy_response(raw):
    from email.message import Message
    from io import BytesIO
    from urllib.response import addinfourl
    from proofmesh.http_transport import _ProxyGzipHandler

    headers = Message()
    headers["Content-Encoding"] = "gzip"
    headers["Content-Length"] = str(len(raw))
    response = addinfourl(BytesIO(raw), headers, 'http://fixture.invalid/', 200)
    return _ProxyGzipHandler().http_response(None, response), response


def test_proxy_gzip_line_iteration_uses_one_buffer_across_members():
    import gzip

    prefix = b'a' * 50000
    raw = gzip.compress(b"head\n" + prefix) + gzip.compress(b"b\n\nlast")
    decoded, source = proxy_response(raw)
    with decoded:
        assert decoded.read(2) == b"he"
        assert decoded.readline(0) == b""
        assert decoded.readline() == b"ad\n"
        assert decoded.readline(3) == b"aaa"
        assert list(decoded) == [prefix[3:] + b"b\n", b"\n", b"last"]
        assert decoded.readlines() == []
        assert decoded.read() == b""
        assert decoded.getcode() == 200
        assert decoded.geturl() == 'http://fixture.invalid/'
        assert "content-length" not in decoded.headers
        assert "content-encoding" not in decoded.headers
    assert decoded.closed and source.closed


def test_proxy_gzip_iteration_reports_truncated_member_and_closes_source():
    import gzip
    from http.client import IncompleteRead

    decoded, source = proxy_response(gzip.compress(b"complete\npartial")[:-4])
    with decoded, pytest.raises(IncompleteRead):
        list(decoded)
    assert source.closed


def test_stale_probe_keeps_idle_socket_when_select_cannot_address_it(monkeypatch):
    import select
    import socket
    from types import SimpleNamespace
    from proofmesh.http_transport import _socket_is_stale

    if not hasattr(select, "poll"):
        pytest.skip("poll not available")
    left, right = socket.socketpair()
    with left, right:
        monkeypatch.setattr(select, "select", Mock(side_effect=ValueError("descriptor out of range")))
        conn = SimpleNamespace(sock=left)
        assert not _socket_is_stale(conn)
        right.sendall(b'x')
        assert _socket_is_stale(conn)
        assert left.recv(1) == b'x'
        right.close()
        assert _socket_is_stale(conn)


def test_socket_probe_without_poll_uses_nonblocking_select(monkeypatch):
    import select
    import socket
    from types import SimpleNamespace
    from proofmesh.http_transport import _socket_is_stale

    monkeypatch.delattr(select, "poll", raising=False)
    left, right = socket.socketpair()
    with left, right:
        conn = SimpleNamespace(sock=left)
        assert not _socket_is_stale(conn)
        right.sendall(b"data")
        assert _socket_is_stale(conn)
        assert left.recv(4) == b"data"
    assert _socket_is_stale(conn)


def test_proxy_gzip_context_close_discards_a_partially_read_response():
    import gzip

    decoded, source = proxy_response(gzip.compress(b"line\n" * 50000))
    with decoded:
        assert decoded.readline() == b"line\n"
        assert not source.closed
    assert source.closed
    with pytest.raises(ValueError):
        decoded.read(1)


def test_build_opener_does_not_shadow_caller_https_or_http_handlers():
    import ssl
    import urllib.request
    from proofmesh.http_transport import KeepAliveHTTPSHandler, build_opener

    ctx = ssl.create_default_context()
    custom_https = KeepAliveHTTPSHandler(context=ctx)
    opener = build_opener(custom_https)
    https_handlers = [h for h in opener.handle_open["https"] if isinstance(h, urllib.request.HTTPSHandler)]
    assert https_handlers == [custom_https]

    plain_https = urllib.request.HTTPSHandler(context=ctx)
    opener2 = build_opener(plain_https)
    https_handlers2 = [h for h in opener2.handle_open["https"] if isinstance(h, urllib.request.HTTPSHandler)]
    assert https_handlers2 == [plain_https]


def test_is_gzip_encoded_checks_all_content_encoding_headers():
    import email.message
    from proofmesh.http_transport import _is_gzip_encoded

    single = email.message.Message()
    single.add_header("Content-Encoding", "gzip")
    assert _is_gzip_encoded(single)

    stacked = email.message.Message()
    stacked.add_header("Content-Encoding", "gzip")
    stacked.add_header("Content-Encoding", "deflate")
    assert not _is_gzip_encoded(stacked)


def test_worker_read_error_body_catches_incomplete_read():
    import http.client
    from proofmesh.worker import _read_error_body

    class TruncatedError:
        def read(self, _n):
            raise http.client.IncompleteRead(b"partial", 10)

    assert _read_error_body(TruncatedError()) == ""
