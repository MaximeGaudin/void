#!/usr/bin/env python3
"""Fail when line coverage drops below a per-crate floor.

Usage: coverage-floor.py <cargo-llvm-cov JSON report>

The report is `cargo llvm-cov report --json --summary-only`. Each source
file is attributed to the crate directory it lives in (`crates/<crate>/`).
Floors sit a few points under the measured coverage so a real regression
fails CI while normal churn does not; raise them when coverage goes up.
Prints a per-crate table either way.
"""

import json
import sys

# Percent of instrumented lines covered, per crate, plus the workspace total.
FLOORS = {
    "void-calendar": 49.0,
    "void-circleback": 72.0,
    "void-cli": 44.0,
    "void-core": 71.0,
    "void-github": 47.0,
    "void-gmail": 73.0,
    "void-googlenews": 55.0,
    "void-hackernews": 60.0,
    "void-imessage": 38.0,
    "void-linkedin": 55.0,
    "void-ntfy": 91.0,
    "void-reddit": 73.0,
    "void-slack": 52.0,
    "void-telegram": 41.0,
    "void-whatsapp": 60.0,
    "void-withings": 73.0,
}
WORKSPACE_FLOOR = 58.0


def crate_of(path):
    parts = path.replace("\\", "/").split("/")
    if "crates" in parts:
        i = len(parts) - 1 - parts[::-1].index("crates")
        if i + 1 < len(parts):
            return parts[i + 1]
    return None


def main():
    with open(sys.argv[1], encoding="utf-8") as f:
        report = json.load(f)

    totals = {}
    for data in report["data"]:
        for entry in data["files"]:
            crate = crate_of(entry["filename"])
            if crate is None:
                continue
            lines = entry["summary"]["lines"]
            count, covered = totals.get(crate, (0, 0))
            totals[crate] = (count + lines["count"], covered + lines["covered"])

    failures = []
    all_count = all_covered = 0
    print(f"{'crate':<18}{'lines':>8}{'covered':>10}{'floor':>8}")
    for crate in sorted(totals):
        count, covered = totals[crate]
        all_count += count
        all_covered += covered
        pct = 100.0 * covered / count if count else 100.0
        floor = FLOORS.get(crate)
        print(f"{crate:<18}{count:>8}{pct:>9.1f}%{'' if floor is None else f'{floor:>7.1f}%'}")
        if floor is not None and pct < floor:
            failures.append(f"{crate}: {pct:.1f}% < floor {floor:.1f}%")
    for crate in sorted(set(FLOORS) - set(totals)):
        failures.append(f"{crate}: no coverage data (crate missing from the report?)")

    total = 100.0 * all_covered / all_count if all_count else 0.0
    print(f"{'workspace':<18}{all_count:>8}{total:>9.1f}%{WORKSPACE_FLOOR:>7.1f}%")
    if total < WORKSPACE_FLOOR:
        failures.append(f"workspace: {total:.1f}% < floor {WORKSPACE_FLOOR:.1f}%")

    if failures:
        print("\nCoverage below floor:")
        for failure in failures:
            print(f"  {failure}")
        sys.exit(1)


if __name__ == "__main__":
    main()
