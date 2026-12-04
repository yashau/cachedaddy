#!/usr/bin/env python3
"""The small requests of npm-bigdocs.sh: packument GETs at a fixed rate (open loop: each is sent
at its time whatever the others are doing), over a pool of keep-alive connections, each timed
from its scheduled start to its last body byte. Prints one JSON object: counts, statuses and
latency percentiles in milliseconds.

The headers are a mix of what clients send: the abbreviated form (pnpm, Yarn, bun) or the full
one (npm), with gzip (npm), gzip and zstd (pnpm), or no Accept-Encoding at all.
"""

import argparse
import asyncio
import json
import random
import time

ACCEPTS = [
    ("application/vnd.npm.install-v1+json; q=1.0, application/json; q=0.8, */*", 7),
    ("application/json", 3),
]
ENCODINGS = [("gzip,deflate", 5), ("gzip, zstd", 4), (None, 1)]


def pick(rng, choices):
    return rng.choices([c for c, _ in choices], weights=[w for _, w in choices])[0]


class Conn:
    def __init__(self, reader, writer):
        self.reader, self.writer = reader, writer


async def read_response(reader):
    head = await reader.readuntil(b"\r\n\r\n")
    lines = head.decode("latin-1").split("\r\n")
    status = int(lines[0].split()[1])
    headers = {}
    for line in lines[1:]:
        if ":" in line:
            k, v = line.split(":", 1)
            headers[k.strip().lower()] = v.strip()
    size = 0
    if "content-length" in headers:
        n = int(headers["content-length"])
        await reader.readexactly(n)
        size = n
    elif headers.get("transfer-encoding", "").lower() == "chunked":
        while True:
            line = await reader.readuntil(b"\r\n")
            n = int(line.split(b";")[0], 16)
            await reader.readexactly(n + 2)
            size += n
            if n == 0:
                break
    return status, size, headers.get("connection", "").lower() == "close"


async def main():
    p = argparse.ArgumentParser()
    p.add_argument("--host", required=True, help="address to connect to")
    p.add_argument("--port", type=int, required=True)
    p.add_argument("--name", required=True, help="the cache's name (Host)")
    p.add_argument("--rate", type=float, default=300)
    p.add_argument("--duration", type=float, default=30)
    p.add_argument("--packages", type=int, default=1000, help="small-0 .. small-<n-1>")
    p.add_argument("--first", type=int, default=0, help="first package index")
    p.add_argument("--conns", type=int, default=64)
    p.add_argument("--seed", default="small")
    a = p.parse_args()
    rng = random.Random(a.seed)
    idle = asyncio.Queue()
    for _ in range(a.conns):
        idle.put_nowait(None)
    latencies, statuses, errors, sizes = [], {}, [], 0

    async def one(at, path, accept, encoding):
        nonlocal sizes
        conn = await idle.get()
        try:
            if conn is None:
                conn = Conn(*await asyncio.open_connection(a.host, a.port))
            req = f"GET {path} HTTP/1.1\r\nHost: {a.name}\r\nAccept: {accept}\r\nUser-Agent: npm-bigdocs\r\n"
            if encoding:
                req += f"Accept-Encoding: {encoding}\r\n"
            conn.writer.write((req + "\r\n").encode())
            status, size, close = await read_response(conn.reader)
            latencies.append((time.perf_counter() - at) * 1000)
            statuses[status] = statuses.get(status, 0) + 1
            sizes += size
            if close:
                conn.writer.close()
                conn = None
        except Exception as e:  # noqa: BLE001 - every failure is counted and reported
            errors.append(repr(e))
            if conn is not None:
                conn.writer.close()
            conn = None
        finally:
            idle.put_nowait(conn)

    tasks = []
    start = time.perf_counter() + 0.2
    total = int(a.rate * a.duration)
    for i in range(total):
        at = start + i / a.rate
        delay = at - time.perf_counter()
        if delay > 0:
            await asyncio.sleep(delay)
        path = f"/small-{a.first + rng.randrange(a.packages)}"
        tasks.append(
            asyncio.ensure_future(one(at, path, pick(rng, ACCEPTS), pick(rng, ENCODINGS)))
        )
    await asyncio.gather(*tasks)
    latencies.sort()

    def pct(q):
        return round(latencies[min(len(latencies) - 1, int(q * len(latencies)))], 2) if latencies else None

    print(
        json.dumps(
            {
                "sent": total,
                "done": len(latencies),
                "errors": len(errors),
                "first_errors": errors[:3],
                "statuses": statuses,
                "bytes": sizes,
                "p50_ms": pct(0.50),
                "p90_ms": pct(0.90),
                "p99_ms": pct(0.99),
                "p999_ms": pct(0.999),
                "max_ms": round(latencies[-1], 2) if latencies else None,
            }
        )
    )


asyncio.run(main())
