#!/usr/bin/env python3
"""The CI-shaped load's analysis: reads a run directory (ci-load.sh `collect`) and prints one row
per step, appends each to results.jsonl and judges the performance targets (AGENTS.md,
*Performance*, target 2) at the target step.

Inputs in the run directory:
  steps.txt            <label> <start epoch> <end epoch> <workers>
  jobs/*.csv           step,client,worker,job,start,end,seconds,exit code (driver.py)
  samples-server.txt   sample.sh lines with the unit's CPU ticks, RSS and connections; with
                       replicas one file per replica, samples-server-r<n>.txt (each pinned to as
                       many CPUs): the CPU and RSS columns are the busiest replica's, the
                       connections all of theirs, and each replica's CPU is listed
  samples-<host>.txt   sample.sh lines of the clients (and the backends host, if sampled)
  access.tsv           epoch, status, bytes, result, cache, duration in ms: one line per request

Usage: analyse.py <run dir> <target step> <server CPUs> <factor> <cpu %> <p99 ms> <small bytes>
"""

import collections
import csv
import glob
import json
import os
import statistics
import sys

RUN, TARGET = sys.argv[1], sys.argv[2]
CPUS, FACTOR, CPU_PCT, P99_MS, SMALL = (int(sys.argv[3]), float(sys.argv[4]), float(sys.argv[5]),
                                        float(sys.argv[6]), int(sys.argv[7]))
HZ = os.sysconf("SC_CLK_TCK")


def pct(values, p):
    values = sorted(values)
    return values[min(len(values) - 1, int(p * len(values)))] if values else 0.0


steps = []
for line in open(os.path.join(RUN, "steps.txt")):
    label, a, b, workers = line.split()
    steps.append((label, float(a), float(b), int(workers)))
jobs = collections.defaultdict(list)
for f in glob.glob(os.path.join(RUN, "jobs", "*.csv")):
    for r in csv.reader(open(f)):
        jobs[r[0]].append({"job": r[3], "t0": float(r[4]), "t1": float(r[5]), "secs": float(r[6]), "rc": int(r[7])})


def samples(path):
    if not os.path.exists(path):
        return []
    return [list(map(float, l.split())) for l in open(path) if len(l.split()) >= 11]


servers = {os.path.basename(p)[8:-4]: samples(p)
           for p in sorted(glob.glob(os.path.join(RUN, "samples-server*.txt")))}
clients = {os.path.basename(p)[8:-4]: samples(p) for p in glob.glob(os.path.join(RUN, "samples-*.txt"))
           if not os.path.basename(p).startswith("samples-server")}
access = []
if os.path.exists(os.path.join(RUN, "access.tsv")):
    for line in open(os.path.join(RUN, "access.tsv")):
        f = line.rstrip("\n").split("\t")
        try:
            access.append((float(f[0]), int(f[1] or 0), int(f[2] or 0), f[3], f[4], float(f[5] or 0)))
        except (ValueError, IndexError):
            pass

# The baseline: the first measured step (one job at a time), each job type's median.
measured = [s for s in steps if s[0] != "cold"]
base = {}
if measured:
    for r in jobs[measured[0][0]]:
        if r["rc"] == 0:
            base.setdefault(r["job"], []).append(r["secs"])
base = {k: statistics.median(v) for k, v in base.items()}
print("baseline (step %s) medians, s: %s" % (measured[0][0] if measured else "-",
                                             " ".join("%s %.1f" % kv for kv in sorted(base.items()))))
