#!/usr/bin/env python3
"""Gate oracle: structural checks of .github/workflows/release-windows.yml (no network, no GitHub calls).

Usage: python -I scripts/gates/check-workflow.py [path] [--windows-conf PATH]
Prints "WORKFLOW VERIFIED (...)" and exits 0 only when every rule holds.

Secrets and third-party code (security review S3, decision D110):
- A step that runs third-party build code sees no secret value: no secrets.* or github.token value in its step, job or
  workflow env, nor in its run script. Third-party build code: cargo install/build/run/test/check/clippy/doc,
  npm ci or npm install without --ignore-scripts, npm run/exec/test/start (except `npm run tauri bundle`, the bundle
  step), npx, pnpm, yarn; also inside a repository PowerShell, shell or batch script that the step names.
- A step that runs packaging/nsis/ci-signing.ps1 (the signing preparation) gets no updater key: no
  TAURI_SIGNING_PRIVATE_KEY(_PASSWORD) in its env, only a true/false test such as
  `secrets.TAURI_SIGNING_PRIVATE_KEY != ''`.
- No step maps the secrets of both signing methods (AZURE_* and WINDOWS_CERTIFICATE_*), nor the whole secrets context.
- Every npm ci / npm install uses --ignore-scripts.
- A step that maps a secret value comes after a tracked-files check (git status --porcelain [--untracked-files=no]
  or git diff --exit-code) that follows every earlier step with third-party build code.
A `secrets.X != ''` (or == '') test yields true/false and does not count as a secret value.
Negative control (must FAIL):
  python -I scripts/gates/check-workflow.py scripts/gates/fixtures/workflow-secrets-in-build-steps.yml

Installer hook (S15, D112): while the NSIS hook named by bundle.windows.nsis.installerHooks reads the environment
variable IRONMEMO_NSIS_HOOK_LOG, bundle.windows.nsis.installMode in src-tauri/tauri.windows.conf.json must be exactly
"currentUser" and no Tauri merge config under packaging/ may set another mode. --windows-conf checks another copy;
installerHooks still resolves against src-tauri/, where Tauri resolves it.
"""
import argparse
import glob
import json
import os
import re
import sys

import yaml

ap = argparse.ArgumentParser(description="Structural checks of the release workflow and the NSIS install mode.")
ap.add_argument("path", nargs="?", default=".github/workflows/release-windows.yml")
ap.add_argument("--windows-conf", default="src-tauri/tauri.windows.conf.json")
args = ap.parse_args()
path = args.path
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

# --- S3 (D110): secrets never meet third-party build code ------------------------------------------------------
EXPR = re.compile(r"\$\{\{(.*?)\}\}", re.S)
SECRET_NAME = r"secrets\.[A-Za-z_][A-Za-z0-9_]*"
EMPTY_TEST = re.compile(rf"{SECRET_NAME}\s*[!=]=\s*''|''\s*[!=]=\s*{SECRET_NAME}")
SECRET_VALUE = re.compile(r"\bsecrets\b|\bgithub\.token\b")
UPDATER_VALUE = re.compile(r"\bsecrets\.TAURI_SIGNING_PRIVATE_KEY(?:_PASSWORD)?\b|\bsecrets\b(?!\.)")
UPDATER_NAMES = {"TAURI_SIGNING_PRIVATE_KEY", "TAURI_SIGNING_PRIVATE_KEY_PASSWORD"}
AZURE_SECRETS = {"AZURE_TENANT_ID", "AZURE_CLIENT_ID", "AZURE_CLIENT_SECRET"}
PFX_SECRETS = {"WINDOWS_CERTIFICATE_PFX_BASE64", "WINDOWS_CERTIFICATE_PASSWORD"}
TREE_CHECK = re.compile(r"\bgit\b(?=[^\n]*\bstatus\b)(?=[^\n]*--porcelain)|\bgit\b(?=[^\n]*\bdiff\b)(?=[^\n]*--(?:exit-code|quiet)\b)")
SCRIPT_REF = re.compile(r"[\w.\\/-]+\.(?:ps1|psm1|sh|cmd|bat)\b")
VALUE_OPTIONS = {"--prefix", "-C", "--workspace", "-w", "--config", "-Z", "--color", "--manifest-path"}
CARGO_BUILDS = {"install", "build", "b", "run", "r", "test", "t", "check", "c", "clippy", "bench", "doc", "d", "rustc", "tauri"}
NPM_INSTALLS = {"ci", "install", "i", "add", "rebuild", "rb", "update", "up"}
NPM_SCRIPTS = {"run", "run-script", "exec", "x", "test", "t", "start", "restart", "stop"}


