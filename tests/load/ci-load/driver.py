#!/usr/bin/env python3
"""The CI-shaped load's worker processes, run on each client host by ci-load.sh.

Each worker repeats, until the time is up, a job picked at random from the mix: a fresh working
directory, the job's commands through the caches, the directory deleted. One CSV line per job:
step,client,worker,job,start,end,seconds,exit code. A failed job keeps its stderr in
<dir>/failed/.

Usage: driver.py <dir> <workers> <seconds> <step label> <client index> [job ...]
<dir> holds cache.env, tokens.json and this harness's files (ci-load.sh copies them); the jobs
given replace the mix (each once per worker, for the cold pass).
"""

import json
import multiprocessing
import os
import random
import shutil
import subprocess
import sys
import time

DIR, WORKERS, SECONDS, STEP, CLIENT = (
    sys.argv[1],
    int(sys.argv[2]),
    int(sys.argv[3]),
    sys.argv[4],
    int(sys.argv[5]),
)
ONLY = sys.argv[6:]
TOKENS = json.load(open(os.path.join(DIR, "tokens.json")))
TOKEN_NAMES = sorted(TOKENS)
ENV = "set -e; . %s/cache.env; " % DIR

# The mix: two npm jobs for every other kind and two apt jobs (the most common in CI), the rest
# once each.
MIX = ["npm", "npm", "pnpm", "pip", "torch", "oci", "apt", "apt", "http", "act"]


def command(job, worker, n):
    token = TOKENS[TOKEN_NAMES[(CLIENT * 7 + worker) % len(TOKEN_NAMES)]]
    if job == "npm":
        return ENV + (
            "export npm_config_cache=$PWD/.npm; cp $LOAD_DIR/package.json $LOAD_DIR/package-lock.json .; "
            "npm ci --no-audit --no-fund --loglevel=error"
        )
    if job == "pnpm":
        return ENV + (
            "export npm_config_store_dir=$PWD/.store pnpm_config_store_dir=$PWD/.store; "
            "cp $LOAD_DIR/pnpm-package.json package.json; pnpm install --silent --config.confirmModulesPurge=false"
        )
    if job == "pip":
        return ENV + (
            "python -m pip download -q --no-cache-dir --only-binary :all: -d w "
            "numpy pandas cryptography requests pydantic orjson"
        )
    if job == "torch":
        return ENV + (
            "python -m pip download -q --no-cache-dir --no-deps --only-binary :all: -d w "
            "--index-url $LOAD_PYTORCH_INDEX torch"
        )
    if job == "oci":
        return ENV + "for i in $LOAD_IMAGES; do python $LOAD_DIR/ocipull.py ${i%:*} ${i##*:} >/dev/null; done"
    if job == "apt":
        return ENV + "apt-get -q $LOAD_APT_OPTS download $LOAD_APT_PACKAGES >/dev/null"
    if job == "http":
        return ENV + "for u in $LOAD_HTTP_FILES; do curl -fsS -o /dev/null $u; done"
    if job == "act":
        # A fresh 200 MiB entry saved and restored; one in five also a 1.5 GiB one. A save whose
        # reservation is refused (exit 5) skips its restore, as a job goes on without its cache.
        key = "load-%s-c%d-w%d-%d-%d" % (STEP, CLIENT, worker, n, int(time.time()))

        def save_restore(k, mib):
            # `set -e` is on: the save's status is caught, not left to end the job.
            return ("{ rc=0; python $LOAD_DIR/actions.py save %s %s %d || rc=$?; "
                    "if [ $rc = 0 ]; then python $LOAD_DIR/actions.py restore %s %s %d; "
                    "elif [ $rc != 5 ]; then exit $rc; fi; }" % (token, k, mib, token, k, mib))

        s = save_restore(key, 200)
        if n % 5 == 0:
            s += " && " + save_restore(key + "-big", 1536)
        return ENV + s
    raise ValueError(job)


def worker(index, end, out):
    random.seed(CLIENT * 1000 + index)
    jobs = list(ONLY)
    n = 0
    os.makedirs(os.path.join(DIR, "failed"), exist_ok=True)
    while (jobs if ONLY else time.time() < end):
        job = jobs.pop(0) if ONLY else random.choice(MIX)
        n += 1
        work = os.path.join(DIR, "work", "%s-w%d-%d" % (STEP, index, n))
        os.makedirs(work)
        err = os.path.join(DIR, "failed", "%s-c%d-w%d-%d-%s.err" % (STEP, CLIENT, index, n, job))
        t0 = time.time()
        with open(err, "w") as e:
            rc = subprocess.run(["bash", "-c", command(job, index, n)], cwd=work,
                                stdout=subprocess.DEVNULL, stderr=e).returncode
        t1 = time.time()
        with open(out, "a") as f:
            f.write("%s,%d,%d,%s,%.3f,%.3f,%.3f,%d\n" % (STEP, CLIENT, index, job, t0, t1, t1 - t0, rc))
        shutil.rmtree(work, ignore_errors=True)
        if rc == 0:
            os.remove(err)


if __name__ == "__main__":
    os.makedirs(os.path.join(DIR, "work"), exist_ok=True)
    end = time.time() + SECONDS
    out = os.path.join(DIR, "jobs-%s-c%d.csv" % (STEP, CLIENT))
    procs = [multiprocessing.Process(target=worker, args=(i, end, out)) for i in range(WORKERS)]
    for p in procs:
        p.start()
    for p in procs:
        p.join()
