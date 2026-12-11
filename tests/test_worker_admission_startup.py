"""Transport failures during the Worker's initial admission policy read."""

import gzip
import threading
from contextlib import contextmanager
from http.client import IncompleteRead, LineTooLong
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from unittest.mock import Mock
from urllib.error import HTTPError
from urllib.request import ProxyHandler

import pytest

from proofmesh import worker
from proofmesh.http_transport import ConnectionPool, build_opener

ADMISSION_PATH = "/api/verifiers/admission"
POLICY = b'{"member_id":"fixture"}'
GZIP_POLICY = gzip.compress(POLICY)


def fixed_response(body, *, missing=0, gzipped=False):
    headers = b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: "
    headers += str(len(body) + missing).encode() + b"\r\n"
    if gzipped:
        headers += b"Content-Encoding: gzip\r\n"
    return headers + b"\r\n" + body


SUCCESS_RESPONSE = fixed_response(POLICY)
BAD_STATUS_RESPONSE = b"invalid status from temporary proxy\r\n"


@contextmanager
def policy_host(responses):
    requests = []

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            requests.append(self.path)
            if len(requests) <= len(responses):
                try:
                    self.wfile.write(responses[len(requests) - 1])
                except (BrokenPipeError, ConnectionResetError):
                    pass

        def log_message(self, *args):
            pass

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        thread = threading.Thread(target=server.serve_forever, args=(0.01,))
        thread.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}", requests
        finally:
            server.shutdown()
            thread.join()


@pytest.mark.parametrize("first_response", [
    fixed_response(b'{"member_id":"valid-prefix"}', missing=23),
    b"HTTP/1.1 200 OK\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n10\r\n{",
    fixed_response(GZIP_POLICY[:-4], gzipped=True),
    fixed_response(GZIP_POLICY, missing=23, gzipped=True),
], ids=["fixed-length-valid-json-prefix", "chunked", "incomplete-gzip-member", "fixed-length-gzip"])
@pytest.mark.parametrize("proxy", [False, True], ids=["pooled", "proxy"])
def test_admission_startup_retries_an_incomplete_body(first_response, proxy, monkeypatch, caplog):
    waits = []
    monkeypatch.setattr(worker.time, "sleep", waits.append)

    # Give the successful response a complete gzip body too. Its Content-Length counts compressed bytes.
    with policy_host([first_response, fixed_response(GZIP_POLICY, gzipped=True)]) as (url, requests):
        if proxy:
            monkeypatch.setenv("no_proxy", "localhost")
            proxy_handler = ProxyHandler({"http": url})
            monkeypatch.setattr(worker, "build_opener", lambda *handlers: build_opener(proxy_handler, *handlers))
            url = "http://host.invalid"
            path = url + ADMISSION_PATH
        else:
            monkeypatch.setattr(worker, "build_opener", lambda *handlers: build_opener(ProxyHandler({}), *handlers))
            path = ADMISSION_PATH
        assert worker.load_host_admission(url, None, once=True) == {"member_id": "fixture"}
        assert requests == [path, path]
    assert waits == [1]
    assert "Host admission unavailable (IncompleteRead)" in caplog.text


def test_admission_startup_retries_a_bad_status_line(monkeypatch, caplog):
    monkeypatch.setattr(worker, "build_opener", lambda *handlers: build_opener(ProxyHandler({}), *handlers))
    waits = []
    monkeypatch.setattr(worker.time, "sleep", waits.append)

    with policy_host([BAD_STATUS_RESPONSE, SUCCESS_RESPONSE]) as (url, requests):
        assert worker.load_host_admission(url, None, once=True) == {"member_id": "fixture"}
        assert requests == [ADMISSION_PATH, ADMISSION_PATH]
    assert waits == [1]
    assert "Host admission unavailable (BadStatusLine)" in caplog.text


def test_admission_startup_bad_status_line_respects_once_limit(monkeypatch):
    monkeypatch.setattr(worker, "build_opener", lambda *handlers: build_opener(ProxyHandler({}), *handlers))
    waits = []
    monkeypatch.setattr(worker.time, "sleep", waits.append)
    attempts = worker.ONCE_ADMISSION_RETRIES + 1

    with policy_host([BAD_STATUS_RESPONSE] * attempts + [SUCCESS_RESPONSE]) as (url, requests):
        message = rf"Host admission still unavailable after {attempts} attempts \(BadStatusLine\)"
        with pytest.raises(ValueError, match=message):
            worker.load_host_admission(url, None, once=True)
        assert requests == [ADMISSION_PATH] * attempts
    assert waits == [1, 2, 4, 8, 15, 15]


@pytest.mark.parametrize(("response", "error"), [
    (fixed_response(b"{"), ValueError),
    (b"HTTP/1.1 200 " + b"x" * 65537 + b"\r\n", LineTooLong),
    (b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Length: 0\r\n\r\n", HTTPError),
])
def test_admission_startup_does_not_retry_complete_invalid_response(response, error, monkeypatch):
    monkeypatch.setattr(worker, "build_opener", lambda *handlers: build_opener(ProxyHandler({}), *handlers))
    waits = []
    monkeypatch.setattr(worker.time, "sleep", waits.append)

    with policy_host([response, SUCCESS_RESPONSE]) as (url, requests):
        with pytest.raises(error):
            worker.load_host_admission(url, None, once=True)
        assert requests == [ADMISSION_PATH]
    assert waits == []


def test_truncated_fixed_length_body_discards_the_connection():
    response = fixed_response(POLICY, missing=23).replace(b"Connection: close", b"Connection: keep-alive")
    pool = Mock(spec=ConnectionPool)
    pool.acquire.return_value = None
    opener = build_opener(ProxyHandler({}), pool=pool)
    with policy_host([response]) as (url, _):
        with opener.open(url + ADMISSION_PATH, timeout=5) as opened:
            with pytest.raises(IncompleteRead) as exc:
                opened.read()
    assert exc.value.expected == 23
    pool.release.assert_not_called()


def test_admission_startup_keeps_once_retry_limit(monkeypatch):
    attempts = []
    waits = []

    def incomplete(*args):
        attempts.append(args)
        raise IncompleteRead(b"")

    monkeypatch.setattr(worker, "request_host_json", incomplete)
    monkeypatch.setattr(worker.time, "sleep", waits.append)
    with pytest.raises(ValueError, match=r"Host admission still unavailable after \d+ attempts \(IncompleteRead\)"):
        worker.load_host_admission("http://127.0.0.1:9", None, once=True)

    assert len(attempts) == worker.ONCE_ADMISSION_RETRIES + 1
    assert waits == [1, 2, 4, 8, 15, 15]
