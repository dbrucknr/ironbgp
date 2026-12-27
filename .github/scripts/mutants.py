#!/usr/bin/env python3
"""Runs cargo-mutants on a diff and reports, for .github/workflows/mutants.yml.

  mutants.py run DIFF SHARD OUT MINUTES   test the mutants of DIFF's lines
  mutants.py report OUT                   write the summary and annotations

A missed mutant is reported and does not fail the job. Not being able to test
does: a baseline that fails or does not finish, a bad option, a report that
can't be read.
"""

import json
import os
import signal
import subprocess
import sys
from pathlib import Path

# cargo-mutants' exit codes for "all caught", "some missed" and "some timed out".
FINISHED = {0, 2, 3}


def run(diff, shard, out, minutes):
    command = [
        "cargo", "mutants", "--in-diff", diff, "--shard", shard, "--output", out,
        # The runner's checkout is thrown away, so no copy is needed.
        "--in-place",
        # A mutant that loops for ever costs the time limit: twice a normal run.
        "--timeout-multiplier", "2", "--minimum-test-timeout", "60",
    ]
    process = subprocess.Popen(command)
    try:
        code = process.wait(timeout=float(minutes) * 60)
    except subprocess.TimeoutExpired:
        # It restores the source it changed and keeps the results so far.
        process.send_signal(signal.SIGINT)
        process.wait(timeout=120)
        print(f"stopped after {minutes} minutes")
        if not baseline_passed(out):
            print("::error::The tests did not finish on the unmodified code: no mutant was tested")
            return 1
        return 0
    return 0 if code in FINISHED else code or 1


def baseline_passed(out):
    outcomes = Path(out) / "mutants.out" / "outcomes.json"
    if not outcomes.exists():
        return False
    return any(
        outcome["scenario"] == "Baseline" and outcome["summary"] == "Success"
        for outcome in json.loads(outcomes.read_text())["outcomes"]
    )


def report(out):
    results = Path(out) / "mutants.out"
    if not (results / "outcomes.json").exists():
        write("No mutants were tested: the changed lines have none, or the run failed.\n")
        return 0
    planned = len(json.loads((results / "mutants.json").read_text()))
    tested = {"MissedMutant": [], "CaughtMutant": [], "Timeout": [], "Unviable": []}
    for outcome in json.loads((results / "outcomes.json").read_text())["outcomes"]:
        if outcome["scenario"] != "Baseline" and outcome["summary"] in tested:
            tested[outcome["summary"]].append(outcome["scenario"]["Mutant"])
    missed = tested["MissedMutant"]
    done = sum(map(len, tested.values()))
    lines = [
        f"**{len(missed)} missed**, {len(tested['CaughtMutant'])} caught, "
        f"{len(tested['Timeout'])} timed out, {len(tested['Unviable'])} did not compile.",
        "",
    ]
    if done < planned:
        lines += [f"**Incomplete: {planned - done} of {planned} mutants were not tested.**", ""]
    if missed:
        lines += ["No test failed when the code was changed like this:", ""]
        lines += [f"- `{mutant['name']}`" for mutant in missed]
        lines += ["", "Add a test, or see `docs/src/commands/fuzz-coverage.md` on how to triage."]
    write("\n".join(lines) + "\n")
    for mutant in missed:
        what = mutant["name"].split(": ", 1)[-1]
        # A command's text can't hold these as they are.
        for char, code in (("%", "%25"), ("\r", "%0D"), ("\n", "%0A")):
            what = what.replace(char, code)
        line = mutant["span"]["start"]["line"]
        print(f"::warning file={mutant['file']},line={line},title=No test notices::{what}")
    return 0


def write(text):
    print(text)
    if path := os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(path, "a", encoding="utf-8") as summary:
            summary.write(text)


if __name__ == "__main__":
    match sys.argv[1:]:
        case ["run", diff, shard, out, minutes]:
            sys.exit(run(diff, shard, out, minutes))
        case ["report", out]:
            sys.exit(report(out))
        case _:
            sys.exit(__doc__)