def carries(value, pattern):
    """True when a ${{ }} expression in value matches pattern once `secrets.X != ''` tests (true/false) are removed."""
    return any(pattern.search(EMPTY_TEST.sub("", e)) for e in EXPR.findall(str(value)))


def secret_names(value):
    """Names of the secrets whose values an expression hands over; '*' for the whole secrets context."""
    names = set()
    for e in EXPR.findall(str(value)):
        e = EMPTY_TEST.sub("", e)
        names.update(re.findall(r"\bsecrets\.([A-Za-z_][A-Za-z0-9_]*)", e))
        if re.search(r"\bsecrets\b(?!\.)", e):
            names.add("*")
    return names


def commands(script):
    """Token lists of the commands in a shell or PowerShell script; comments are dropped."""
    script = re.sub(r"<#.*?#>", " ", script, flags=re.S)
    out = []
    for line in script.splitlines():
        line = re.sub(r"(?:^|\s)(?:#|//).*", "", line)
        for part in re.split(r"&&|\|\||[;|]", line):
            toks = [t.strip("'\"()") for t in part.split()]
            if toks:
                out.append(toks)
    return out


def tool(token):
    name = re.split(r"[\\/]", token)[-1].lower()
    for ext in (".exe", ".cmd", ".ps1"):
        if name.endswith(ext):
            name = name[: -len(ext)]
    return name


def subcommand(toks, i):
    """(subcommand, tokens after it) for the tool at toks[i]; options and option values are skipped."""
    j = i + 1
    while j < len(toks):
        if toks[j] in VALUE_OPTIONS:
            j += 2
        elif toks[j].startswith(("-", "+")):
            j += 1
        else:
            return toks[j], toks[j + 1:]
    return "", []


def third_party(script):
    """Commands in script that run third-party build code (see the module docstring)."""
    hits = []
    for toks in commands(script):
        for i, tok in enumerate(toks):
            name = tool(tok)
            if name == "cargo":
                sub, _ = subcommand(toks, i)
                if sub in CARGO_BUILDS:
                    hits.append(f"cargo {sub}")
            elif name == "npm":
                sub, rest = subcommand(toks, i)
                if sub in NPM_INSTALLS and not any(t in ("--ignore-scripts", "--ignore-scripts=true") for t in toks[i + 1:]):
                    hits.append(f"npm {sub} without --ignore-scripts")
                elif sub in NPM_SCRIPTS and not (sub in ("run", "run-script") and rest[:2] == ["tauri", "bundle"]):
                    hits.append(" ".join(["npm", sub] + (rest[:2] if rest[:1] == ["tauri"] else rest[:1])))
            elif name in ("npx", "pnpm", "yarn"):
                hits.append(name)
    return hits


def with_scripts(run):
    """The run script plus the repository PowerShell, shell and batch scripts it names (their commands are tokens;
    Python and Node scripts are not scanned, their commands live in strings and arrays)."""
    texts = [run]
    for ref in SCRIPT_REF.findall(run):
        p = os.path.normpath(ref)
        if os.path.isfile(p):
            with open(p, encoding="utf-8", errors="replace") as f:
                texts.append(f.read())
    return "\n".join(texts)


def env_layers(*layers):
    env = {}
    for layer in layers:
        if isinstance(layer, dict):
            env.update({str(k): v for k, v in layer.items()})
        elif layer:
            env["(env expression)"] = layer
    return env


