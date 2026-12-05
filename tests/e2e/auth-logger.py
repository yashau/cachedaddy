#!/usr/bin/env python3
"""A logging reverse proxy for auth.sh: listens on LISTEN, forwards every request unchanged
(method, path, fields, body) to TARGET over plain HTTP and streams the answer back, and writes
one JSON line per request to LOG: the method, the path and the request's fields. It sits between
the caches that need credentials and the anonymous caches behind them, so the test sees exactly
what a cache sends upstream.

Usage: auth-logger.py LISTEN_PORT TARGET_PORT LOG

A field from the target is passed on with any CR or LF taken out of its name and value, so a
line break (an obsolete folded field, say) never starts a field of its own in the answer.
"""

import http.client
import http.server
import json
import socketserver
import sys
import threading

TARGET, LOG = None, None  # set from the arguments in main()
HOP = {"connection", "keep-alive", "transfer-encoding", "te", "trailer", "upgrade"}
lock = threading.Lock()


def one_line(text):
    """The text with CR and LF removed, so it can be sent as (part of) one field."""
    return str(text).replace("\r", "").replace("\n", "")


class Proxy(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def forward(self):
        length = int(self.headers.get("content-length") or 0)
        body = self.rfile.read(length) if length else None
        with lock, open(LOG, "a") as log:
            log.write(json.dumps({
                "method": self.command,
                "path": self.path,
                "headers": [[k.lower(), v] for k, v in self.headers.items()],
            }) + "\n")
        upstream = http.client.HTTPConnection("127.0.0.1", TARGET, timeout=600)
        fields = {k: v for k, v in self.headers.items() if k.lower() not in HOP}
        upstream.request(self.command, self.path, body=body, headers=fields)
        answer = upstream.getresponse()
        bodiless = self.command == "HEAD" or answer.status in (204, 304)
        self.send_response_only(answer.status, answer.reason)
        for name, value in answer.getheaders():
            if name.lower() not in HOP and (bodiless or name.lower() != "content-length"):
                self.send_header(one_line(name), one_line(value))
        if not bodiless:
            self.send_header("transfer-encoding", "chunked")
        self.end_headers()
        if not bodiless:
            while chunk := answer.read(1 << 16):
                self.wfile.write(b"%x\r\n%s\r\n" % (len(chunk), chunk))
            self.wfile.write(b"0\r\n\r\n")
        upstream.close()

    do_GET = do_HEAD = do_POST = do_PUT = forward


class Server(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True


def main():
    global TARGET, LOG
    listen, TARGET, LOG = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3]
    Server(("127.0.0.1", listen), Proxy).serve_forever()


if __name__ == "__main__":
    main()
