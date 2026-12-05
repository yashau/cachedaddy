"""The churn driver: workers fetch files through the cache for a while, most of them new (cold
misses that fill the store and push eviction), some again (hits), a share sent chunked by the
origin, and check every body byte for byte (content.py).

Usage: drive.py <workers> <seconds> <MiB> <hit share> <chunked share> <out.csv>
Environment: CHURN_ADDR (host:port of the cache; several, comma-separated, for replicas: worker w
uses the (w mod n)th), CHURN_HOST (the Host header), CHURN_RUN (a name that keeps this run's files
apart from an earlier run's).
Writes one line a request: worker, start, end, name, status, bytes, ok (1: whole and right).
"""

import csv
import http.client
import os
import random
import sys
import threading
import time

import content

workers, seconds, mib = int(sys.argv[1]), float(sys.argv[2]), int(sys.argv[3])
hit_share, chunked_share, out = float(sys.argv[4]), float(sys.argv[5]), sys.argv[6]
addrs, host, run = os.environ["CHURN_ADDR"].split(","), os.environ["CHURN_HOST"], os.environ.get("CHURN_RUN", "r")
lock = threading.Lock()
rows = []
end_at = time.time() + seconds


def fetch(conn, name):
    """Status, bytes received and whether the body was whole and right."""
    conn.request("GET", "/files/" + name, headers={"Host": host})
    resp = conn.getresponse()
    if resp.status != 200:
        resp.read()
        return resp.status, 0, False
    size, _ = content.size_of(name)
    got, i, right = 0, 0, True
    while True:
        data = resp.read(content.MIB)
        if not data:
            break
        # read() may return less than asked: gather whole MiBs before comparing.
        while len(data) < content.MIB:
            more = resp.read(content.MIB - len(data))
            if not more:
                break
            data += more
        if right and data != content.block(name, i)[: len(data)]:
            right = False
        got += len(data)
        i += 1
    return resp.status, got, right and got == size


def worker(w):
    rng = random.Random("%s-%d" % (run, w))
    recent = []
    conn = None
    n = 0
    while time.time() < end_at:
        if recent and rng.random() < hit_share:
            name = rng.choice(recent)
        else:
            n += 1
            suffix = "-c" if rng.random() < chunked_share else ""
            name = "%s-w%d-n%d-%d%s.bin" % (run, w, n, mib, suffix)
            recent = (recent + [name])[-20:]
        start = time.time()
        try:
            if conn is None:
                h, p = addrs[w % len(addrs)].rsplit(":", 1)
                conn = http.client.HTTPConnection(h, int(p), timeout=120)
            status, got, ok = fetch(conn, name)
        except (OSError, http.client.HTTPException) as e:
            status, got, ok = "error:%s" % type(e).__name__, 0, False
            if conn is not None:
                conn.close()
            conn = None
        with lock:
            rows.append((w, "%.3f" % start, "%.3f" % time.time(), name, status, got, int(ok)))


threads = [threading.Thread(target=worker, args=(w,)) for w in range(workers)]
for t in threads:
    t.start()
for t in threads:
    t.join()
with open(out, "w", newline="") as f:
    csv.writer(f).writerows(rows)
print("requests %d, whole and right %d" % (len(rows), sum(r[6] for r in rows)))
