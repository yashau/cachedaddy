#!/usr/bin/env python3
"""One GitHub Actions cache save or restore, as the toolkit's v2 save does it: CreateCacheEntry,
Put Block for each 64 MiB of random bytes, Put Block List, FinalizeCacheEntryUpload; a restore is
GetCacheEntryDownloadURL and a GET of the signed URL, its length checked.

The cache is reached at LOAD_ADDR (host:port, plain HTTP) with LOAD_HOST as the Host header, and
the signed URLs it answers are followed the same way, so the client needs no resolver change.

Usage: client.py save|restore <token> <key> <MiB>
Exit: 0 done, 3 restore missed, 4 an HTTP error (its status and body printed), 5 a short body,
6 a save refused (`ok: false`: uploads in progress at their cap), which the toolkit skips with a
warning and the job passes."""
import base64
import http.client
import json
import os
import sys
import urllib.parse

ADDR = os.environ["LOAD_ADDR"]
HOST = os.environ.get("LOAD_HOST", "actions.load.example.org")
SERVICE = "/twirp/github.actions.results.api.v1.CacheService/"
BLOCK = 64 << 20


class Failed(Exception):
    pass


def request(method, path, body=None, headers=None, stream=False):
    sent = {"Host": HOST}
    sent.update(headers or {})
    connection = http.client.HTTPConnection(ADDR, timeout=900)
    connection.request(method, path, body=body, headers=sent)
    response = connection.getresponse()
    if response.status >= 300:
        text = response.read()[:300].decode("utf-8", "replace")
        raise Failed("%s %s -> %d %s" % (method, path.split("?")[0][:60], response.status, text))
    if stream:
        return connection, response
    data = response.read()
    connection.close()
    return data


def path_of(url):
    parts = urllib.parse.urlsplit(url)
    return parts.path + ("?" + parts.query if parts.query else "")


def call(token, method, body):
    headers = {"Authorization": "Bearer " + token, "Content-Type": "application/json"}
    return json.loads(request("POST", SERVICE + method, json.dumps(body).encode(), headers))


def save(token, key, version, mib):
    created = call(token, "CreateCacheEntry", {"key": key, "version": version})
    if not created.get("ok"):
        print("refused", key, created.get("message", ""))
        sys.exit(6)
    upload = path_of(created["signed_upload_url"])
    sep = "&" if "?" in upload else "?"
    ids, left, data, i = [], mib << 20, os.urandom(BLOCK), 0
    while left > 0:
        n = min(BLOCK, left)
        block = base64.b64encode(b"%08d" % i).decode()
        query = "comp=block&blockid=" + urllib.parse.quote(block, safe="")
        request("PUT", upload + sep + query, memoryview(data)[:n],
                {"x-ms-version": "2025-01-05", "Content-Length": str(n)})
        ids.append(block)
        left -= n
        i += 1
    listed = "".join("<Latest>%s</Latest>" % b for b in ids)
    xml = '<?xml version="1.0" encoding="utf-8"?><BlockList>%s</BlockList>' % listed
    request("PUT", upload + sep + "comp=blocklist", xml.encode(), {"x-ms-version": "2025-01-05"})
    call(token, "FinalizeCacheEntryUpload", {"key": key, "version": version, "size_bytes": str(mib << 20)})
    print("saved", key, mib, "MiB")


def restore(token, key, version, mib):
    found = call(token, "GetCacheEntryDownloadURL", {"key": key, "restore_keys": [], "version": version})
    if not found.get("ok"):
        print("miss", key)
        sys.exit(3)
    connection, response = request("GET", path_of(found["signed_download_url"]), stream=True)
    n = 0
    while True:
        chunk = response.read(1 << 20)
        if not chunk:
            break
        n += len(chunk)
    connection.close()
    if n != mib << 20:
        print("short", key, n)
        sys.exit(5)
    print("restored", key, n >> 20, "MiB")


def main():
    mode, token, key, mib = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4])
    version = "load-v1-%d" % mib
    try:
        (save if mode == "save" else restore)(token, key, version, mib)
    except Failed as error:
        print("FAILED", error)
        sys.exit(4)


if __name__ == "__main__":
    main()
