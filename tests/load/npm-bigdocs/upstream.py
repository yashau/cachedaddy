#!/usr/bin/env python3
"""A made-up npm registry for npm-bigdocs.sh: synthetic packuments, a few very large ones and
many small ones, with an upstream's latency.

Every document is generated at start-up from a fixed seed, so two runs serve the same bytes:
  big-<i>    full packuments of BIG_SIZES megabytes (thousands of versions each), and their
             abbreviated forms (Accept: application/vnd.npm.install-v1+json)
  small-<i>  packuments of a few to a few dozen versions (1 to 60 KB)
Each answer carries an ETag (If-None-Match gets 304) and is gzipped for a client that accepts
gzip, as the public registry does. With --churn, each big packument alternates between two
versions of itself (the second one version longer) every that many seconds, so revalidations
bring new documents. GET /-/upstream-stats answers how many requests each kind got.
"""

import argparse
import base64
import gzip
import hashlib
import json
import random
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ABBREVIATED = "application/vnd.npm.install-v1+json"
WORDS = (
    "alpha beta gamma delta core util parse build plugin loader stream cache fetch http json "
    "config types runtime server client router compile bundle test lint format watch"
).split()


def integrity(rng):
    raw = rng.getrandbits(512).to_bytes(64, "big")
    return "sha512-" + base64.b64encode(raw).decode()


def version_doc(rng, name, version, base):
    deps = {f"{rng.choice(WORDS)}-{rng.choice(WORDS)}-{rng.randrange(500)}": f"^{rng.randrange(1, 9)}.{rng.randrange(20)}.0" for _ in range(rng.randrange(5, 20))}
    dev = {f"@{rng.choice(WORDS)}/{rng.choice(WORDS)}-{rng.randrange(500)}": f"~{rng.randrange(1, 9)}.{rng.randrange(20)}.{rng.randrange(9)}" for _ in range(rng.randrange(15, 45))}
    return {
        "name": name,
        "version": version,
        "description": " ".join(rng.choice(WORDS) for _ in range(rng.randrange(6, 20))),
        "license": "MIT",
        "main": "dist/index.js",
        "types": "dist/index.d.ts",
        "bin": {name: "bin/cli.js"},
        "engines": {"node": f">={rng.randrange(14, 23)}.0.0"},
        "scripts": {"build": "tsc -p .", "test": "vitest run", "lint": "eslint ."},
        "repository": {"type": "git", "url": f"git+https://git.example.org/{name}.git"},
        "keywords": [rng.choice(WORDS) for _ in range(6)],
        "dependencies": deps,
        "devDependencies": dev,
        "peerDependencies": {"peer-" + rng.choice(WORDS): "*"},
        "optionalDependencies": {"fsevents": "~2.3.3"},
        "gitHead": "%040x" % rng.getrandbits(160),
        "_id": f"{name}@{version}",
        "_nodeVersion": "22.11.0",
        "_npmVersion": "10.9.0",
        "dist": {
            "integrity": integrity(rng),
            "shasum": "%040x" % rng.getrandbits(160),
            "tarball": f"{base}/{name}/-/{name}-{version}.tgz",
            "fileCount": rng.randrange(10, 3000),
            "unpackedSize": rng.randrange(10_000, 90_000_000),
            "signatures": [{"keyid": "SHA256:example", "sig": integrity(rng)[7:]}],
        },
        "_npmUser": {"name": "publisher", "email": "publisher@example.org"},
        "maintainers": [{"name": f"maintainer{i}", "email": f"m{i}@example.org"} for i in range(3)],
        "directories": {},
        "_hasShrinkwrap": False,
    }


ABBREVIATED_FIELDS = (
    "name version deprecated dependencies optionalDependencies devDependencies "
    "bundleDependencies peerDependencies peerDependenciesMeta bin directories dist engines "
    "_hasShrinkwrap hasInstallScript cpu os"
).split()


def packument(rng, name, versions, base, extra=0):
    full_versions = {}
    times = {"created": "2015-01-01T00:00:00.000Z"}
    for i in range(versions + extra):
        version = f"{i // 400}.{(i // 20) % 20}.{i % 20}"
        full_versions[version] = version_doc(rng, name, version, base)
        times[version] = time.strftime(
            "%Y-%m-%dT%H:%M:%S.000Z", time.gmtime(1420070400 + i * 3600 * 7)
        )
    latest = list(full_versions)[-1]
    times["modified"] = times[latest]
    full = {
        "_id": name,
        "_rev": f"{versions + extra}-{rng.getrandbits(64):016x}",
        "name": name,
        "dist-tags": {"latest": latest},
        "versions": full_versions,
        "time": times,
        "maintainers": [{"name": "maintainer0", "email": "m0@example.org"}],
        "description": "a made-up package",
        "readme": "# " + name + "\n\n" + " ".join(rng.choice(WORDS) for _ in range(2000)),
        "license": "MIT",
    }
    abbreviated = {
        "name": name,
        "modified": times["modified"],
        "dist-tags": full["dist-tags"],
        "versions": {
            v: {k: d[k] for k in ABBREVIATED_FIELDS if k in d} for v, d in full_versions.items()
        },
    }
    return full, abbreviated


