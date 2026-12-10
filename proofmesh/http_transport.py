"""Stdlib-only HTTP/1.1 Keep-Alive connection pool and gzip transport for ProofMesh clients."""

import atexit
import email.message
import http.client
import io
import json
import select
import socket
import threading
import time
import urllib.request
import zlib
from collections import deque
from urllib.error import URLError
from urllib.parse import urlsplit

IDLE_TIMEOUT = 45.0
MAX_IDLE_PER_HOST = 8
MAX_IDLE_TOTAL = 32
_GZIP_CHUNK = 16384


def _header_get(headers, name):
    target = name.lower()
    for key, value in headers.items():
        if key.lower() == target:
            return value
    return None


def _socket_is_stale(conn):
    sock = getattr(conn, "sock", None)
    if sock is None:
        return True
    try:
        readable, _, errored = select.select([sock], [], [sock], 0.0)
        return bool(readable or errored)
    except (OSError, ValueError):
        return True


def _strip_gzip_headers(raw_headers):
    copied = email.message.Message()
    for key, value in raw_headers.items():
        lower = key.lower()
        if lower in ("content-encoding", "content-length"):
            continue
        copied.add_header(key, value)
    return copied


def _is_gzip_encoded(headers):
    encoding = headers.get("Content-Encoding", "")
    tokens = [part.strip().lower() for part in encoding.split(",") if part.strip()]
    return tokens == ["gzip"] or tokens == ["x-gzip"]


class ConnectionPool:
    """Thread-safe LIFO pool of idle HTTP(S) keep-alive connections."""

    def __init__(self, *, idle_timeout=IDLE_TIMEOUT, max_per_host=MAX_IDLE_PER_HOST, max_total=MAX_IDLE_TOTAL):
        self.idle_timeout = idle_timeout
        self.max_per_host = max_per_host
        self.max_total = max_total
        self._lock = threading.Lock()
        self._idle = {}  # key -> deque[(last_used, conn)]
        self._total = 0

    def acquire(self, key):
        now = time.monotonic()
        stale = []
        chosen = None
        with self._lock:
            bucket = self._idle.get(key)
            while bucket:
                last_used, conn = bucket.pop()
                self._total -= 1
                if now - last_used > self.idle_timeout or _socket_is_stale(conn):
                    stale.append(conn)
                    continue
                chosen = conn
                break
            if bucket is not None and not bucket:
                self._idle.pop(key, None)
        for conn in stale:
            _close_quietly(conn)
        return chosen

    def release(self, key, conn):
        if conn is None or getattr(conn, "sock", None) is None:
            _close_quietly(conn)
            return
        if self.max_per_host <= 0 or self.max_total <= 0:
            _close_quietly(conn)
            return
        if _socket_is_stale(conn):
            _close_quietly(conn)
            return
        evicted = []
        now = time.monotonic()
        with self._lock:
            bucket = self._idle.get(key)
            while bucket and now - bucket[0][0] > self.idle_timeout:
                _, old = bucket.popleft()
                self._total -= 1
                evicted.append(old)
            if bucket and len(bucket) >= self.max_per_host:
                _, old = bucket.popleft()
                self._total -= 1
                evicted.append(old)
            if bucket is not None and not bucket:
                self._idle.pop(key, None)
            while self._total >= self.max_total:
                oldest_key = min(self._idle, key=lambda k: self._idle[k][0][0])
                oldest_bucket = self._idle[oldest_key]
                _, old = oldest_bucket.popleft()
                self._total -= 1
                evicted.append(old)
                if not oldest_bucket:
                    self._idle.pop(oldest_key, None)
            bucket = self._idle.setdefault(key, deque())
            bucket.append((now, conn))
            self._total += 1
        for old in evicted:
            _close_quietly(old)

    def close_all(self):
        conns = []
        with self._lock:
            for bucket in self._idle.values():
                for _, conn in bucket:
                    conns.append(conn)
            self._idle.clear()
            self._total = 0
        for conn in conns:
            _close_quietly(conn)


def _close_quietly(conn):
    if conn is None:
        return
    try:
        conn.close()
    except OSError:
        pass


_DEFAULT_POOL = ConnectionPool()
atexit.register(_DEFAULT_POOL.close_all)


def close_idle_connections():
    """Close all idle connections in the default transport pool."""
    _DEFAULT_POOL.close_all()


