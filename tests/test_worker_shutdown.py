import threading

from proofmesh.worker import VerifierWorker


def test_request_stop_cancels_active_leases():
    worker = VerifierWorker("http://127.0.0.1:1", backend="mock", poll_wait=0)
    lease = threading.Event()
    worker._lease_events.add(lease)
    worker.request_stop()
    assert worker.stop_event.is_set()
    assert lease.is_set()


def test_stop_is_idempotent():
    worker = VerifierWorker("http://127.0.0.1:1", backend="mock", poll_wait=0)
    worker.stop()
    worker.stop()
    assert worker.stop_event.is_set()
