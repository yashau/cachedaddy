#!/usr/bin/env python3
"""The load, on the client: drive.py <small workers> <big workers> <seconds> <label>.

Each worker loops until the time is up: it saves a fresh entry and, if that worked, restores it
at once. Small workers save SMALL_MIB (default 200 MiB) entries, six repositories shared between
them, so one repository's saves overlap and its size limit evicts while they upload; big workers
save BIG_MIB (default 1536 MiB) entries, a repository each (from 7). One CSV line per step in
jobs-<label>.csv: label, worker, step, key, start, end, seconds, exit code, last output line.
tokens.json and the CSV are in the working directory; client.py is beside this file."""
import json
import multiprocessing
import os
import subprocess
import sys
import time

SMALL, BIG, SECONDS, LABEL = int(sys.argv[1]), int(sys.argv[2]), int(sys.argv[3]), sys.argv[4]
SMALL_MIB = int(os.environ.get("SMALL_MIB", "200"))
BIG_MIB = int(os.environ.get("BIG_MIB", "1536"))
HERE = os.path.dirname(os.path.abspath(__file__))
TOKENS = json.load(open("tokens.json"))


def step(out, worker, name, mode, token, key, mib):
    start = time.time()
    done = subprocess.run([sys.executable, os.path.join(HERE, "client.py"), mode, token, key, str(mib)],
                          capture_output=True, text=True)
    end = time.time()
    last = (done.stdout.strip().splitlines() or [""])[-1]
    if done.stderr.strip():
        last += " | " + done.stderr.strip().splitlines()[-1]
    with open(out, "a") as f:
        f.write("%s,%d,%s-%s,%s,%.3f,%.3f,%.1f,%d,%s\n" % (
            LABEL, worker, name, mode, key, start, end, end - start, done.returncode, last.replace(",", ";")))
    return done.returncode == 0


def work(worker, until, out):
    big = worker >= SMALL
    repository = 7 + (worker - SMALL) if big else 1 + worker % 6
    token, mib, name = TOKENS["r%d" % repository], (BIG_MIB if big else SMALL_MIB), ("big" if big else "small")
    n = 0
    while time.time() < until:
        n += 1
        key = "load-%s-w%d-%d-%d" % (LABEL, worker, n, int(time.time()))
        if step(out, worker, name, "save", token, key, mib):
            step(out, worker, name, "restore", token, key, mib)


if __name__ == "__main__":
    until = time.time() + SECONDS
    out = os.path.abspath("jobs-%s.csv" % LABEL)
    workers = [multiprocessing.Process(target=work, args=(i, until, out)) for i in range(SMALL + BIG)]
    for w in workers:
        w.start()
    for w in workers:
        w.join()
    print("done", LABEL)
