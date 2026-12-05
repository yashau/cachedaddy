#!/usr/bin/env python3
"""A forwarding upstream for the end-to-end tests that can be told to throttle or slow down.

    throttle-proxy.py <port> <prefix>=<upstream> [<prefix>=<upstream>...]

Forwards each GET and HEAD whose path starts with a prefix to that upstream (the rest of the path
and the query appended), following redirects, and passes the answer back: status, the fields a
registry client needs, and the body as it streams. A prefix of `/` forwards everything.

Control, on the same port (never forwarded):
    /_throttle?status=429&retry_after=30&seconds=60
        answers every forwarded request with that status (and `Retry-After`, unless it is `-`)
        for that many seconds, without asking the upstream
    /_slow?seconds=8&for=60   waits that long before forwarding each request, for `for` seconds
    /_off                     neither
    /_counts                  {"forwarded": n, "throttled": n, "slowed": n} as JSON

Python's standard library only. Prints one line per request on standard error.
"""

import http.server
import json
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request

# Fields passed on to the upstream and back to the cache.
REQUEST_FIELDS = (
    "accept",
    "authorization",
    "if-none-match",
    "if-modified-since",
    "user-agent",
)
ANSWER_FIELDS = (
    "content-type",
    "content-length",
    "etag",
    "last-modified",
    "cache-control",
    "www-authenticate",
    "docker-content-digest",
    "docker-distribution-api-version",
    "location",
    "retry-after",
    "x-pypi-last-serial",
)

lock = threading.Lock()
state = {"throttle": None, "slow": None, "forwarded": 0, "throttled": 0, "slowed": 0}


opener = urllib.request.build_opener()


def one_line(text):
    """The text with CR and LF removed, so it can be sent as (part of) one field."""
    return str(text).replace("\r", "").replace("\n", "")


def until(seconds):
    return time.monotonic() + float(seconds)


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    routes = []

    def log_message(self, fmt, *args):
        sys.stderr.write("%s %s\n" % (time.strftime("%H:%M:%S"), fmt % args))

    def reply(self, status, body=b"", fields=()):
        self.send_response(status)
        for name, value in fields:
            self.send_header(one_line(name), one_line(value))
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(body)

    def control(self, path, query):
        params = dict(urllib.parse.parse_qsl(query))
        with lock:
            if path == "/_throttle":
                state["throttle"] = (
                    int(params.get("status", "429")),
                    params.get("retry_after", "30"),
                    until(params.get("seconds", "60")),
                )
            elif path == "/_slow":
                state["slow"] = (float(params.get("seconds", "8")), until(params.get("for", "60")))
            elif path == "/_off":
                state["throttle"] = None
                state["slow"] = None
            counts = {k: state[k] for k in ("forwarded", "throttled", "slowed")}
        self.reply(200, json.dumps(counts).encode() + b"\n", [("content-type", "application/json")])

    def do_HEAD(self):
        self.do_GET()

    def do_GET(self):
        path, _, query = self.path.partition("?")
        if path.startswith("/_"):
            return self.control(path, query)
        now = time.monotonic()
        with lock:
            throttle = state["throttle"]
            if throttle and throttle[2] < now:
                throttle = state["throttle"] = None
            slow = state["slow"]
            if slow and slow[1] < now:
                slow = state["slow"] = None
            if throttle:
                state["throttled"] += 1
            else:
                state["forwarded"] += 1
                if slow:
                    state["slowed"] += 1
        if throttle:
            status, retry_after, _ = throttle
            fields = [("content-type", "text/plain")]
            if retry_after != "-":
                fields.append(("retry-after", retry_after))
            return self.reply(status, b"slow down\n", fields)
        if slow:
            time.sleep(slow[0])
        for prefix, upstream in self.routes:
            if path == prefix.rstrip("/") or path.startswith(prefix.rstrip("/") + "/") or prefix == "/":
                rest = path if prefix == "/" else path[len(prefix.rstrip("/")):]
                url = upstream.rstrip("/") + rest + ("?" + query if query else "")
                break
        else:
            return self.reply(404, b"no route\n")
        request = urllib.request.Request(url, method=self.command)
        for name in REQUEST_FIELDS:
            if self.headers.get(name):
                # Credentials go to the upstream only, never to where it redirects.
                add = request.add_unredirected_header if name == "authorization" else request.add_header
                add(name, self.headers[name])
        request.add_header("accept-encoding", "identity")
        try:
            answer = opener.open(request, timeout=60)
        except urllib.error.HTTPError as error:
            answer = error
        except OSError as error:
            return self.reply(502, ("upstream failed: %s\n" % error).encode())
        with answer:
            body_length = answer.headers.get("content-length")
            self.send_response(answer.status if hasattr(answer, "status") else answer.code)
            for name in ANSWER_FIELDS:
                if name == "content-length":
                    continue
                for value in answer.headers.get_all(name) or []:
                    self.send_header(name, one_line(value))
            if body_length is not None:
                self.send_header("content-length", one_line(body_length))
            else:
                self.send_header("transfer-encoding", "chunked")
            self.end_headers()
            if self.command == "HEAD":
                return
            while True:
                chunk = answer.read(64 * 1024)
                if not chunk:
                    break
                if body_length is not None:
                    self.wfile.write(chunk)
                else:
                    self.wfile.write(b"%x\r\n%s\r\n" % (len(chunk), chunk))
            if body_length is None:
                self.wfile.write(b"0\r\n\r\n")


def main():
    port = int(sys.argv[1])
    Handler.routes = [tuple(arg.split("=", 1)) for arg in sys.argv[2:]]
    server = http.server.ThreadingHTTPServer(("0.0.0.0", port), Handler)
    server.daemon_threads = True
    server.serve_forever()


if __name__ == "__main__":
    main()
