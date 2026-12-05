#!/usr/bin/env python3
"""Writes a uv.lock as a proxy with another file layout would have left it, for pypi.sh's
`legacy` step.

Reads a uv.lock locked through a cachedaddy pypi cache (its file URLs are the cache's own,
`<base>/files/...`) and rewrites each file URL into an old proxy's layout below `index`:

  project  <index>/<normalised project>/<filename>
  flat     <index>/<filename>

The filename (the URL's last segment) is kept exactly as written, `%2B` and all. Everything else
in the lock is kept. It also writes a pip requirements file with one `<name> @ <url>
--hash=sha256:<hex>` line per locked package (its pure wheel, else a wheel for `tag`, else its
sdist), for `pip install --no-deps --require-hashes`.

Usage: pypi-legacy-lock.py <project|flat> <index url> <uv.lock> <requirements out> [tag]
Exits non-zero when no URL was rewritten.
"""

import re
import sys
import tomllib


def normal(name):
    """A project name in PEP 503's normal form."""
    return re.sub(r"[-_.]+", "-", name).lower()


def main():
    shape, index, lock, requirements = sys.argv[1:5]
    tag = sys.argv[5] if len(sys.argv) > 5 else "cp312-cp312-manylinux"
    if shape not in ("project", "flat"):
        sys.exit(f"unknown shape {shape}")
    index = index.rstrip("/")
    with open(lock, encoding="utf-8") as f:
        lines = f.read().splitlines(keepends=True)
    name = None
    rewritten = 0
    out = []

    def legacy(match):
        nonlocal rewritten
        url = match.group(1)
        if "/files/" not in url:
            return match.group(0)
        filename = url.rsplit("/", 1)[1]
        rewritten += 1
        if shape == "project":
            return f'url = "{index}/{normal(name)}/{filename}"'
        return f'url = "{index}/{filename}"'

    for line in lines:
        header = re.match(r'name = "([^"]+)"', line)
        if header:
            name = header.group(1)
        if 'hash = "sha256:' in line:
            line = re.sub(r'url = "([^"]+)"', legacy, line)
        out.append(line)
    if not rewritten:
        sys.exit("no file URL of the cache in the lock")
    with open(lock, "w", encoding="utf-8") as f:
        f.writelines(out)

    locked = tomllib.loads("".join(out))
    pins = []
    for package in locked.get("package", []):
        if "registry" not in package.get("source", {}):
            continue
        wheels = package.get("wheels", [])
        chosen = next((w for w in wheels if w["url"].endswith("-none-any.whl")), None)
        chosen = chosen or next((w for w in wheels if tag in w["url"]), None)
        chosen = chosen or package.get("sdist")
        if not chosen:
            sys.exit(f"{package['name']}: no file to pin")
        pins.append(f"{package['name']} @ {chosen['url']} --hash={chosen['hash']}\n")
    with open(requirements, "w", encoding="utf-8") as f:
        f.writelines(pins)
    print(f"  {shape}: {rewritten} file urls rewritten, {len(pins)} requirements")


main()
