#!/usr/bin/env python3
"""A fake upstream for the end-to-end tests that reports a rate limit in its answers' fields.

    ratelimit-upstream.py <port> [<address>]   (default 127.0.0.1)

Every GET or HEAD of `/<tag>/<family>/<remaining>/<reset>/<anything>` is answered with a small
body and the rate-limit fields of one family, saying `<remaining>` requests are left and the
limit resets in `<reset>` seconds:

    gh      X-RateLimit-Limit: 60, X-RateLimit-Remaining, X-RateLimit-Reset (seconds since the
            epoch), as GitHub's REST API sends them
    gitlab  RateLimit-Limit: 60, RateLimit-Remaining, RateLimit-Reset (seconds since the epoch)
    docker  RateLimit-Limit: 100;w=21600 and RateLimit-Remaining: <remaining>;w=21600, no reset
    ietf    RateLimit: "default";r=<remaining>;t=<reset> and
            RateLimit-Policy: "default";q=100;w=60, the IETF draft's structured fields
    plain   none

`?status=<code>` answers with that status instead of 200; `?retry_after=<s>` adds `Retry-After`.

Control (never counted):
    /_counts  {"<path without query>": n, ...} as JSON
    /_seen    the last request's fields, as JSON
    /_reset   forgets the counts

Python's standard library only. Prints one line per request on standard error.
"""

import http.server
import json
import sys
import threading
import time
import urllib.parse

LOCK = threading.Lock()
COUNTS = {}
SEEN = {}


def fields(family, remaining, reset):
    if family == "gh":
        return [
            ("X-RateLimit-Limit", "60"),
            ("X-RateLimit-Remaining", remaining),
            ("X-RateLimit-Reset", str(int(time.time()) + int(reset))),
            ("X-RateLimit-Resource", "core"),
        ]
    if family == "gitlab":
        return [
            ("RateLimit-Limit", "60"),
            ("RateLimit-Remaining", remaining),
            ("RateLimit-Reset", str(int(time.time()) + int(reset))),
        ]
    if family == "docker":
        return [
            ("RateLimit-Limit", "100;w=21600"),
            ("RateLimit-Remaining", f"{remaining};w=21600"),
        ]
    if family == "ietf":
        return [
            ("RateLimit", f'"default";r={remaining};t={reset}'),
            ("RateLimit-Policy", '"default";q=100;w=60'),
        ]
    return []


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def send(self, status, headers, body):
        self.send_response(status)
        for name, value in headers:
            self.send_header(name, value)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(body)

    def do_GET(self):
        url = urllib.parse.urlsplit(self.path)
        query = dict(urllib.parse.parse_qsl(url.query))
        if url.path == "/_counts":
            with LOCK:
                body = json.dumps(COUNTS, sort_keys=True).encode()
            return self.send(200, [("Content-Type", "application/json")], body)
        if url.path == "/_seen":
            with LOCK:
                body = json.dumps(SEEN, sort_keys=True).encode()
            return self.send(200, [("Content-Type", "application/json")], body)
        if url.path == "/_reset":
            with LOCK:
                COUNTS.clear()
            return self.send(200, [], b"reset\n")
        parts = url.path.strip("/").split("/")
        if len(parts) < 5:
            return self.send(404, [], b"not found\n")
        _, family, remaining, reset = parts[:4]
        with LOCK:
            COUNTS[url.path] = COUNTS.get(url.path, 0) + 1
            SEEN.clear()
            SEEN.update({k.lower(): v for k, v in self.headers.items()})
        headers = [("Content-Type", "text/plain"), ("Cache-Control", "max-age=0")]
        headers += fields(family, remaining, reset)
        if "retry_after" in query:
            headers.append(("Retry-After", query["retry_after"]))
        status = int(query.get("status", "200"))
        self.send(status, headers, f"{status} {url.path}\n".encode())

    do_HEAD = do_GET

    def log_message(self, fmt, *args):
        sys.stderr.write("%s %s\n" % (time.strftime("%H:%M:%S"), fmt % args))


def main():
    port = int(sys.argv[1])
    address = sys.argv[2] if len(sys.argv) > 2 else "127.0.0.1"
    server = http.server.ThreadingHTTPServer((address, port), Handler)
    server.serve_forever()


if __name__ == "__main__":
    main()
