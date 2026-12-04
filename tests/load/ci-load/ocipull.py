#!/usr/bin/env python3
"""Pulls an image's linux/amd64 manifest and every blob through the OCI cache, as a container
runtime does, and discards the bytes. Usage: ocipull.py <repository> <tag>, e.g.
ocipull.py library/postgres 17 or ocipull.py ghcr.io/jqlang/jq latest. The cache's base URL is
LOAD_OCI_URL (e.g. https://oci.load.example.test:18211/)."""

import json
import os
import ssl
import sys
import urllib.request

CTX = ssl.create_default_context(cafile=os.environ.get("SSL_CERT_FILE"))
BASE = os.environ["LOAD_OCI_URL"].rstrip("/") + "/v2/"
ACCEPT = ",".join([
    "application/vnd.oci.image.index.v1+json",
    "application/vnd.docker.distribution.manifest.list.v2+json",
    "application/vnd.oci.image.manifest.v1+json",
    "application/vnd.docker.distribution.manifest.v2+json",
])


def get(path, accept=None):
    request = urllib.request.Request(BASE + path, headers={"Accept": accept} if accept else {})
    return urllib.request.urlopen(request, context=CTX, timeout=600)


def main():
    repo, tag = sys.argv[1], sys.argv[2]
    manifest = json.load(get("%s/manifests/%s" % (repo, tag), ACCEPT))
    if "manifests" in manifest:
        digest = next(m["digest"] for m in manifest["manifests"]
                      if m.get("platform", {}).get("architecture") == "amd64"
                      and m.get("platform", {}).get("os") == "linux")
        manifest = json.load(get("%s/manifests/%s" % (repo, digest), ACCEPT))
    total = 0
    for blob in [manifest["config"]] + manifest["layers"]:
        with get("%s/blobs/%s" % (repo, blob["digest"])) as f:
            while True:
                chunk = f.read(1 << 20)
                if not chunk:
                    break
                total += len(chunk)
        if total == 0:
            sys.exit("empty blob %s" % blob["digest"])
    print(repo, tag, total >> 20, "MiB")


if __name__ == "__main__":
    main()
