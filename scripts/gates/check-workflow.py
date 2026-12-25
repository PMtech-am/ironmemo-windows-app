#!/usr/bin/env python3
"""Gate oracle: structural checks of .github/workflows/release-windows.yml (no network, no GitHub calls).

Usage: python -I scripts/gates/check-workflow.py [path]
Prints "WORKFLOW VERIFIED (...)" and exits 0 only when every rule holds.
"""
import re
import sys

import yaml

path = sys.argv[1] if len(sys.argv) > 1 else ".github/workflows/release-windows.yml"
try:
    text = open(path, encoding="utf-8").read()
except OSError as e:
    print(f"FAIL: cannot read {path}: {e}")
    sys.exit(1)
doc = yaml.safe_load(text)
problems = []
if not isinstance(doc, dict):
    print("FAIL: workflow is not a mapping")
    sys.exit(1)

# PyYAML parses the key `on` as boolean True.
triggers = doc.get("on", doc.get(True))
if not triggers:
    problems.append("no triggers (on:)")
else:
    tstr = yaml.safe_dump(triggers)
    if "workflow_dispatch" not in tstr:
        problems.append("workflow_dispatch trigger missing")
    if not re.search(r"tags:\s*\n\s*-\s*['\"]?v\*", tstr):
        problems.append("push tags 'v*' trigger missing")

perms = doc.get("permissions")
if perms is None:
    problems.append("top-level permissions: missing (least privilege required)")

jobs = doc.get("jobs") or {}
if not jobs:
    problems.append("no jobs")
all_runs = []
secret_jobs = []
for name, job in jobs.items():
    runs_on = job.get("runs-on")
    if runs_on != "windows-latest":
        problems.append(f"job {name}: runs-on must be windows-latest (got {runs_on!r})")
    job_text = yaml.safe_dump(job)
    uses_secrets = "secrets." in job_text
    if uses_secrets:
        secret_jobs.append(name)
        env = job.get("environment")
        env_name = env.get("name") if isinstance(env, dict) else env
        if env_name != "release-windows":
            problems.append(f"job {name}: uses secrets but environment is not release-windows")
    defaults_wd = ((job.get("defaults") or {}).get("run") or {}).get("working-directory")
    for i, step in enumerate(job.get("steps") or []):
        if "uses" in step:
            ref = step["uses"]
            if "@" not in ref:
                problems.append(f"job {name} step {i}: action {ref} not pinned to a version")
        if "run" in step:
            run = str(step["run"])
            all_runs.append(run)
            wd = step.get("working-directory", defaults_wd)
            if wd is not None and not str(wd).isascii():
                problems.append(f"job {name} step {i}: working-directory is not ASCII")
            if re.search(r"(echo|Write-(Host|Output))[^\n]*\$\{\{\s*secrets\.", run):
                problems.append(f"job {name} step {i}: prints a secret")
joined = "\n".join(all_runs)
for needle, why in [
    ("cargo test --workspace --locked", "workspace tests"),
    ("tauri build", "Tauri bundle (NSIS/MSI)"),
    ("makeappx", "MSIX packaging"),
    ("check-ipc-sync.mjs", "IPC contract gate"),
    ("check-fmt.mjs", "format gate (D49)"),
]:
    if needle not in joined:
        problems.append(f"no step runs {needle!r} ({why})")
if "actions/upload-artifact@" not in text:
    problems.append("artifacts are not uploaded (actions/upload-artifact)")
if re.search(r"TAURI_SIGNING_PRIVATE_KEY\s*:\s*[^$\s]", text):
    problems.append("TAURI_SIGNING_PRIVATE_KEY must come from secrets only")

if problems:
    print("FAIL:\n - " + "\n - ".join(problems))
    sys.exit(1)
print(f"WORKFLOW VERIFIED ({len(jobs)} jobs, secrets only in: {', '.join(secret_jobs) or 'none'})")
