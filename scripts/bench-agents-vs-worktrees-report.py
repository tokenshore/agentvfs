#!/usr/bin/env python3
"""Summarise agents-vs-worktrees.csv (from bench-agents-vs-worktrees.sh) as Markdown tables.

Usage: scripts/bench-agents-vs-worktrees-report.py <agents-vs-worktrees.csv>
           [--before OLD.csv] [--compare LABEL=CSV ...]

With --before, also prints a before/after table for the agentvfs rows (`avfs` in OLD.csv against
`avfs` and `avfs-full` in the new CSV). Each --compare (repeatable, in order) adds the `avfs` and
`avfs-full` rows of another earlier run to that table, labelled LABEL.

Each cell is the median over reps, with min-max when the spread is at least 10% of the median.
Disk is shown in MiB; isolation cells show the value seen in every rep.
"""

import csv
import statistics
import sys
from collections import defaultdict

METHODS = ["wt-cold", "wt-shared", "wt-sparse", "avfs", "avfs-full", "overlay", "cp"]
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


def load(path):
    data = defaultdict(lambda: defaultdict(list))
    setup = defaultdict(dict)
    with open(path) as f:
        for row in csv.DictReader(f):
            if row["rep"] == "0":
                setup[row["repo"]][f'{row["method"]}.{row["metric"]}'] = row["value"]
            else:
                data[(row["repo"], row["method"])][row["metric"]].append(row["value"])
    return data, setup


def before_after(old, new, compare=()):
    cols = TIME_COLS + DISK_COLS
    for repo in ("js", "rs"):
        rows = [("before: avfs", old.get((repo, "avfs")))] if old else []
        for label, d in compare:
            rows += [(f"{label}: {m}", d.get((repo, m))) for m in ("avfs", "avfs-full")]
        rows += [(f"after: {m}", new.get((repo, m))) for m in ("avfs", "avfs-full")]
        rows = [(label, d) for label, d in rows if d]
        if len(rows) < 2:
            continue
        print(f"### {repo}: agentvfs before / after\n")
        print("| run | " + " | ".join(h for _, h in cols) + " |")
        print("|---" * (len(cols) + 1) + "|")
        for label, d in rows:
            cells = [
                cell(d[k], 1024.0 if k.endswith("_kb") else 1.0, 1 if k.endswith("_kb") else 3)
                for k, _ in cols
            ]
            print(f"| {label} | " + " | ".join(cells) + " |")
        print()


def main(path, before=None, compare=()):
    data, setup = load(path)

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

    if before or compare:
        old = load(before)[0] if before else None
        before_after(old, data, [(label, load(p)[0]) for label, p in compare])


if __name__ == "__main__":
    args = sys.argv[1:]
    before = None
    if "--before" in args:
        i = args.index("--before")
        before = args[i + 1]
        del args[i : i + 2]
    compare = []
    while "--compare" in args:
        i = args.index("--compare")
        label, _, p = args[i + 1].partition("=")
        compare.append((label, p))
        del args[i : i + 2]
    if len(args) != 1:
        sys.exit(__doc__)
    main(args[0], before, compare)