class _PooledRawStream(io.RawIOBase):
    """Streaming reader over an HTTPResponse that transparently gunzips and returns healthy connections."""

    def __init__(self, response, conn, pool, key, *, gunzip):
        self._response = response
        self._conn = conn
        self._pool = pool
        self._key = key
        self._gunzip = gunzip
        self._decompressor = zlib.decompressobj(16 + zlib.MAX_WBITS) if gunzip else None
        self._buf = bytearray()
        self._eof = False
        self._released = False

    def readable(self):
        return True

    def _finish_connection(self, *, completed):
        if self._released:
            return
        self._released = True
        response = self._response
        conn = self._conn
        if completed and response.version >= 11 and not response.will_close and response.isclosed():
            self._pool.release(self._key, conn)
        else:
            try:
                response.close()
            except OSError:
                pass
            _close_quietly(conn)

    def readinto(self, target):
        if self.closed:
            raise ValueError("I/O operation on closed file")
        view = memoryview(target).cast("B")
        want = len(view)
        if want == 0:
            return 0
        if not self._gunzip:
            if self._eof:
                return 0
            chunk = self._response.read(want)
            if not chunk:
                self._eof = True
                self._finish_connection(completed=True)
                return 0
            view[:len(chunk)] = chunk
            if self._response.isclosed():
                self._eof = True
                self._finish_connection(completed=True)
            return len(chunk)
        while not self._buf and not self._eof:
            raw = self._response.read(_GZIP_CHUNK)
            if not raw:
                self._eof = True
                if not self._decompressor.eof:
                    self._finish_connection(completed=False)
                    raise http.client.IncompleteRead(bytes(self._buf))
                tail = self._decompressor.flush()
                if tail:
                    self._buf.extend(tail)
                self._finish_connection(completed=True)
                break
            try:
                decoded = self._decompressor.decompress(raw)
            except zlib.error as exc:
                self._finish_connection(completed=False)
                raise OSError(f"invalid gzip response: {exc}") from exc
            if decoded:
                self._buf.extend(decoded)
            if self._response.isclosed():
                self._eof = True
                if not self._decompressor.eof:
                    self._finish_connection(completed=False)
                    raise http.client.IncompleteRead(bytes(self._buf))
                tail = self._decompressor.flush()
                if tail:
                    self._buf.extend(tail)
                self._finish_connection(completed=True)
                break
        if not self._buf:
            return 0
        count = min(want, len(self._buf))
        view[:count] = self._buf[:count]
        del self._buf[:count]
        return count

    def close(self):
        if not self.closed:
            try:
                completed = self._eof and self._response.isclosed()
                self._finish_connection(completed=completed)
            finally:
                super().close()


class _KeepAliveResponse:
    """urllib-compatible HTTP response wrapper backed by _PooledRawStream."""

    def __init__(self, response, conn, pool, key, url):
        gunzip = _is_gzip_encoded(response.headers)
        self._raw = _PooledRawStream(response, conn, pool, key, gunzip=gunzip)
        self._reader = io.BufferedReader(self._raw)
        self.headers = _strip_gzip_headers(response.headers) if gunzip else response.headers
        self.status = response.status
        self.code = response.status
        self.reason = response.reason
        self.msg = response.reason
        self.url = url
        self.version = response.version
        if response.isclosed():
            # Responses with no body (e.g. 204/304/HEAD) are already complete on arrival.
            self._raw._eof = True
            self._raw._finish_connection(completed=True)

    def info(self):
        return self.headers

    def geturl(self):
        return self.url

    def getcode(self):
        return self.code

    def read(self, amt=None):
        return self._reader.read(amt)

    def read1(self, amt=-1):
        return self._reader.read1(amt)

    def readline(self, limit=-1):
        return self._reader.readline(limit)

    def readlines(self, hint=-1):
        return self._reader.readlines(hint)

    @property
    def closed(self):
        return self._reader.closed

    def flush(self):
        self._reader.flush()

    def readable(self):
        return True

    def writable(self):
        return False

    def seekable(self):
        return False

    def __iter__(self):
        return iter(self._reader)

    def close(self):
        self._reader.close()

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        self.close()


class _KeepAliveMixin:
    _pool = _DEFAULT_POOL
    _scheme = "http"

    def do_open(self, http_class, req, **http_conn_args):
        if req.has_proxy():
            if not req.has_header("Accept-encoding"):
                req.add_unredirected_header("Accept-Encoding", "gzip")
            return super().do_open(http_class, req, **http_conn_args)
        host = req.host
        if not host:
            raise URLError("no host given")
        headers = dict(req.unredirected_hdrs)
        headers.update(req.headers)
        if _header_get(headers, "Connection") is None:
            headers["Connection"] = "keep-alive"
        if _header_get(headers, "Accept-Encoding") is None:
            headers["Accept-Encoding"] = "gzip"
        headers = {name.title(): val for name, val in headers.items()}
        if req._tunnel_host:
            return super().do_open(http_class, req, **http_conn_args)

        context = http_conn_args.get("context")
        pool_key = (self._scheme, host, id(context) if context is not None else 0)
        body = req.data
        retryable_body = body is None or isinstance(body, (bytes, bytearray, memoryview))
        timeout = req.timeout if req.timeout is not socket._GLOBAL_DEFAULT_TIMEOUT else socket.getdefaulttimeout()
        method = req.get_method()
        selector = req.selector

        for attempt in range(2):
            conn = self._pool.acquire(pool_key)
            reused = conn is not None
            if conn is None:
                conn = http_class(host, timeout=timeout, **http_conn_args)
            else:
                conn.timeout = timeout
                if conn.sock is not None:
                    conn.sock.settimeout(timeout)
            try:
                conn.request(method, selector, body, headers, encode_chunked=req.has_header("Transfer-encoding"))
                response = conn.getresponse()
            except (http.client.RemoteDisconnected, http.client.BadStatusLine, BrokenPipeError, ConnectionResetError) as exc:
                _close_quietly(conn)
                if reused and retryable_body and attempt == 0:
                    continue
                if isinstance(exc, OSError):
                    raise URLError(exc) from exc
                raise
            except OSError as exc:
                _close_quietly(conn)
                raise URLError(exc) from exc
            except Exception:
                _close_quietly(conn)
                raise
            return _KeepAliveResponse(response, conn, self._pool, pool_key, req.get_full_url())


