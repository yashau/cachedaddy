"""The churn origin: serves /files/<stem>-<MiB>[-c].bin, made on the fly (content.py), with a
Content-Length, or chunked for names ending in -c. Usage: origin.py <port>."""

import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import content


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def do_GET(self):
        name = self.path.rsplit("/", 1)[-1]
        if not self.path.startswith("/files/") or not name.endswith(".bin"):
            self.send_error(404)
            return
        try:
            size, chunked = content.size_of(name)
        except ValueError:
            self.send_error(404)
            return
        self.send_response(200)
        self.send_header("Content-Type", "application/octet-stream")
        if chunked:
            self.send_header("Transfer-Encoding", "chunked")
        else:
            self.send_header("Content-Length", str(size))
        self.end_headers()
        try:
            for i in range(size // content.MIB):
                data = content.block(name, i)
                if chunked:
                    self.wfile.write(b"%x\r\n" % len(data) + data + b"\r\n")
                else:
                    self.wfile.write(data)
            if chunked:
                self.wfile.write(b"0\r\n\r\n")
        except (BrokenPipeError, ConnectionResetError):
            self.close_connection = True


ThreadingHTTPServer.daemon_threads = True
ThreadingHTTPServer(("0.0.0.0", int(sys.argv[1])), Handler).serve_forever()
