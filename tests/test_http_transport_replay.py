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
