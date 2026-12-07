#!/usr/bin/env python3
"""The origin replicas-hosts.sh starts: files from a directory, counted, some trickled.

    replicas-origin.py <address> <port> <directory> <rate>

A GET or HEAD of any path answers the file in <directory> named by the path's last segment
(`/a/b/x.bin` is `<directory>/x.bin`), with its Content-Length and no validators or
Accept-Ranges, so a cache fetches it whole, once per fetch. Segments before the name change how:

    slow       the body trickles at <rate> bytes a second
    baddigest  the answer names a SHA-256 the body does not have (X-Checksum-Sha256, a Maven
               repository's field)

A name that is not a file in <directory> (or that tries to leave it) is a 404.

Control (never counted):
    /_counts  {"<path without query>": n, ...} as JSON, every GET and HEAD of a file
    /_reset   forgets the counts

Python's standard library only. Prints one line per request on standard error.
"""

import http.server
import json
import os
import sys
import threading
import time

LOCK = threading.Lock()
COUNTS = {}
WRONG_SHA256 = "00" * 32


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    root = "."
    rate = 25_000_000

    def log_message(self, fmt, *args):
        sys.stderr.write("%s %s\n" % (self.client_address[0], fmt % args))

    def control(self, path):
        if path == "/_counts":
            with LOCK:
                body = json.dumps(COUNTS, sort_keys=True).encode()
        elif path == "/_reset":
            with LOCK:
                COUNTS.clear()
            body = b"{}"
        else:
            return False
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
        return True

    def answer(self, with_body):
        path = self.path.split("?", 1)[0]
        if self.control(path):
            return
        segments = [s for s in path.split("/") if s]
        name = segments[-1] if segments else ""
        # Only a file directly in the root: its real path must be inside it.
        file = os.path.realpath(os.path.join(self.root, name))
        if (
            not name
            or name.startswith(".")
            or not file.startswith(self.root + os.sep)
            or not os.path.isfile(file)
        ):
            self.send_response(404)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        with LOCK:
            COUNTS[path] = COUNTS.get(path, 0) + 1
        size = os.path.getsize(file)
        self.send_response(200)
        self.send_header("Content-Length", str(size))
        self.send_header("Content-Type", "application/octet-stream")
        if "baddigest" in segments[:-1]:
            self.send_header("X-Checksum-Sha256", WRONG_SHA256)
        self.end_headers()
        if not with_body:
            return
        slow = "slow" in segments[:-1]
        with open(file, "rb") as f:
            start, sent = time.monotonic(), 0
            while chunk := f.read(1 << 18):
                self.wfile.write(chunk)
                sent += len(chunk)
                if slow:
                    ahead = sent / self.rate - (time.monotonic() - start)
                    if ahead > 0:
                        time.sleep(ahead)

    def do_GET(self):
        self.answer(True)

    def do_HEAD(self):
        self.answer(False)


class Server(http.server.ThreadingHTTPServer):
    daemon_threads = True
    request_queue_size = 512


def main():
    address, port, root, rate = sys.argv[1], int(sys.argv[2]), sys.argv[3], int(sys.argv[4])
    Handler.root, Handler.rate = os.path.realpath(root), rate
    Server((address, port), Handler).serve_forever()


if __name__ == "__main__":
    main()
