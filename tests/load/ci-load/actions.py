#!/usr/bin/env python3
"""A small client of the GitHub Actions cache (v2, the calls actions/cache makes): save
(CreateCacheEntry, Put Block of 64 MiB each, Put Block List, FinalizeCacheEntryUpload) and restore
(GetCacheEntryDownloadURL, then GET). The bytes are random, made once per save.

Usage: actions.py save|restore <token> <key> <MiB>   (save exits 5 when the reservation is refused)
The cache's base URL is LOAD_ACTIONS_URL (e.g. https://actions.load.example.test:18211/); the CA
the system trusts verifies it.
"""

import base64
import json
import os
import ssl
import sys
import urllib.parse
import urllib.request

BASE = os.environ["LOAD_ACTIONS_URL"].rstrip("/") + "/twirp/github.actions.results.api.v1.CacheService/"
CTX = ssl.create_default_context(cafile=os.environ.get("SSL_CERT_FILE"))
BLOCK = 64 << 20


def call(token, method, body):
    request = urllib.request.Request(
        BASE + method, data=json.dumps(body).encode(), method="POST",
        headers={"Authorization": "Bearer " + token, "Content-Type": "application/json"})
    with urllib.request.urlopen(request, context=CTX, timeout=600) as f:
        return json.load(f)


def put(url, data):
    request = urllib.request.Request(url, data=data, method="PUT", headers={"x-ms-version": "2025-01-05"})
    with urllib.request.urlopen(request, context=CTX, timeout=600) as f:
        f.read()


def main():
    mode, token, key, mib = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4])
    version = "load-v1-%d" % mib
    if mode == "save":
        reply = call(token, "CreateCacheEntry", {"key": key, "version": version})
        if not reply.get("ok"):
            # A reservation refused (the cap on uploads in progress): the toolkit warns, saves
            # nothing and the job goes on. Exit 5 tells the job to skip its restore.
            print("reservation refused", key, reply.get("message", ""))
            sys.exit(5)
        upload = reply["signed_upload_url"]
        sep = "&" if "?" in upload else "?"
        ids, left, block, i = [], mib << 20, os.urandom(BLOCK), 0
        while left > 0:
            n = min(BLOCK, left)
            bid = base64.b64encode(b"%08d" % i).decode()
            put(upload + sep + "comp=block&blockid=" + urllib.parse.quote(bid), block[:n])
            ids.append(bid)
            left -= n
            i += 1
        xml = '<?xml version="1.0" encoding="utf-8"?><BlockList>%s</BlockList>' % "".join(
            "<Latest>%s</Latest>" % b for b in ids)
        put(upload + sep + "comp=blocklist", xml.encode())
        call(token, "FinalizeCacheEntryUpload", {"key": key, "version": version, "size_bytes": str(mib << 20)})
        print("saved", key, mib, "MiB")
    else:
        reply = call(token, "GetCacheEntryDownloadURL", {"key": key, "restore_keys": [], "version": version})
        if not reply.get("ok"):
            print("miss", key)
            sys.exit(3)
        n = 0
        with urllib.request.urlopen(reply["signed_download_url"], context=CTX, timeout=600) as f:
            while True:
                chunk = f.read(1 << 20)
                if not chunk:
                    break
                n += len(chunk)
        if n != mib << 20:
            print("short restore", key, n)
            sys.exit(4)
        print("restored", key, n >> 20, "MiB")


if __name__ == "__main__":
    main()
