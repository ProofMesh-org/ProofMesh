"""Contract for transport-error handling in Host admission retries (#413 §6).

A malformed status line (BadStatusLine) is transient transport noise and is
retried like the narrow transient transport family. Configuration errors
(InvalidURL, LineTooLong) exit the admission loop on the first attempt.
Truncated-body (IncompleteRead) retry is tracked in #455 and is deliberately
not duplicated here.
"""

from __future__ import annotations

import http.client
import urllib.error

import pytest

from proofmesh import worker


@pytest.mark.parametrize(
    "error",
    [
        http.client.InvalidURL("invalid url"),
        http.client.LineTooLong("status line too long"),
    ],
)
def test_admission_permanent_http_errors_exit_on_first_attempt(error, monkeypatch):
    calls: list = []

    def permanent(url, token, path):
        calls.append(path)
        raise error

    monkeypatch.setattr(worker, "request_host_json", permanent)
    monkeypatch.setattr(worker.time, "sleep", lambda *_args: None)
    with pytest.raises(type(error)):
        worker.load_host_admission("http://host.invalid", "tok", once=False)
    assert calls == ["/api/verifiers/admission"]


def test_admission_retries_bad_status_line_then_succeeds(monkeypatch):
    calls: list = []

    def flaky(url, token, path):
        calls.append(path)
        if len(calls) == 1:
            raise http.client.BadStatusLine("transient garbage status line")
        return {"member_id": "m-1"}

    monkeypatch.setattr(worker, "request_host_json", flaky)
    monkeypatch.setattr(worker.time, "sleep", lambda *_args: None)
    policy = worker.load_host_admission("http://host.invalid", "tok", once=False)
    assert policy == {"member_id": "m-1"}
    assert len(calls) == 2


def test_admission_retries_transient_transport_causes(monkeypatch):
    calls: list = []

    def transient(url, token, path):
        calls.append(path)
        raise urllib.error.URLError(ConnectionRefusedError("connection refused"))

    monkeypatch.setattr(worker, "request_host_json", transient)
    monkeypatch.setattr(worker.time, "sleep", lambda *_args: None)
    with pytest.raises(ValueError, match="unavailable"):
        worker.load_host_admission("http://host.invalid", "tok", once=True)
    assert len(calls) == worker.ONCE_ADMISSION_RETRIES + 1