class KeepAliveHTTPHandler(_KeepAliveMixin, urllib.request.HTTPHandler):
    _scheme = "http"

    def __init__(self, pool=None, debuglevel=0):
        super().__init__(debuglevel=debuglevel)
        if pool is not None:
            self._pool = pool


class KeepAliveHTTPSHandler(_KeepAliveMixin, urllib.request.HTTPSHandler):
    _scheme = "https"

    def __init__(self, pool=None, debuglevel=0, context=None):
        super().__init__(debuglevel=debuglevel, context=context)
        if pool is not None:
            self._pool = pool


class _ProxyGzipResponse:
    """Fallback gzip decoder for responses routed through an explicit HTTP proxy."""

    def __init__(self, response):
        self._response = response
        self._decompressor = zlib.decompressobj(16 + zlib.MAX_WBITS)
        self._buf = bytearray()
        self._eof = False
        self.headers = _strip_gzip_headers(response.headers)
        self.status = getattr(response, "status", getattr(response, "code", None))
        self.code = self.status
        self.reason = getattr(response, "reason", getattr(response, "msg", ""))
        self.msg = self.reason
        self.url = response.geturl()

    def info(self):
        return self.headers

    def geturl(self):
        return self.url

    def getcode(self):
        return self.code

    def read(self, amt=None):
        if amt is None or amt < 0:
            chunks = [bytes(self._buf)]
            self._buf.clear()
            while not self._eof:
                raw = self._response.read(_GZIP_CHUNK)
                if not raw:
                    self._eof = True
                    chunks.append(self._decompressor.flush())
                    break
                chunks.append(self._decompressor.decompress(raw))
            return b"".join(chunks)
        while len(self._buf) < amt and not self._eof:
            raw = self._response.read(_GZIP_CHUNK)
            if not raw:
                self._eof = True
                self._buf.extend(self._decompressor.flush())
                break
            self._buf.extend(self._decompressor.decompress(raw))
        out = bytes(self._buf[:amt])
        del self._buf[:amt]
        return out

    @property
    def closed(self):
        return getattr(self._response, "closed", False)

    def close(self):
        self._response.close()

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        self.close()


class _ProxyGzipHandler(urllib.request.BaseHandler):
    handler_order = 900  # Run before HTTPErrorProcessor (1000) so error bodies are decoded too.

    def http_response(self, request, response):
        if not isinstance(response, _KeepAliveResponse) and _is_gzip_encoded(response.headers):
            return _ProxyGzipResponse(response)
        return response

    https_response = http_response


def build_opener(*handlers, pool=None):
    """Drop-in replacement for urllib.request.build_opener with Keep-Alive and gzip support."""
    active_pool = _DEFAULT_POOL if pool is None else pool
    return urllib.request.build_opener(
        KeepAliveHTTPHandler(pool=active_pool),
        KeepAliveHTTPSHandler(pool=active_pool),
        _ProxyGzipHandler(),
        *handlers,
    )


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def http_error_detail(exc):
    """Extract a server-provided JSON error message from an HTTPError and close the stream."""
    try:
        payload = json.load(exc)
    except (ValueError, OSError, TypeError):
        payload = None
    finally:
        exc.close()
    if isinstance(payload, dict):
        for key in ("error", "message", "detail"):
            val = payload.get(key)
            if isinstance(val, str) and val.strip():
                return val.strip()
    return None


def request_json(url, token, path, data=None, *, opener_factory=build_opener, timeout=30):
    if urlsplit(url).scheme not in {"http", "https"}:
        raise ValueError("expected an HTTP(S) server URL")
    headers = {"Authorization": "Bearer " + token} if token else {}
    body = None
    if data is not None:
        headers["Content-Type"] = "application/json"
        body = json.dumps(data).encode("utf-8")
    request = urllib.request.Request(url.rstrip("/") + path, data=body, headers=headers)
    with opener_factory(NoRedirect).open(request, timeout=timeout) as response:
        try:
            return json.load(response)
        except (UnicodeDecodeError, ValueError) as exc:
            status = getattr(response, "status", getattr(response, "code", "unknown"))
            raise ValueError(f"invalid JSON response from {path} (HTTP {status})") from exc
