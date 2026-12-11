"""Transport failures during the Worker's initial admission policy read."""

import gzip
import threading
from contextlib import contextmanager
from http.client import BadStatusLine, IncompleteRead
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.error import HTTPError

import pytest

from proofmesh import worker

ADMISSION_PATH = "/api/verifiers/admission"
POLICY = b'{"member_id":"fixture"}'
SUCCESS_RESPONSE = (
    b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: "
    + str(len(POLICY)).encode() + b"\r\n\r\n" + POLICY
)


@contextmanager
def policy_host(responses):
    requests = []

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            requests.append(self.path)
            if len(requests) <= len(responses):
                self.wfile.write(responses[len(requests) - 1])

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
    b"HTTP/1.1 200 OK\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n10\r\n{",
    b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Encoding: gzip\r\n\r\n" + gzip.compress(POLICY)[:-4],
], ids=["chunked", "gzip"])
def test_admission_startup_retries_an_incomplete_body(first_response, monkeypatch, caplog):
    monkeypatch.setenv("no_proxy", "127.0.0.1")
    waits = []
    monkeypatch.setattr(worker.time, "sleep", waits.append)

    with policy_host([first_response, SUCCESS_RESPONSE]) as (url, requests):
        assert worker.load_host_admission(url, None, once=True) == {"member_id": "fixture"}
        assert requests == [ADMISSION_PATH, ADMISSION_PATH]
    assert waits == [1]
    assert "Host admission unavailable (IncompleteRead)" in caplog.text


@pytest.mark.parametrize(("response", "error"), [
    (b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 1\r\n\r\n{", ValueError),
    (b"not a valid status line\r\n\r\n", BadStatusLine),
    (b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Length: 0\r\n\r\n", HTTPError),
])
def test_admission_startup_does_not_retry_complete_invalid_response(response, error, monkeypatch):
    monkeypatch.setenv("no_proxy", "127.0.0.1")
    waits = []
    monkeypatch.setattr(worker.time, "sleep", waits.append)

    with policy_host([response, SUCCESS_RESPONSE]) as (url, requests):
        with pytest.raises(error):
            worker.load_host_admission(url, None, once=True)
        assert requests == [ADMISSION_PATH]
    assert waits == []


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
