#!/usr/bin/env python3
"""A proxy in front of a replica's internal listener (plain HTTP/1.1), for replicas-hosts.sh:
the holder advertises the proxy, so other replicas stream through it.

    peer-proxy.py <listen port> <target host> <target port> <rate> <flip>

Requests pass through as they are. Each answer's head passes through as it is; its body (chunked,
or of a Content-Length) is forwarded at most <rate> bytes a second (0: as fast as it comes), and
when <flip> is 0 or more the byte at that offset of the body's data (counted across chunks, the
framing left alone) is inverted, so the other replica receives a body that differs from the one
the holder sent in one byte, with the framing intact. <flip> -1 changes nothing.

Listens on every address. Python's standard library only. Prints one line per answer on standard
error: its status line, the body's length and whether a byte was flipped.
"""

import socket
import sys
import threading
import time


class Pacer:
    """Holds a stream to `rate` bytes a second (0: no limit)."""

    def __init__(self, rate):
        self.rate, self.start, self.sent = rate, time.monotonic(), 0

    def __call__(self, n):
        self.sent += n
        if self.rate > 0:
            ahead = self.sent / self.rate - (time.monotonic() - self.start)
            if ahead > 0:
                time.sleep(ahead)


class Reader:
    """Buffered reads from a socket: lines and exact counts."""

    def __init__(self, sock):
        self.sock, self.buf = sock, b""

    def fill(self):
        data = self.sock.recv(1 << 16)
        if not data:
            raise EOFError
        self.buf += data

    def line(self):
        while b"\r\n" not in self.buf:
            self.fill()
        line, self.buf = self.buf.split(b"\r\n", 1)
        return line + b"\r\n"

    def some(self, limit):
        if not self.buf:
            self.fill()
        data, self.buf = self.buf[:limit], self.buf[limit:]
        return data


def relay_answers(upstream, client, rate, flip):
    reader = Reader(upstream)
    while True:
        try:
            status = reader.line()
        except EOFError:
            return
        head, length, chunked = [status], None, False
        while True:
            line = reader.line()
            head.append(line)
            if line == b"\r\n":
                break
            name, _, value = line.decode("latin-1").partition(":")
            if name.strip().lower() == "content-length":
                length = int(value.strip())
            elif name.strip().lower() == "transfer-encoding" and "chunked" in value.lower():
                chunked = True
        client.sendall(b"".join(head))
        pace, offset, flipped = Pacer(rate), 0, False

        def body(n):
            nonlocal offset, flipped
            while n > 0:
                data = bytearray(reader.some(min(n, 1 << 16)))
                if 0 <= flip - offset < len(data):
                    data[flip - offset] ^= 0xFF
                    flipped = True
                offset += len(data)
                n -= len(data)
                client.sendall(data)
                pace(len(data))

        if chunked:
            while True:
                size_line = reader.line()
                client.sendall(size_line)
                size = int(size_line.split(b";")[0].strip(), 16)
                if size == 0:
                    while True:  # trailer fields, then the empty line
                        line = reader.line()
                        client.sendall(line)
                        if line == b"\r\n":
                            break
                    break
                body(size)
                crlf = reader.line()
                client.sendall(crlf)
        elif length is not None:
            body(length)
        else:
            try:
                while True:
                    body(1 << 16)
            except EOFError:
                pass
        sys.stderr.write("%s body %d bytes, flipped %s\n" % (status.decode("latin-1").strip(), offset, flipped))


def pipe(src, dst):
    try:
        while data := src.recv(1 << 16):
            dst.sendall(data)
    except OSError:
        pass
    finally:
        try:
            dst.shutdown(socket.SHUT_WR)
        except OSError:
            pass


def handle(client, target, rate, flip):
    try:
        upstream = socket.create_connection(target, timeout=30)
    except OSError:
        client.close()
        return
    upstream.settimeout(None)
    threading.Thread(target=pipe, args=(client, upstream), daemon=True).start()
    try:
        relay_answers(upstream, client, rate, flip)
    except (OSError, EOFError, ValueError):
        pass
    finally:
        for s in (client, upstream):
            try:
                s.close()
            except OSError:
                pass


def serve(listener, target, rate, flip):
    while True:
        client, _ = listener.accept()
        threading.Thread(target=handle, args=(client, target, rate, flip), daemon=True).start()


def main():
    port, host, target_port, rate, flip = (int(sys.argv[1]), sys.argv[2], int(sys.argv[3]),
                                           int(sys.argv[4]), int(sys.argv[5]))
    listener = socket.create_server(("", port), family=socket.AF_INET6, dualstack_ipv6=True) \
        if socket.has_dualstack_ipv6() else socket.create_server(("0.0.0.0", port))
    serve(listener, (host, target_port), rate, flip)


if __name__ == "__main__":
    main()
