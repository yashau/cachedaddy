#!/usr/bin/env python3
"""The origin ipv6.sh starts: plain HTTP bound to one address (argv[1], IPv6 or IPv4) and port
(argv[2]), so it is reachable over that family alone.

  /small            a short text (with an ETag)
  /big/<n>          <n> MiB of made-up bytes at about 8 MiB/s, so a second replica asks for it
                    while the first is still fetching
  /redirect/<rest>  a 302 to http://<rest>, percent-decoded (`%5B2001:db8::1%5D:80/x` is
                    `http://[2001:db8::1]:80/x`; any CR or LF in it is dropped, so it
                    cannot add fields of its own to the answer)
"""
import hashlib
import socket
import sys
import time
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

SMALL = b"hello over ipv6 from the origin\n"


def one_line(text):
    """The text with CR and LF removed, so it can be sent as (part of) one field."""
    return str(text).replace("\r", "").replace("\n", "")


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        sys.stderr.write("%s %s\n" % (self.client_address[0], fmt % args))

    def head(self, status, length, **fields):
        self.send_response(status)
        self.send_header("Content-Length", str(length))
        for name, value in fields.items():
            self.send_header(one_line(name.replace("_", "-")), one_line(value))
        self.end_headers()

    def do_HEAD(self):
        self.do_GET(body=False)

    def do_GET(self, body=True):
        if self.path == "/small":
            self.head(200, len(SMALL), Content_Type="text/plain", ETag='"small-1"')
            if body:
                self.wfile.write(SMALL)
        elif self.path.startswith("/big/"):
            mib = int(self.path.split("/")[2])
            block = hashlib.sha256(str(mib).encode()).digest() * (1 << 15)  # 1 MiB
            self.head(200, len(block) * mib, Content_Type="application/octet-stream",
                      ETag='"big-%d"' % mib)
            for _ in range(mib if body else 0):
                self.wfile.write(block)
                time.sleep(0.125)
        elif self.path.startswith("/redirect/"):
            target = "http://" + urllib.parse.unquote(self.path[len("/redirect/"):])
            self.head(302, 0, Location=target)
        else:
            self.head(404, 0)


class Server(ThreadingHTTPServer):
    daemon_threads = True


if __name__ == "__main__":
    Server.address_family = socket.AF_INET6 if ":" in sys.argv[1] else socket.AF_INET
    Server((sys.argv[1], int(sys.argv[2])), Handler).serve_forever()