class Doc:
    """One representation: its plain and gzipped bytes and its ETag."""

    def __init__(self, value):
        self.plain = json.dumps(value).encode()
        self.gzip = gzip.compress(self.plain, compresslevel=6)
        self.etag = '"' + hashlib.sha256(self.plain).hexdigest()[:24] + '"'


class Registry:
    def __init__(self, args):
        self.args = args
        base = args.base.rstrip("/")
        self.big = {}  # name -> [(full, abbreviated) per generation]
        self.small = {}
        self.counts = {"big": 0, "small": 0, "not_modified": 0, "other": 0}
        self.lock = threading.Lock()
        for i, megabytes in enumerate(args.big_sizes):
            name = f"big-{i}"
            # About 2.85 KB a version in full: sized to the target.
            versions = max(10, int(megabytes * 1_000_000 / 2_850))
            gens = []
            for extra in (0, 1):
                full, abbreviated = packument(random.Random(f"big-{i}"), name, versions, base, extra)
                gens.append((Doc(full), Doc(abbreviated)))
            self.big[name] = gens
            print(
                f"{name}: {len(gens[0][0].plain) / 1e6:.1f} MB full ({len(gens[0][0].gzip) / 1e6:.1f} gzipped), "
                f"{len(gens[0][1].plain) / 1e6:.1f} MB abbreviated, {versions} versions",
                flush=True,
            )
        for i in range(args.small):
            name = f"small-{i}"
            rng = random.Random(name)
            full, abbreviated = packument(rng, name, rng.randrange(1, 12), base)
            self.small[name] = [(Doc(full), Doc(abbreviated))]
        sizes = sorted(len(d[0][0].plain) for d in self.small.values())
        print(f"small: {len(sizes)} packuments, {sizes[0]} to {sizes[-1]} bytes full", flush=True)

    def doc(self, name, abbreviated):
        if name in self.big:
            gens = self.big[name]
            gen = 0
            if self.args.churn > 0:
                gen = int(time.time() / self.args.churn) % 2
            kind = "big"
        elif name in self.small:
            gens, gen, kind = self.small[name], 0, "small"
        else:
            return None, "other"
        return gens[gen][1 if abbreviated else 0], kind


def handler(registry):
    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *args):
            pass

        def do_HEAD(self):
            self.do_GET(body=False)

        def do_GET(self, body=True):
            if self.path == "/-/upstream-stats":
                with registry.lock:
                    data = json.dumps(registry.counts).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)
                return
            name = self.path.lstrip("/").split("?")[0]
            abbreviated = ABBREVIATED in self.headers.get("Accept", "")
            doc, kind = registry.doc(name, abbreviated)
            latency = registry.args.latency_ms / 1000.0
            time.sleep(latency * random.uniform(0.7, 1.3))
            with registry.lock:
                registry.counts[kind] += 1
            if doc is None:
                self.send_response(404)
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            if self.headers.get("If-None-Match") == doc.etag:
                with registry.lock:
                    registry.counts["not_modified"] += 1
                self.send_response(304)
                self.send_header("ETag", doc.etag)
                self.end_headers()
                return
            coded = "gzip" in self.headers.get("Accept-Encoding", "")
            data = doc.gzip if coded else doc.plain
            self.send_response(200)
            self.send_header("Content-Type", ABBREVIATED if abbreviated else "application/json")
            self.send_header("ETag", doc.etag)
            self.send_header("Cache-Control", "public, max-age=300")
            self.send_header("Vary", "accept-encoding, accept")
            if coded:
                self.send_header("Content-Encoding", "gzip")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            if body:
                self.wfile.write(data)

    return Handler


class Server(ThreadingHTTPServer):
    daemon_threads = True
    # The cache opens many connections at once when it starts cold: a short listen backlog
    # would drop their SYNs and cost each a second's retransmission.
    request_queue_size = 1024

    def handle_error(self, request, client_address):
        # A client that hangs up mid-answer is not this registry's problem.
        if not isinstance(sys.exc_info()[1], (ConnectionError, BrokenPipeError)):
            super().handle_error(request, client_address)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--port", type=int, default=18196)
    parser.add_argument("--base", required=True, help="this registry's URL, as tarball URLs name it")
    parser.add_argument("--big-sizes", type=float, nargs="+", default=[40, 40, 40, 37, 36, 23, 21, 20])
    parser.add_argument("--small", type=int, default=1000)
    parser.add_argument("--latency-ms", type=float, default=100)
    parser.add_argument("--churn", type=float, default=0, help="seconds between big documents' changes")
    args = parser.parse_args()
    registry = Registry(args)
    server = Server(("0.0.0.0", args.port), handler(registry))
    print(f"ready on {args.port}", flush=True)
    sys.stdout.flush()
    server.serve_forever()


if __name__ == "__main__":
    main()
