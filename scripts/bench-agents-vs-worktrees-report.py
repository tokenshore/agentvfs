#!/usr/bin/env python3
"""Summarise agents-vs-worktrees.csv (from bench-agents-vs-worktrees.sh) as Markdown tables.

Usage: scripts/bench-agents-vs-worktrees-report.py <agents-vs-worktrees.csv>

Each cell is the median over reps, with min-max when the spread is at least 10% of the median.
Disk is shown in MiB; isolation cells show the value seen in every rep.
"""

import csv
import statistics
import sys
from collections import defaultdict

METHODS = ["wt-cold", "wt-shared", "wt-sparse", "avfs", "overlay", "cp"]
TIME_COLS = [
    ("create_s", "create (s)"),
    ("install_s", "install (s)"),
    ("build_s", "first build (s)"),
    ("incr_build_s", "edit + rebuild (s)"),
    ("rg_s", "rg (s)"),
    ("rg_all_s", "rg -uu (s)"),
    ("git_status_s", "git status (s)"),
    ("git_diff_s", "git diff (s)"),
]
DISK_COLS = [
    ("disk_checkout_kb", "checkout (MiB)"),
    ("disk_after_build_kb", "after build (MiB)"),
    ("df_delta_two_agents_kb", "df delta, 2 agents (MiB)"),
]
ISO_COLS = [("iso_file", "A's file visible to B"), ("iso_git_refs", "A's git refs visible to B")]


def cell(values, scale=1.0, digits=3):
    nums = []
    for v in values:
        try:
            nums.append(float(v) / scale)
        except ValueError:
            return "FAIL"
    if not nums:
        return "-"
    med = statistics.median(nums)
    fmt = f"{{:.{digits}f}}"
    out = fmt.format(med)
    lo, hi = min(nums), max(nums)
    if len(nums) > 1 and med and (hi - lo) / abs(med) >= 0.10:
        out += f" ({fmt.format(lo)}-{fmt.format(hi)})"
    return out


def main(path):
    data = defaultdict(lambda: defaultdict(list))
    setup = defaultdict(dict)
    with open(path) as f:
        for row in csv.DictReader(f):
            if row["rep"] == "0":
                setup[row["repo"]][f'{row["method"]}.{row["metric"]}'] = row["value"]
            else:
                data[(row["repo"], row["method"])][row["metric"]].append(row["value"])

    for repo in ("js", "rs"):
        methods = [m for m in METHODS if (repo, m) in data]
        if not methods:
            continue
        print(f"### {repo}: setup (one-off)\n")
        for k, v in setup[repo].items():
            print(f"- `{k}` = {v}")
        print()
        for title, cols, scale, digits in (
            ("time", TIME_COLS, 1.0, 3),
            ("disk", DISK_COLS, 1024.0, 1),
        ):
            print(f"### {repo}: {title} per extra agent (median of reps)\n")
            print("| method | " + " | ".join(h for _, h in cols) + " |")
            print("|---" * (len(cols) + 1) + "|")
            for m in methods:
                cells = [cell(data[(repo, m)][k], scale, digits) for k, _ in cols]
                print(f"| {m} | " + " | ".join(cells) + " |")
            print()
        print(f"### {repo}: isolation\n")
        print("| method | " + " | ".join(h for _, h in ISO_COLS) + " |")
        print("|---" * (len(ISO_COLS) + 1) + "|")
        for m in methods:
            cells = []
            for k, _ in ISO_COLS:
                vals = sorted(set(data[(repo, m)][k]))
                cells.append("/".join(vals) if vals else "-")
            print(f"| {m} | " + " | ".join(cells) + " |")
        print()


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    main(sys.argv[1])