print()
print("step | jobs | failed | jobs/h | slowdown p50  p90 | server CPU %% (of %d) | RSS MiB | conns | req/s |  MB/s | hit %% | 5xx | small p99 ms" % CPUS)
rows = {}
for label, a, b, workers in steps:
    rs = jobs[label]
    ok = [r for r in rs if r["rc"] == 0]
    secs = max(b - a, 1)
    ratios = [r["secs"] / base[r["job"]] for r in ok if r["job"] in base and base[r["job"]] > 0]
    cpu = rss = conns = 0.0
    per_server = {}
    for name, server in servers.items():
        xs = [x for x in server if a <= x[0] <= b and len(x) >= 14]
        if len(xs) >= 2:
            c = 100.0 * (xs[-1][11] - xs[0][11]) / HZ / (xs[-1][0] - xs[0][0]) / CPUS
            per_server[name] = round(c, 1)
            cpu = max(cpu, c)
            rss = max(rss, max(x[12] for x in xs) / 1024)
            conns += max(x[13] for x in xs)
    acc = [x for x in access if a <= x[0] <= b]
    results = collections.Counter(x[3] for x in acc)
    small = [x[5] for x in acc if x[4] != "actions" and 0 < x[2] < SMALL and x[1] < 400]
    row = {
        "step": label, "workers": workers, "jobs": len(rs), "failed": len(rs) - len(ok),
        "jobs_per_hour": round(len(ok) / secs * 3600),
        "slowdown_p50": round(statistics.median(ratios), 2) if ratios else None,
        "slowdown_p90": round(pct(ratios, 0.9), 2) if ratios else None,
        "server_cpu_pct": round(cpu, 1), "rss_mib": round(rss), "connections": int(conns),
        "requests_per_s": round(len(acc) / secs, 1),
        "mb_per_s": round(sum(x[2] for x in acc) / secs / 1e6, 1),
        "hit_pct": round(100.0 * results.get("hit", 0) / len(acc), 1) if acc else None,
        "results": dict(results.most_common(6)),
        "status_5xx": sum(1 for x in acc if x[1] >= 500),
        "small_p99_ms": round(pct(small, 0.99), 1) if small else None,
        "per_job": {k: round(statistics.median([r["secs"] for r in ok if r["job"] == k]) / base[k], 2)
                    for k in sorted(base) if any(r["job"] == k for r in ok)},
        "clients_cpu_pct": {},
        "servers_cpu_pct": per_server,
    }
    for name, cs in sorted(clients.items()):
        ys = [y for y in cs if a <= y[0] <= b]
        if len(ys) >= 2:
            d = [ys[-1][i] - ys[0][i] for i in range(1, 9)]
            busy = d[0] + d[1] + d[2] + d[5] + d[6] + d[7]
            row["clients_cpu_pct"][name] = round(100.0 * busy / (sum(d) or 1))
    rows[label] = row
    with open(os.path.join(RUN, "results.jsonl"), "a") as f:
        f.write(json.dumps(row) + "\n")
    print("%4s | %4d | %6d | %6d | x%-5s x%-6s | %20.1f | %7d | %5d | %5.0f | %5.0f | %5s | %3d | %s   clients %s" % (
        label, row["jobs"], row["failed"], row["jobs_per_hour"], row["slowdown_p50"], row["slowdown_p90"],
        row["server_cpu_pct"], row["rss_mib"], row["connections"], row["requests_per_s"], row["mb_per_s"],
        row["hit_pct"], row["status_5xx"], row["small_p99_ms"],
        " ".join("%s:%d%%" % kv for kv in row["clients_cpu_pct"].items())) +
        ("   replicas " + " ".join("%s:%.0f%%" % (k[7:], v) for k, v in per_server.items())
         if len(per_server) > 1 else ""))

print()
checks = []


def check(ok, text):
    checks.append(("PASS " if ok else "FAIL ") + "ci-load: " + text)


t = rows.get(TARGET)
if t is None:
    check(False, "no step %s was run: the targets are judged there" % TARGET)
else:
    check(t["slowdown_p50"] is not None and t["slowdown_p50"] <= FACTOR,
          "at %s jobs the median job is within %gx of its time alone (x%s)" % (TARGET, FACTOR, t["slowdown_p50"]))
    check(t["server_cpu_pct"] < CPU_PCT,
          "at %s jobs cachedaddy uses under %g%% of its %d CPUs (%.1f%%)" % (TARGET, CPU_PCT, CPUS, t["server_cpu_pct"]))
    check(t["small_p99_ms"] is not None and t["small_p99_ms"] < P99_MS,
          "at %s jobs the p99 of small responses (< %d bytes) is under %g ms (%s ms)" % (TARGET, SMALL, P99_MS, t["small_p99_ms"]))
    later = [rows[s[0]] for s in measured if s[0] in rows and s[3] > t["workers"]]
    if later:
        check(later[0]["jobs_per_hour"] > t["jobs_per_hour"],
              "throughput still rises past %s jobs (%d jobs/h at %s, %d at %s)" % (
                  TARGET, t["jobs_per_hour"], TARGET, later[0]["jobs_per_hour"], later[0]["step"]))
failed = sum(r["failed"] for r in rows.values())
check(failed == 0, "no job failed (%d did; their stderr is in jobs/failed/)" % failed)
errors = sum(r["status_5xx"] for r in rows.values())
check(errors == 0, "no 5xx answer (%d)" % errors)
with open(os.path.join(RUN, "checks.txt"), "a") as f:
    for c in checks:
        print(c)
        f.write(c + "\n")
