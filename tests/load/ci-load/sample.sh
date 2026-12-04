#!/usr/bin/env bash
# Samples a host every LOAD_SAMPLE_SECONDS (default 5) until killed, one line each:
#   epoch user nice system idle iowait irq softirq steal (jiffies, all CPUs) load1 mem_available_kib
# and with a unit: its process's utime+stime (ticks), RSS (KiB), and the established TCP
# connections to the ports given. Usage: sample.sh <out> [unit port...]
out=$1 unit=${2:-}
shift 2 2>/dev/null || shift $#
ports=$*
every=${LOAD_SAMPLE_SECONDS:-5}
filter=""
for p in $ports; do filter="$filter${filter:+ or }sport = :$p"; done
while true; do
  read -r _ user nice system idle iowait irq softirq steal _ </proc/stat
  line="$(date +%s.%N) $user $nice $system $idle $iowait $irq $softirq $steal $(cut -d' ' -f1 /proc/loadavg)"
  line="$line $(awk '/^MemAvailable:/ {print $2}' /proc/meminfo)"
  if [ -n "$unit" ]; then
    pid=$(systemctl show -p MainPID --value "$unit")
    if [ "${pid:-0}" != 0 ] && [ -r "/proc/$pid/stat" ]; then
      ticks=$(awk '{print $14 + $15}' "/proc/$pid/stat")
      rss=$(awk '/^VmRSS:/ {print $2}' "/proc/$pid/status")
    else
      ticks=0 rss=0
    fi
    conns=0
    [ -z "$filter" ] || conns=$(ss -Htn state established "( $filter )" | wc -l)
    line="$line $ticks $rss $conns"
  fi
  echo "$line" >>"$out"
  sleep "$every"
done
