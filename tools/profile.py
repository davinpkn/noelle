"""Rank inclusive NOELLE_PROFILE timings across requests (stdin)."""

import re
import sys
from collections import defaultdict

ansi = re.compile(r"\x1b\[[0-9;]*m")
event = re.compile(
    r"\bprofile count=(\d+) milliseconds=(\d+) (?:microseconds=(\d+) )?statement=(.+)"
)
totals = defaultdict(int)
counts = defaultdict(int)
peaks = defaultdict(int)
for line in sys.stdin:
    match = event.search(ansi.sub("", line))
    if not match:
        continue
    count, ms, us, label = match.groups()
    duration = int(us) if us else int(ms) * 1000
    totals[label] += duration
    counts[label] += int(count)
    peaks[label] = max(peaks[label], duration)

if not totals:
    sys.exit("No profile events found. Run with NOELLE_PROFILE=1 and info logging.")
print("  total_ms    calls    mean_us  peak_batch_ms  inclusive label")
for label in sorted(totals, key=totals.get, reverse=True)[:30]:
    print(f"{totals[label]/1000:10.2f} {counts[label]:8} "
          f"{totals[label]/counts[label]:10.1f} {peaks[label]/1000:14.2f}  {label}")
