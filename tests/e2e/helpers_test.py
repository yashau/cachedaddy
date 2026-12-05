#!/usr/bin/env python3
"""Unit tests of the Python helper servers the e2e scripts start (auth-logger.py, ipv6-origin.py,
throttle-proxy.py), in process on 127.0.0.1 with nothing else needed: `mise run test:e2e-helpers`
(part of the gate), or `uv run --no-project python -B helpers_test.py` in this directory.

They check that a CR or LF that reaches a field the helper sends (from the target's answer, or a
redirect target or a control parameter taken from the request) cannot start a field of its own,
and that valid fields pass unchanged.
"""

import http.client
import importlib.util
import os
import socket
import tempfile
import threading
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))


def load(file, name):
    spec = importlib.util.spec_from_file_location(name, os.path.join(HERE, file))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def serve(server):
    # A short poll, so each test's shutdown() returns at once rather than after half a second.
    threading.Thread(target=server.serve_forever, args=(0.05,), daemon=True).start()
    return server.server_address[1]


def get(port, path):
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
    connection.request("GET", path)
    answer = connection.getresponse()
    answer.read()
    connection.close()
    return answer


class RawTarget:
    """A target that answers every connection with the same bytes, as they are."""

    def __init__(self, answer):
        self.answer = answer
        self.socket = socket.create_server(("127.0.0.1", 0))
        self.port = self.socket.getsockname()[1]
        threading.Thread(target=self.run, daemon=True).start()

    def run(self):
        while True:
            connection, _ = self.socket.accept()
            with connection:
                data = b""
                while b"\r\n\r\n" not in data:
                    data += connection.recv(4096)
                connection.sendall(self.answer)


class AuthLogger(unittest.TestCase):
    def proxy(self, answer):
        logger = load("auth-logger.py", "auth_logger")
        target = RawTarget(answer)
        log = tempfile.NamedTemporaryFile(delete=False)
        log.close()
        self.addCleanup(os.unlink, log.name)
        logger.TARGET, logger.LOG = target.port, log.name
        server = logger.Server(("127.0.0.1", 0), logger.Proxy)
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        return get(serve(server), "/x")

    def test_valid_fields_pass_unchanged(self):
        answer = self.proxy(b'HTTP/1.1 200 OK\r\nETag: "a b"\r\nX-Two: 1, 2\r\n'
                            b"Content-Length: 2\r\n\r\nok")
        self.assertEqual(answer.status, 200)
        self.assertEqual(answer.getheader("etag"), '"a b"')
        self.assertEqual(answer.getheader("x-two"), "1, 2")

    def test_folded_field_does_not_split_the_answer(self):
        # An obsolete folded field: the target's line break is in the value the proxy reads.
        answer = self.proxy(b"HTTP/1.1 200 OK\r\nX-Folded: a\r\n\tSet-Cookie: x=1\r\n"
                            b"Content-Length: 2\r\n\r\nok")
        self.assertEqual(answer.status, 200)
        self.assertIsNone(answer.getheader("set-cookie"))
        self.assertEqual(answer.getheader("x-folded"), "a\tSet-Cookie: x=1")


class ThrottleProxy(unittest.TestCase):
    def proxy(self, answer):
        proxy = load("throttle-proxy.py", "throttle_proxy")
        proxy.Handler.log_message = lambda *args: None
        target = RawTarget(answer)
        proxy.Handler.routes = [("/", "http://127.0.0.1:%d" % target.port)]
        server = proxy.http.server.ThreadingHTTPServer(("127.0.0.1", 0), proxy.Handler)
        server.daemon_threads = True
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        return serve(server)

    def test_valid_fields_pass_unchanged(self):
        port = self.proxy(b'HTTP/1.1 200 OK\r\nETag: "a b"\r\nCache-Control: max-age=1, public\r\n'
                          b"Content-Length: 2\r\n\r\nok")
        answer = get(port, "/x")
        self.assertEqual(answer.status, 200)
        self.assertEqual(answer.getheader("etag"), '"a b"')
        self.assertEqual(answer.getheader("cache-control"), "max-age=1, public")

    def test_folded_field_does_not_split_the_answer(self):
        # An obsolete folded field: the upstream's line break is in the value the proxy reads.
        port = self.proxy(b"HTTP/1.1 200 OK\r\nETag: a\r\n\tSet-Cookie: x=1\r\n"
                          b"Content-Length: 2\r\n\r\nok")
        answer = get(port, "/x")
        self.assertEqual(answer.status, 200)
        self.assertIsNone(answer.getheader("set-cookie"))
        self.assertEqual(answer.getheader("etag"), "a\tSet-Cookie: x=1")

    def test_throttle_parameter_cannot_add_fields(self):
        port = self.proxy(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
        get(port, "/_throttle?status=429&retry_after=1%0d%0aSet-Cookie:%20x=1&seconds=60")
        answer = get(port, "/x")
        self.assertEqual(answer.status, 429)
        self.assertIsNone(answer.getheader("set-cookie"))
        self.assertEqual(answer.getheader("retry-after"), "1Set-Cookie: x=1")


class Ipv6Origin(unittest.TestCase):
    def setUp(self):
        origin = load("ipv6-origin.py", "ipv6_origin")
        origin.Handler.log_message = lambda *args: None
        server = origin.Server(("127.0.0.1", 0), origin.Handler)
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        self.port = serve(server)

    def test_valid_redirect_and_fields_unchanged(self):
        answer = get(self.port, "/redirect/%5B2001:db8::1%5D:80/x")
        self.assertEqual(answer.status, 302)
        self.assertEqual(answer.getheader("location"), "http://[2001:db8::1]:80/x")
        answer = get(self.port, "/small")
        self.assertEqual(answer.status, 200)
        self.assertEqual(answer.getheader("etag"), '"small-1"')

    def test_redirect_target_cannot_add_fields(self):
        answer = get(self.port, "/redirect/example.org/%0d%0aSet-Cookie:%20x=1")
        self.assertEqual(answer.status, 302)
        self.assertIsNone(answer.getheader("set-cookie"))
        self.assertEqual(answer.getheader("location"), "http://example.org/Set-Cookie: x=1")


if __name__ == "__main__":
    unittest.main()