for name, job in jobs.items():
    dirty_by = None  # last step with third-party build code since the last tracked-files check
    for i, step in enumerate(job.get("steps") or []):
        label = f"job {name} step {i} ({step.get('name') or step.get('uses') or 'unnamed'})"
        env = env_layers(doc.get("env"), job.get("env"), step.get("env"))
        run = str(step.get("run") or "")
        secret_env = sorted(k for k, v in env.items() if carries(v, SECRET_VALUE))
        sees_secret = bool(secret_env) or carries(run, SECRET_VALUE)
        builds = sorted(set(third_party(with_scripts(run)))) if run else []
        if sees_secret and builds:
            problems.append(f"{label}: runs third-party build code ({', '.join(builds)}) while it sees secrets ({', '.join(secret_env) or 'in its run script'}) (S3, D110)")
        mapped = set(secret_names(run)).union(*(secret_names(v) for v in env.values()))
        if "*" in mapped or (mapped & AZURE_SECRETS and mapped & PFX_SECRETS):
            problems.append(f"{label}: maps the secrets of both signing methods or the whole secrets context ({', '.join(sorted(mapped))}) (S3, D110)")
        if re.search(r"ci-signing\.ps1", run):
            bad = sorted(k for k, v in env.items() if k in UPDATER_NAMES or carries(v, UPDATER_VALUE))
            if carries(run, UPDATER_VALUE):
                bad.append("its run script")
            if bad:
                problems.append(f"{label}: the signing preparation gets the updater key ({', '.join(bad)}); map HAS_UPDATER_KEY: ${{{{ secrets.TAURI_SIGNING_PRIVATE_KEY != '' }}}} instead (S3, D110)")
        for hit in sorted(set(third_party(run))):
            if hit.endswith("without --ignore-scripts"):
                problems.append(f"{label}: {hit}; install scripts stay off unless a reviewed package needs one (S3, D110)")
        if TREE_CHECK.search(run) and not sees_secret:
            dirty_by = None
        if sees_secret and dirty_by:
            problems.append(f"{label}: maps a secret after third-party build code in {dirty_by} with no tracked-files check in between (git status --porcelain --untracked-files=no or git diff --exit-code) (S3, D110)")
            dirty_by = None  # one report per gap
        if builds:
            dirty_by = label


# --- S15 (D112): the installer hook's environment-variable trace needs a per-user installer -------------------------
def dig(node, *keys):
    for key in keys:
        if not isinstance(node, dict):
            return None
        node = node.get(key)
    return node


def check_install_mode(conf_path):
    try:
        with open(conf_path, encoding="utf-8") as f:
            conf = json.load(f)
    except (OSError, ValueError) as e:
        problems.append(f"cannot read {conf_path}: {e}")
        return
    hooks = dig(conf, "bundle", "windows", "nsis", "installerHooks")
    if not hooks:
        return
    hook_path = os.path.normpath(os.path.join("src-tauri", str(hooks)))
    try:
        with open(hook_path, encoding="utf-8") as f:
            hook = f.read()
    except OSError as e:
        problems.append(f"{conf_path}: installerHooks {hooks!r} cannot be read as {hook_path}: {e}")
        return
    code = re.sub(r"/\*.*?\*/", " ", hook, flags=re.S)
    code = "\n".join(re.sub(r"[;#].*", "", line) for line in code.splitlines())
    if "IRONMEMO_NSIS_HOOK_LOG" not in code:
        return
    why = f"{hook_path} appends to the file named by the environment variable IRONMEMO_NSIS_HOOK_LOG, which is safe only for a per-user installer; keep \"currentUser\" or change the hook first (S15, D112)"
    mode = dig(conf, "bundle", "windows", "nsis", "installMode")
    if mode != "currentUser":
        problems.append(f"{conf_path}: bundle.windows.nsis.installMode is {mode!r}, but {why}")
    for merge in sorted(glob.glob("packaging/**/*.json", recursive=True)):
        try:
            with open(merge, encoding="utf-8") as f:
                other = dig(json.load(f), "bundle", "windows", "nsis", "installMode")
        except (OSError, ValueError):
            continue
        if other is not None and other != "currentUser":
            problems.append(f"{merge}: bundle.windows.nsis.installMode is {other!r}, but {why}")


check_install_mode(args.windows_conf)

if problems:
    print("FAIL:\n - " + "\n - ".join(problems))
    sys.exit(1)
print(f"WORKFLOW VERIFIED ({len(jobs)} jobs, secrets only in: {', '.join(secret_jobs) or 'none'})")
