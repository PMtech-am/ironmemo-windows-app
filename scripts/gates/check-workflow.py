#!/usr/bin/env python3
"""Gate oracle: structural checks of .github/workflows/release-windows.yml (no network, no GitHub calls).

Usage:
  python -I scripts/gates/check-workflow.py [path] [--windows-conf PATH] [--root-lock PATH] [--root-package PATH]
                                            [--requirements-dir DIR]
      Prints "WORKFLOW VERIFIED (<n> jobs, secrets only in: sign)" and exits 0 only when every rule holds; otherwise
      prints "FAIL:" with one "[RULE] message" line per problem and exits 1.
  python -I scripts/gates/check-workflow.py --controls scripts/gates/fixtures/workflow-controls
      Runs every control workflow (*.yml) of that folder. Each one starts with header comments:
        # control: <what the copy breaks>
        # expect: <RULE> [<RULE> ...]        or   # expect: pass   (the baseline)
        # oracle-args: <options>             (optional; for example --root-lock <fixture>)
      A control holds when the oracle reports exactly the expected set of rules, and a baseline when it reports
      none. The older negative control scripts/gates/fixtures/workflow-secrets-in-build-steps.yml must still fail with
      the S3 rules. Prints "WORKFLOW CONTROLS FAILED AS REQUIRED (<n> of <n>)" and exits 0 only when all of that holds.

Rules (founder answer 36 and decision D110; security reviews S3 and S15, decision D112):
  WORKFLOW_FILE     the file is YAML with a jobs mapping; steps and their with: are mappings.
  TRIGGERS          only workflow_dispatch (no inputs) and push of tags v*; nothing else (no pull_request_target).
  PERMISSIONS       top level exactly contents: read; a job may lower it; only publish may write, and only contents.
  RUNNER            every job runs on windows-latest (GitHub-hosted, a fresh VM per job).
  ACTION_PINNED     every uses: is owner/repo@<40-hex commit SHA> with a "# vX.Y.Z" comment.
  CHECKOUT_CREDENTIALS  actions/checkout always with persist-credentials: false.
  NO_CACHE          no cache actions and no package cache in setup-* (setup-node: package-manager-cache: false).
  PIP_HASHES        pip install only with --require-hashes, --only-binary :all: and -r <file>, no package arguments.
  PIP_REQUIREMENTS  that file lies under .github/ (--requirements-dir), pins name==version with --hash=sha256 lines.
  NPM_LOCKFILE      npm installs only as npm ci --ignore-scripts; no npx, pnpm, yarn or bun.
  ROOT_LOCKFILE     the root package-lock.json holds only @tauri-apps/cli and its platform packages (registry
                    tarballs, sha512 integrity, no install script) and package.json has no install, prepare,
                    pretauri or posttauri script; so `npm ci --ignore-scripts` in the sign job gets only the Tauri CLI.
  JOB_LAYOUT        jobs build, sign and publish exist (checks and signing-tools may); sign needs build.
  SECRETS_OUTSIDE_SIGN  no job but sign references the secrets context, not even `secrets.X != ''`; no workflow env
                    with secrets; no `secrets: inherit`.
  GITHUB_TOKEN_OUTSIDE_PUBLISH  github.token only in publish; secrets.GITHUB_TOKEN nowhere.
  SIGN_ENVIRONMENT  sign runs in the Environment release-windows; no other job names an environment.
  SIGN_ON_TAGS_ONLY sign's if has the top-level conjunct startsWith(github.ref, 'refs/tags/v') and no top-level ||.
  SIGN_BUILDS_CODE  sign compiles and installs nothing but the Tauri CLI: only checkout, setup-node, download-artifact
                    and upload-artifact; no cargo, no npm but `npm ci --ignore-scripts` (root) and
                    `npm run tauri bundle`, no npx/pnpm/yarn/bun/pip (repository scripts it runs are read too).
  ARTIFACT_BY_ID    download-artifact only by artifact-ids from needs.<job>.outputs.<x>, where <x> is the
                    artifact-id output of an upload-artifact step of that job; no name, pattern, run-id, token;
                    digest-mismatch stays error; every upload-artifact step has an id.
  POST_BUNDLE_SIGNING  signing happens only inside the one `tauri bundle` step of sign (with --config from
                    ci-signing.ps1 -Method, without --no-sign); no step of sign runs signtool, `tauri signer`,
                    Set-AuthenticodeSignature or another signer. So the app exe is signed before it is bundled and
                    the updater .sig files cover the final signed installers.
  SIGNED_SET_VERIFIED  sign runs ci-signing.ps1 -Verify after tauri bundle and writes SHA256SUMS.txt, both before it
                    uploads the signed set; its output "signed" comes from that upload.
  PUBLISH_ONLY_SIGNED  publish needs only sign, runs only if needs.sign.outputs.signed == 'true' on release tags,
                    downloads only sign's artifact, uses no other action, checks SHA256SUMS.txt and the Authenticode
                    signatures before `gh release create --draft --verify-tag`.
  UNSIGNED_MARKED   build bundles with --no-sign, marks the set (_UNSIGNED, UNSIGNED-README.txt, SHA256SUMS.txt) and
                    uploads it under a name ending in -unsigned.
  SECRET_IN_SCRIPT  secrets reach steps only through env: never inside run: or an action's with:.
  SECRET_LITERAL    an env entry named like a signing secret gets its value from that secret, never a literal.
  S3_BUILD_SECRET   a step that runs third-party build code sees no secret value (secrets.* or github.token in its
                    step, job or workflow env, or in its run script). Third-party build code: cargo
                    install/build/run/test/check/clippy/doc, npm ci or install without --ignore-scripts, npm
                    run/exec/test/start (except `npm run tauri bundle`), npx, pnpm, yarn; also inside a repository
                    PowerShell, shell or batch script that the step names.
  S3_BOTH_METHODS   no step maps the secrets of both signing methods (AZURE_* and WINDOWS_CERTIFICATE_*), nor the
                    whole secrets context.
  S3_UPDATER_IN_PREP  a step that runs packaging/nsis/ci-signing.ps1 gets no updater key (only a true/false test).
  S3_TREE_CHECK     in a job, a tracked-files check (git status --porcelain or git diff --exit-code) runs before the
                    first step that maps a secret value, and after every earlier step with third-party build code.
  REQUIRED_STEPS    tests, format and IPC gates, the credential scan, this oracle, tauri build --no-bundle, makeappx,
                    the silent-install test.
  S15_INSTALL_MODE  while the NSIS hook named by bundle.windows.nsis.installerHooks reads IRONMEMO_NSIS_HOOK_LOG,
                    bundle.windows.nsis.installMode in src-tauri/tauri.windows.conf.json is exactly "currentUser" and
                    no merge config under packaging/ sets another mode (--windows-conf checks another copy;
                    installerHooks still resolves against src-tauri/).
A `secrets.X != ''` (or == '') test yields true/false and does not count as a secret value for the S3 rules.
"""
import argparse
import glob
import json
import os
import re
import shlex
import sys

import yaml

WORKFLOW = ".github/workflows/release-windows.yml"
ENVIRONMENT = "release-windows"
REQUIRED_JOBS = ("build", "sign", "publish")
OPTIONAL_JOBS = ("checks", "signing-tools")
SIGN_ACTIONS = {"actions/checkout", "actions/setup-node", "actions/download-artifact", "actions/upload-artifact"}
TAG_GUARD = "startsWith(github.ref,'refs/tags/v')"
SIGNED_GUARD = "needs.sign.outputs.signed=='true'"
LEGACY_FIXTURE = "workflow-secrets-in-build-steps.yml"
LEGACY_RULES = {"S3_BUILD_SECRET", "S3_BOTH_METHODS", "S3_UPDATER_IN_PREP", "S3_TREE_CHECK"}

EXPR = re.compile(r"\$\{\{(.*?)\}\}", re.S)
SECRET_NAME = r"secrets\.[A-Za-z_][A-Za-z0-9_]*"
EMPTY_TEST = re.compile(rf"{SECRET_NAME}\s*[!=]=\s*''|''\s*[!=]=\s*{SECRET_NAME}")
SECRETS_CONTEXT = re.compile(r"\bsecrets\b")
SECRET_VALUE = re.compile(r"\bsecrets\b|\bgithub\.token\b")
TOKEN = re.compile(r"\bgithub\.token\b|\bsecrets\.GITHUB_TOKEN\b")
UPDATER_VALUE = re.compile(r"\bsecrets\.TAURI_SIGNING_PRIVATE_KEY(?:_PASSWORD)?\b|\bsecrets\b(?!\.)")
UPDATER_NAMES = {"TAURI_SIGNING_PRIVATE_KEY", "TAURI_SIGNING_PRIVATE_KEY_PASSWORD"}
AZURE_SECRETS = {"AZURE_TENANT_ID", "AZURE_CLIENT_ID", "AZURE_CLIENT_SECRET"}
PFX_SECRETS = {"WINDOWS_CERTIFICATE_PFX_BASE64", "WINDOWS_CERTIFICATE_PASSWORD"}
SECRET_ENV_NAMES = UPDATER_NAMES | AZURE_SECRETS | PFX_SECRETS
TREE_CHECK = re.compile(r"\bgit\b(?=[^\n]*\bstatus\b)(?=[^\n]*--porcelain)|\bgit\b(?=[^\n]*\bdiff\b)(?=[^\n]*--(?:exit-code|quiet)\b)")
SCRIPT_REF = re.compile(r"[\w.\\/-]+\.(?:ps1|psm1|sh|cmd|bat)\b")
PIN = re.compile(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+(?:/[A-Za-z0-9_./-]+)?@[0-9a-f]{40}$")
USES_LINE = re.compile(r"^\s*(?:-\s+)?uses:\s*['\"]?([^'\"\s#]+)['\"]?\s*(?:#\s*(\S+))?")
SIGNERS = re.compile(r"\b(signtool|AzureSignTool|jsign|osslsigncode|minisign|rsign|Set-AuthenticodeSignature)\b|\btauri\s+signer\b", re.I)
VALUE_OPTIONS = {"--prefix", "-C", "--workspace", "-w", "--config", "-Z", "--color", "--manifest-path"}
CARGO_BUILDS = {"install", "build", "b", "run", "r", "test", "t", "check", "c", "clippy", "bench", "doc", "d", "rustc", "tauri"}
NPM_INSTALLS = {"ci", "install", "i", "add", "rebuild", "rb", "update", "up", "install-test", "it", "install-ci-test", "cit"}
NPM_SCRIPTS = {"run", "run-script", "exec", "x", "test", "t", "start", "restart", "stop"}
NPM_OTHER_TREES = ("--prefix", "-C", "--workspace", "-w", "--workspaces", "--include-workspace-root")
PIP_VALUE_OPTIONS = {
    "-r", "--requirement", "-c", "--constraint", "-e", "--editable", "-i", "--index-url", "--extra-index-url",
    "-f", "--find-links", "--only-binary", "--no-binary", "-t", "--target", "--prefix", "--root", "--platform",
    "--python-version", "--implementation", "--abi", "--progress-bar", "--log", "--cache-dir", "--src",
    "--upgrade-strategy", "--config-settings", "--report", "--python", "--retries", "--timeout", "--exists-action",
    "--trusted-host", "--cert", "--client-cert", "--proxy", "--keyring-provider", "--use-feature", "--use-deprecated",
    "--root-user-action",
}
REQUIREMENT = re.compile(r"[A-Za-z0-9][A-Za-z0-9._-]*==[A-Za-z0-9.+!_-]+")
HASH = re.compile(r"--hash=sha256:[0-9a-f]{64}")


# --- small helpers -------------------------------------------------------------------------------------------------
def mapping(node):
    """node when it is a mapping, else an empty one (env: may be an expression string; malformed input stays quiet
    here and fails the rule that needs the mapping)."""
    return node if isinstance(node, dict) else {}


def expressions(node, key=None):
    """Every ${{ }} expression inside node; an `if:` value without ${{ }} is an expression as a whole."""
    out = []
    if isinstance(node, dict):
        for k, v in node.items():
            out.extend(expressions(v, k))
    elif isinstance(node, list):
        for v in node:
            out.extend(expressions(v, key))
    elif isinstance(node, str):
        found = EXPR.findall(node)
        if found:
            out.extend(found)
        elif key == "if":
            out.append(node)
    return out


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


def code_only(script):
    """The script without PowerShell block comments and # or // line comments."""
    script = re.sub(r"<#.*?#>", " ", script, flags=re.S)
    return "\n".join(re.sub(r"(?:^|\s)(?:#|//).*", "", line) for line in script.splitlines())


def commands(script):
    """Token lists of the commands in a shell or PowerShell script; comments are dropped."""
    out = []
    for line in code_only(script).splitlines():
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


def ignores_scripts(toks):
    return any(t in ("--ignore-scripts", "--ignore-scripts=true") for t in toks)


def third_party(script):
    """Commands in script that run third-party build code (see S3_BUILD_SECRET)."""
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
                if sub in NPM_INSTALLS and not ignores_scripts(toks[i + 1:]):
                    hits.append(f"npm {sub} without --ignore-scripts")
                elif sub in NPM_SCRIPTS and not (sub in ("run", "run-script") and rest[:2] == ["tauri", "bundle"]):
                    hits.append(" ".join(["npm", sub] + (rest[:2] if rest[:1] == ["tauri"] else rest[:1])))
            elif name in ("npx", "pnpm", "yarn", "bun", "bunx"):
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


def needs_of(job):
    n = job.get("needs") or []
    return [n] if isinstance(n, str) else [str(x) for x in n]


def action(step):
    return str(step.get("uses") or "").split("@")[0]


def run_of(step):
    return str(step.get("run") or "")


def conjuncts(condition):
    """Top-level && parts of an expression (whitespace removed, one pair of wrapping parentheses dropped) and whether
    a top-level || exists."""
    text = str(condition or "").strip()
    m = re.fullmatch(r"\$\{\{(.*)\}\}", text, re.S)
    if m:
        text = m.group(1)
    parts, buf, depth, quote, top_or, i = [], "", 0, False, False, 0
    while i < len(text):
        c = text[i]
        if quote:
            buf += c
            quote = c != "'"
        elif c == "'":
            quote = True
            buf += c
        elif c == "(":
            depth += 1
            buf += c
        elif c == ")":
            depth -= 1
            buf += c
        elif depth == 0 and text.startswith("&&", i):
            parts.append(buf)
            buf = ""
            i += 2
            continue
        elif depth == 0 and text.startswith("||", i):
            top_or = True
            buf += "||"
            i += 2
            continue
        else:
            buf += c
        i += 1
    parts.append(buf)
    norm = []
    for p in parts:
        p = re.sub(r"\s+", "", p)
        if p.startswith("(") and p.endswith(")") and p.count("(") == p.count(")"):
            p = p[1:-1]
        norm.append(p)
    return norm, top_or


def dig(node, *keys):
    for key in keys:
        if not isinstance(node, dict):
            return None
        node = node.get(key)
    return node


# --- the checks ----------------------------------------------------------------------------------------------------
class Report:
    def __init__(self):
        self.problems = []

    def add(self, rule, message):
        self.problems.append((rule, message))

    def rules(self):
        return {rule for rule, _ in self.problems}


def check_triggers(doc, r):
    on = doc.get("on", doc.get(True))  # PyYAML reads the key `on` as boolean True
    if not isinstance(on, dict):
        r.add("TRIGGERS", "on: must be a mapping with workflow_dispatch and push.tags")
        return
    keys = {str(k) for k in on}
    if keys != {"workflow_dispatch", "push"}:
        r.add("TRIGGERS", f"triggers must be exactly workflow_dispatch and push (tags v*), got {sorted(keys)}")
    if on.get("workflow_dispatch") not in (None, {}):
        r.add("TRIGGERS", "workflow_dispatch takes no inputs (an input would reach the scripts)")
    push = on.get("push")
    if "push" in on:
        tags = push.get("tags") if isinstance(push, dict) else None
        tags = [tags] if isinstance(tags, str) else tags
        if not isinstance(push, dict) or set(push) != {"tags"} or not tags or "v*" not in tags or any(not str(t).startswith("v") for t in tags):
            r.add("TRIGGERS", "push must list only tags, with 'v*' among them (no branches, no paths)")


def check_permissions(doc, jobs, r):
    top = doc.get("permissions")
    if top != {"contents": "read"}:
        r.add("PERMISSIONS", f"top-level permissions must be exactly contents: read (got {top!r})")
    for name, job in jobs.items():
        perms = job.get("permissions")
        if perms is None:
            continue
        if not isinstance(perms, dict):
            r.add("PERMISSIONS", f"job {name}: permissions {perms!r}; list the scopes")
            continue
        for scope, level in perms.items():
            if level in ("read", "none") or (name == "publish" and scope == "contents" and level == "write"):
                continue
            r.add("PERMISSIONS", f"job {name}: permissions {scope}: {level}; only publish may write, and only contents")


def check_runners(jobs, r):
    for name, job in jobs.items():
        if job.get("runs-on") != "windows-latest":
            r.add("RUNNER", f"job {name}: runs-on must be windows-latest (got {job.get('runs-on')!r})")


def check_actions(text, jobs, r):
    for n, line in enumerate(text.splitlines(), 1):
        m = USES_LINE.match(line)
        if not m:
            continue
        ref, comment = m.group(1), m.group(2)
        if not PIN.match(ref):
            r.add("ACTION_PINNED", f"line {n}: {ref} is not pinned to a full 40-hex commit SHA")
        elif not comment or not re.fullmatch(r"v\d+(?:\.\d+)*", comment):
            r.add("ACTION_PINNED", f"line {n}: {ref} needs its version comment (# vX.Y.Z)")
    for name, job in jobs.items():
        refs = [job.get("uses")] + [s.get("uses") for s in job.get("steps") or []]
        for ref in refs:
            if ref is not None and not PIN.match(str(ref)):
                r.add("ACTION_PINNED", f"job {name}: {ref} is not pinned to a full 40-hex commit SHA")
        for i, step in enumerate(job.get("steps") or []):
            label = f"job {name} step {i}"
            w = step.get("with") or {}
            if action(step) == "actions/checkout" and w.get("persist-credentials") not in (False, "false"):
                r.add("CHECKOUT_CREDENTIALS", f"{label}: actions/checkout without persist-credentials: false keeps the token in .git/config")
            if "cache" in action(step).lower():
                r.add("NO_CACHE", f"{label}: {action(step)}; caches written by another ref could feed a release build")
            if action(step) == "actions/setup-node" and w.get("package-manager-cache") not in (False, "false"):
                r.add("NO_CACHE", f"{label}: actions/setup-node needs package-manager-cache: false")
            if action(step).startswith("actions/setup-") and ("cache" in w or "cache-dependency-path" in w):
                r.add("NO_CACHE", f"{label}: {action(step)} with a package cache")


def pip_installs(script):
    """Argument lists of the pip installs in script (pip, pip3, python/py -m pip)."""
    found = []
    for toks in commands(script):
        for i, tok in enumerate(toks):
            name = tool(tok)
            if name in ("pip", "pip3") and toks[i + 1:i + 2] == ["install"]:
                found.append(toks[i + 2:])
                break
            if name in ("python", "python3", "py"):
                rest = toks[i + 1:]
                j = 0
                while j < len(rest) and rest[j].startswith("-") and rest[j] != "-m":
                    j += 1
                if rest[j:j + 3] == ["-m", "pip", "install"]:
                    found.append(rest[j + 3:])
                    break
    return found


def pip_arguments(args):
    reqs, positional, flags, only_binary, i = [], [], set(), [], 0
    while i < len(args):
        a = args[i]
        if a.startswith("--") and "=" in a:
            key, value = a.split("=", 1)
            flags.add(key)
            reqs += [value] if key == "--requirement" else []
            only_binary += [value] if key == "--only-binary" else []
            i += 1
        elif a in PIP_VALUE_OPTIONS:
            value = args[i + 1] if i + 1 < len(args) else ""
            flags.add(a)
            reqs += [value] if a in ("-r", "--requirement") else []
            only_binary += [value] if a == "--only-binary" else []
            i += 2
        elif a.startswith("-"):
            flags.add(a)
            i += 1
        else:
            positional.append(a)
            i += 1
    return reqs, positional, flags, only_binary


def check_requirements_file(path, requirements_dir, label, r):
    norm = os.path.normpath(path).replace("\\", "/")
    root = os.path.normpath(requirements_dir).replace("\\", "/").rstrip("/") + "/"
    if os.path.isabs(path) or not norm.startswith(root):
        r.add("PIP_REQUIREMENTS", f"{label}: requirements file {path} does not lie under {root}")
    try:
        with open(norm, encoding="utf-8") as f:
            text = f.read()
    except OSError as e:
        r.add("PIP_REQUIREMENTS", f"{label}: cannot read {path}: {e}")
        return
    logical = re.sub(r"\\\r?\n", " ", text)
    count = 0
    for line in logical.splitlines():
        line = re.sub(r"(?:^|\s)#.*", "", line).strip()
        if not line:
            continue
        toks = line.split()
        if not REQUIREMENT.fullmatch(toks[0]):
            r.add("PIP_REQUIREMENTS", f"{label}: {path}: '{toks[0]}' is not a name==version pin (no options, URLs or includes)")
            continue
        count += 1
        hashes = [t for t in toks[1:] if HASH.fullmatch(t)]
        others = [t for t in toks[1:] if not HASH.fullmatch(t)]
        if not hashes or others:
            r.add("PIP_REQUIREMENTS", f"{label}: {path}: {toks[0]} needs --hash=sha256:<64 hex> entries and nothing else")
    if count == 0:
        r.add("PIP_REQUIREMENTS", f"{label}: {path} pins no package")


def check_installs(jobs, requirements_dir, r):
    for name, job in jobs.items():
        for i, step in enumerate(job.get("steps") or []):
            label = f"job {name} step {i} ({step.get('name') or step.get('uses') or 'unnamed'})"
            run = run_of(step)
            for args in pip_installs(run):
                reqs, positional, flags, only_binary = pip_arguments(args)
                if "--require-hashes" not in flags or not reqs or positional or ":all:" not in only_binary:
                    r.add("PIP_HASHES", f"{label}: pip install must use --require-hashes, --only-binary :all: and -r <file> with no package arguments (got {' '.join(args)})")
                for req in reqs:
                    check_requirements_file(req, requirements_dir, label, r)
            for toks in commands(with_scripts(run)):
                for k, tok in enumerate(toks):
                    t = tool(tok)
                    if t == "npm":
                        sub, _ = subcommand(toks, k)
                        if sub in NPM_INSTALLS:
                            command = " ".join(toks[k:])
                            if sub != "ci":
                                r.add("NPM_LOCKFILE", f"{label}: `{command}`; only npm ci installs exactly the lockfile")
                            if not ignores_scripts(toks[k + 1:]):
                                r.add("NPM_LOCKFILE", f"{label}: `{command}` without --ignore-scripts; install scripts stay off unless a reviewed package needs one (D110)")
                    elif t in ("npx", "pnpm", "yarn", "bun", "bunx"):
                        r.add("NPM_LOCKFILE", f"{label}: {t} fetches or runs packages outside the lockfiles")


def check_root_lockfile(lock_path, package_path, r):
    try:
        with open(lock_path, encoding="utf-8") as f:
            lock = json.load(f)
        with open(package_path, encoding="utf-8") as f:
            package = json.load(f)
    except (OSError, ValueError) as e:
        r.add("ROOT_LOCKFILE", f"cannot read {lock_path} or {package_path}: {e}")
        return
    packages = lock.get("packages")
    if not isinstance(packages, dict) or int(lock.get("lockfileVersion") or 0) < 2:
        r.add("ROOT_LOCKFILE", f"{lock_path}: lockfileVersion 2 or 3 with a packages map expected")
        return
    root = packages.get("") or {}
    declared = root.get("devDependencies") or {}
    version = str(declared.get("@tauri-apps/cli", ""))
    if root.get("dependencies") or set(declared) != {"@tauri-apps/cli"} or not re.fullmatch(r"\d+\.\d+\.\d+", version):
        r.add("ROOT_LOCKFILE", f"{lock_path}: the root manifest must declare only the devDependency @tauri-apps/cli at an exact version")
    for key, meta in packages.items():
        if key == "":
            continue
        if not re.fullmatch(r"node_modules/@tauri-apps/cli(?:-[a-z0-9-]+)?", key):
            r.add("ROOT_LOCKFILE", f"{lock_path} holds {key}; the sign job installs this lockfile and may get only the Tauri CLI")
            continue
        if meta.get("hasInstallScript"):
            r.add("ROOT_LOCKFILE", f"{lock_path}: {key} has an install script")
        if not str(meta.get("integrity", "")).startswith("sha512-") or not str(meta.get("resolved", "")).startswith("https://registry.npmjs.org/"):
            r.add("ROOT_LOCKFILE", f"{lock_path}: {key} needs a registry.npmjs.org tarball with sha512 integrity")
        if key == "node_modules/@tauri-apps/cli" and str(meta.get("version")) != version:
            r.add("ROOT_LOCKFILE", f"{lock_path}: @tauri-apps/cli is locked at {meta.get('version')}, declared {version}")
    scripts = package.get("scripts") or {}
    for hook in ("preinstall", "install", "postinstall", "prepare", "preprepare", "postprepare", "pretauri", "posttauri"):
        if hook in scripts:
            r.add("ROOT_LOCKFILE", f"{package_path}: script {hook} would run around npm ci or npm run tauri")
    if scripts.get("tauri") != "tauri":
        r.add("ROOT_LOCKFILE", f"{package_path}: script tauri must be exactly \"tauri\" (npm run tauri bundle runs only the CLI)")
    if package.get("dependencies") or (package.get("devDependencies") or {}) != declared:
        r.add("ROOT_LOCKFILE", f"{package_path}: dependencies differ from the root entry of {lock_path}")


def check_layout_and_secrets(doc, jobs, r):
    for name in REQUIRED_JOBS:
        if name not in jobs:
            r.add("JOB_LAYOUT", f"job {name} is missing")
    for name in jobs:
        if name not in REQUIRED_JOBS + OPTIONAL_JOBS:
            r.add("JOB_LAYOUT", f"unknown job {name}; review it into this oracle first")
    if "sign" in jobs and "build" not in needs_of(jobs["sign"]):
        r.add("JOB_LAYOUT", "job sign must need build: it signs the app exe that build compiled")

    if any(SECRETS_CONTEXT.search(e) for e in expressions(doc.get("env"))):
        r.add("SECRETS_OUTSIDE_SIGN", "the workflow env maps secrets, so every job would get them")
    if any(TOKEN.search(e) for e in expressions(doc.get("env"))):
        r.add("GITHUB_TOKEN_OUTSIDE_PUBLISH", "the workflow env maps the GitHub token")
    secret_jobs = []
    for name, job in jobs.items():
        refs = sorted({m for e in expressions(job) for m in re.findall(r"\bsecrets(?:\.[A-Za-z_][A-Za-z0-9_]*)?", e)})
        if job.get("secrets") is not None:
            refs.append("secrets: inherit")
        if refs:
            secret_jobs.append(name)
            if name != "sign":
                r.add("SECRETS_OUTSIDE_SIGN", f"job {name} references {', '.join(refs)}; only the job sign may see the secrets context")
        if name != "publish" and any(TOKEN.search(e) for e in expressions(job)):
            r.add("GITHUB_TOKEN_OUTSIDE_PUBLISH", f"job {name} uses the GitHub token; only publish may")
        if name == "publish" and any(re.search(r"\bsecrets\.GITHUB_TOKEN\b", e) for e in expressions(job)):
            r.add("GITHUB_TOKEN_OUTSIDE_PUBLISH", "job publish: use github.token, not secrets.GITHUB_TOKEN")
        env = job.get("environment")
        if name != "sign" and env is not None:
            r.add("SIGN_ENVIRONMENT", f"job {name} names an environment; only sign may (its secrets and approvals belong to signing)")
        for i, step in enumerate(job.get("steps") or []):
            label = f"job {name} step {i} ({step.get('name') or step.get('uses') or 'unnamed'})"
            if carries(run_of(step), SECRETS_CONTEXT) or any(SECRETS_CONTEXT.search(e) for e in expressions(step.get("with"))):
                r.add("SECRET_IN_SCRIPT", f"{label}: a secret expression inside run: or with:; secrets reach steps only through env")
            for key, value in mapping(step.get("env")).items():
                if str(key) in SECRET_ENV_NAMES and not re.search(rf"\bsecrets\.{re.escape(str(key))}\b", " ".join(EXPR.findall(str(value)))):
                    r.add("SECRET_LITERAL", f"{label}: env {key} does not come from secrets.{key}")
    sign = jobs.get("sign")
    if sign is not None:
        env = sign.get("environment")
        env_name = env.get("name") if isinstance(env, dict) else env
        if env_name != ENVIRONMENT:
            r.add("SIGN_ENVIRONMENT", f"job sign must run in the GitHub Environment {ENVIRONMENT} (required reviewers, deployment tag policy), got {env_name!r}")
        parts, top_or = conjuncts(sign.get("if"))
        if top_or:
            r.add("SIGN_ON_TAGS_ONLY", "job sign: a top-level || in its if can run it outside release tags")
        if TAG_GUARD not in parts:
            r.add("SIGN_ON_TAGS_ONLY", "job sign: its if needs the top-level conjunct startsWith(github.ref, 'refs/tags/v')")
    return secret_jobs


def check_sign_job(jobs, r):
    sign = jobs.get("sign")
    if sign is None:
        return
    steps = sign.get("steps") or []
    for i, step in enumerate(steps):
        label = f"job sign step {i} ({step.get('name') or step.get('uses') or 'unnamed'})"
        if step.get("uses") and action(step) not in SIGN_ACTIONS:
            r.add("SIGN_BUILDS_CODE", f"{label}: action {action(step)} is not one the sign job may run ({', '.join(sorted(SIGN_ACTIONS))})")
        for toks in commands(with_scripts(run_of(step))):
            for k, tok in enumerate(toks):
                t = tool(tok)
                hit = None
                if t == "cargo":
                    hit = "cargo " + subcommand(toks, k)[0]
                elif t == "npm":
                    sub, rest = subcommand(toks, k)
                    after = toks[k + 1:]
                    if sub == "ci":
                        if any(a in NPM_OTHER_TREES or a.startswith(("--prefix=", "--workspace=")) for a in after):
                            hit = "npm ci of another tree than the root lockfile"
                    elif sub in ("run", "run-script"):
                        if rest[:2] != ["tauri", "bundle"]:
                            hit = " ".join(["npm", sub] + rest[:2])
                    else:
                        hit = f"npm {sub}"
                elif t == "tauri" and subcommand(toks, k)[0] not in ("bundle", ""):
                    hit = "tauri " + subcommand(toks, k)[0]
                elif t in ("npx", "pnpm", "yarn", "bun", "bunx", "pip", "pip3", "msbuild", "dotnet"):
                    hit = t
                if hit:
                    r.add("SIGN_BUILDS_CODE", f"{label}: {hit}; the sign job compiles nothing and installs only the Tauri CLI")
        code = code_only(run_of(step))
        m = SIGNERS.search(code)
        if m:
            r.add("POST_BUNDLE_SIGNING", f"{label}: signs files itself ({m.group(0)}); signing happens only inside tauri bundle, so the app exe is signed before bundling and the .sig files cover the final bytes")
    bundles = [i for i, s in enumerate(steps) if re.search(r"\btauri\s+bundle\b", code_only(run_of(s)))]
    verify = [i for i, s in enumerate(steps) if re.search(r"ci-signing\.ps1\b[^\n]*\s-Verify\b", run_of(s))]
    uploads = [i for i, s in enumerate(steps) if action(s) == "actions/upload-artifact"]
    sums = [i for i, s in enumerate(steps) if "SHA256SUMS.txt" in run_of(s) and "Get-FileHash" in run_of(s)]
    bundle = bundles[0] if len(bundles) == 1 else None
    if bundle is None:
        r.add("POST_BUNDLE_SIGNING", f"job sign must run tauri bundle in exactly one step (found {len(bundles)}): signing happens inside it")
    else:
        run = run_of(steps[bundle])
        if "--no-sign" in run:
            r.add("POST_BUNDLE_SIGNING", "job sign bundles with --no-sign: nothing would be signed")
        if not re.search(r"--config\b", run):
            r.add("POST_BUNDLE_SIGNING", "job sign: tauri bundle needs --config with the merge-config of ci-signing.ps1 -Method")
        if not any(re.search(r"ci-signing\.ps1\b[^\n]*\s-Method\b", run_of(s)) for s in steps[:bundle]):
            r.add("POST_BUNDLE_SIGNING", "job sign: no ci-signing.ps1 -Method step before tauri bundle")
    if not verify:
        r.add("SIGNED_SET_VERIFIED", "job sign never runs ci-signing.ps1 -Verify on the signed bundle")
    if not uploads:
        r.add("SIGNED_SET_VERIFIED", "job sign uploads no signed set")
    if verify and bundle is not None and min(verify) < bundle:
        r.add("SIGNED_SET_VERIFIED", "job sign: ci-signing.ps1 -Verify must run after tauri bundle")
    if verify and uploads and min(verify) > min(uploads):
        r.add("SIGNED_SET_VERIFIED", "job sign: ci-signing.ps1 -Verify must run before the upload")
    if uploads and (not sums or min(sums) > min(uploads)):
        r.add("SIGNED_SET_VERIFIED", "job sign: SHA256SUMS.txt must be written before the upload")
    if verify and (carries(steps[verify[0]].get("env"), SECRET_VALUE) or any(carries(v, SECRET_VALUE) for v in mapping(steps[verify[0]].get("env")).values())):
        r.add("SIGNED_SET_VERIFIED", "job sign: the -Verify step must not see a secret")
    upload_ids = {str(steps[i].get("id")) for i in uploads if steps[i].get("id")}
    signed = str(mapping(sign.get("outputs")).get("signed", ""))
    m = re.search(r"\bsteps\.([A-Za-z0-9_-]+)\.outputs\.artifact-id\b", signed)
    if not m or m.group(1) not in upload_ids:
        r.add("SIGNED_SET_VERIFIED", "job sign: output signed must come from the artifact-id of its signed-set upload")


def check_artifacts(jobs, r):
    for name, job in jobs.items():
        own_needs = needs_of(job)
        for i, step in enumerate(job.get("steps") or []):
            label = f"job {name} step {i} ({step.get('name') or step.get('uses') or 'unnamed'})"
            w = step.get("with") or {}
            if action(step) == "actions/upload-artifact" and not step.get("id"):
                r.add("ARTIFACT_BY_ID", f"{label}: an upload needs an id, so that its artifact-id can be handed over")
            if action(step) != "actions/download-artifact":
                continue
            bad = [k for k in ("name", "pattern", "github-token", "run-id", "repository", "merge-multiple", "skip-decompress") if k in w]
            if bad:
                r.add("ARTIFACT_BY_ID", f"{label}: downloads with {', '.join(bad)}; only artifact-ids from needs.<job>.outputs")
            if w.get("digest-mismatch") not in (None, "error"):
                r.add("ARTIFACT_BY_ID", f"{label}: digest-mismatch must stay error")
            m = re.fullmatch(r"\$\{\{\s*needs\.([A-Za-z0-9_-]+)\.outputs\.([A-Za-z0-9_-]+)\s*\}\}", str(w.get("artifact-ids", "")).strip())
            if not m:
                r.add("ARTIFACT_BY_ID", f"{label}: artifact-ids must be one needs.<job>.outputs.<id> expression")
                continue
            producer, output = m.group(1), m.group(2)
            if producer not in own_needs or producer not in jobs:
                r.add("ARTIFACT_BY_ID", f"{label}: artifact-ids comes from job {producer}, which this job does not need")
                continue
            source = str(mapping(jobs[producer].get("outputs")).get(output, ""))
            sm = re.fullmatch(r"\$\{\{\s*steps\.([A-Za-z0-9_-]+)\.outputs\.artifact-id\s*\}\}", source.strip())
            ups = {str(s.get("id")) for s in jobs[producer].get("steps") or [] if action(s) == "actions/upload-artifact"}
            if not sm or sm.group(1) not in ups:
                r.add("ARTIFACT_BY_ID", f"{label}: needs.{producer}.outputs.{output} is not the artifact-id of an upload-artifact step of {producer}")


def check_publish(jobs, r):
    pub = jobs.get("publish")
    if pub is None:
        return
    if needs_of(pub) != ["sign"]:
        r.add("PUBLISH_ONLY_SIGNED", f"job publish must need only sign (got {needs_of(pub)})")
    parts, top_or = conjuncts(pub.get("if"))
    if top_or or SIGNED_GUARD not in parts or TAG_GUARD not in parts:
        r.add("PUBLISH_ONLY_SIGNED", "job publish: its if needs the top-level conjuncts needs.sign.outputs.signed == 'true' and startsWith(github.ref, 'refs/tags/v'), and no top-level ||")
    steps = pub.get("steps") or []
    downloads = [s for s in steps if action(s) == "actions/download-artifact"]
    if not downloads:
        r.add("PUBLISH_ONLY_SIGNED", "job publish downloads nothing from sign")
    for s in downloads:
        if not re.search(r"\bneeds\.sign\.outputs\.", str((s.get("with") or {}).get("artifact-ids", ""))):
            r.add("PUBLISH_ONLY_SIGNED", "job publish downloads an artifact that the sign job did not hand over")
    for s in steps:
        if s.get("uses") and action(s) != "actions/download-artifact":
            r.add("PUBLISH_ONLY_SIGNED", f"job publish runs the action {action(s)}; it only downloads the signed set and releases it")
    checks = [i for i, s in enumerate(steps) if all(t in run_of(s) for t in ("SHA256SUMS.txt", "Get-FileHash", "Get-AuthenticodeSignature"))]
    releases = [i for i, s in enumerate(steps) if re.search(r"\bgh\s+release\s+create\b", code_only(run_of(s)))]
    if not releases:
        r.add("PUBLISH_ONLY_SIGNED", "job publish never runs gh release create")
    else:
        run = code_only(run_of(steps[releases[0]]))
        if "--draft" not in run or "--verify-tag" not in run:
            r.add("PUBLISH_ONLY_SIGNED", "job publish: gh release create needs --draft (a person publishes) and --verify-tag")
        if not checks or min(checks) > releases[0]:
            r.add("PUBLISH_ONLY_SIGNED", "job publish must check SHA256SUMS.txt and the Authenticode signatures before the release")


def check_unsigned(jobs, r):
    build = jobs.get("build")
    if build is None:
        return
    steps = build.get("steps") or []
    for i, s in enumerate(steps):
        if re.search(r"\btauri\s+bundle\b", code_only(run_of(s))) and "--no-sign" not in run_of(s):
            r.add("UNSIGNED_MARKED", f"job build step {i}: tauri bundle without --no-sign")
    marks = [i for i, s in enumerate(steps) if all(t in run_of(s) for t in ("_UNSIGNED", "UNSIGNED-README.txt", "SHA256SUMS.txt"))]
    uploads = [i for i, s in enumerate(steps) if action(s) == "actions/upload-artifact" and str((s.get("with") or {}).get("name", "")).rstrip().endswith("-unsigned")]
    if not marks:
        r.add("UNSIGNED_MARKED", "job build never marks its set (_UNSIGNED file names, UNSIGNED-README.txt, SHA256SUMS.txt)")
    if not uploads:
        r.add("UNSIGNED_MARKED", "job build uploads no artifact whose name ends in -unsigned")
    if marks and uploads and min(marks) > max(uploads):
        r.add("UNSIGNED_MARKED", "job build uploads before it marks the set")


def check_s3(doc, jobs, r):
    for name, job in jobs.items():
        dirty_by = None  # last step with third-party build code since the last tracked-files check
        checked = False
        for i, step in enumerate(job.get("steps") or []):
            label = f"job {name} step {i} ({step.get('name') or step.get('uses') or 'unnamed'})"
            env = env_layers(doc.get("env"), job.get("env"), step.get("env"))
            run = run_of(step)
            secret_env = sorted(k for k, v in env.items() if carries(v, SECRET_VALUE))
            sees_secret = bool(secret_env) or carries(run, SECRET_VALUE)
            maps_secret = any(carries(v, SECRETS_CONTEXT) for v in env.values()) or carries(run, SECRETS_CONTEXT)
            builds = sorted(set(third_party(with_scripts(run)))) if run else []
            if sees_secret and builds:
                r.add("S3_BUILD_SECRET", f"{label}: runs third-party build code ({', '.join(builds)}) while it sees secrets ({', '.join(secret_env) or 'in its run script'}) (D110)")
            mapped = set(secret_names(run)).union(*(secret_names(v) for v in env.values()))
            if "*" in mapped or (mapped & AZURE_SECRETS and mapped & PFX_SECRETS):
                r.add("S3_BOTH_METHODS", f"{label}: maps the secrets of both signing methods or the whole secrets context ({', '.join(sorted(mapped))}) (D110)")
            if re.search(r"ci-signing\.ps1", run):
                bad = sorted(k for k, v in env.items() if k in UPDATER_NAMES or carries(v, UPDATER_VALUE))
                if carries(run, UPDATER_VALUE):
                    bad.append("its run script")
                if bad:
                    r.add("S3_UPDATER_IN_PREP", f"{label}: the signing preparation gets the updater key ({', '.join(bad)}); map HAS_UPDATER_KEY: ${{{{ secrets.TAURI_SIGNING_PRIVATE_KEY != '' }}}} instead (D110)")
            if TREE_CHECK.search(run) and not maps_secret:
                dirty_by = None
                checked = True
            if maps_secret and not checked:
                r.add("S3_TREE_CHECK", f"{label}: maps a secret value, but no tracked-files check (git status --porcelain --untracked-files=no or git diff --exit-code) ran before it in this job (D110)")
                checked = True  # one report per job
                dirty_by = None
            elif maps_secret and dirty_by:
                r.add("S3_TREE_CHECK", f"{label}: maps a secret value after third-party build code in {dirty_by} with no tracked-files check in between (D110)")
                dirty_by = None  # one report per gap
            if builds:
                dirty_by = label


def check_required(jobs, r):
    def runs(job_name):
        pool = [jobs[job_name]] if job_name in jobs else list(jobs.values())
        return "\n".join(run_of(s) for job in pool for s in job.get("steps") or [])

    for job_name, needle, why in [
        ("checks", "cargo test --workspace --locked", "workspace tests"),
        ("checks", "check-fmt.mjs", "format gate (D49)"),
        ("checks", "check-ipc-sync.mjs", "IPC contract gate"),
        ("checks", "scan-secrets.mjs", "credential scan"),
        ("checks", "check-workflow.py", "this oracle"),
        ("build", "tauri build", "compile"),
        ("build", "--no-bundle", "compile once without bundling"),
        ("build", "makeappx", "MSIX packaging"),
        ("build", "silent-install-test.ps1", "silent install smoke test"),
    ]:
        if needle not in runs(job_name):
            r.add("REQUIRED_STEPS", f"no step of {job_name} runs {needle!r} ({why})")


def check_install_mode(conf_path, r):
    try:
        with open(conf_path, encoding="utf-8") as f:
            conf = json.load(f)
    except (OSError, ValueError) as e:
        r.add("S15_INSTALL_MODE", f"cannot read {conf_path}: {e}")
        return
    hooks = dig(conf, "bundle", "windows", "nsis", "installerHooks")
    if not hooks:
        return
    hook_path = os.path.normpath(os.path.join("src-tauri", str(hooks)))
    try:
        with open(hook_path, encoding="utf-8") as f:
            hook = f.read()
    except OSError as e:
        r.add("S15_INSTALL_MODE", f"{conf_path}: installerHooks {hooks!r} cannot be read as {hook_path}: {e}")
        return
    code = re.sub(r"/\*.*?\*/", " ", hook, flags=re.S)
    code = "\n".join(re.sub(r"[;#].*", "", line) for line in code.splitlines())
    if "IRONMEMO_NSIS_HOOK_LOG" not in code:
        return
    why = f"{hook_path} appends to the file named by the environment variable IRONMEMO_NSIS_HOOK_LOG, which is safe only for a per-user installer; keep \"currentUser\" or change the hook first (D112)"
    mode = dig(conf, "bundle", "windows", "nsis", "installMode")
    if mode != "currentUser":
        r.add("S15_INSTALL_MODE", f"{conf_path}: bundle.windows.nsis.installMode is {mode!r}, but {why}")
    for merge in sorted(glob.glob("packaging/**/*.json", recursive=True)):
        try:
            with open(merge, encoding="utf-8") as f:
                other = dig(json.load(f), "bundle", "windows", "nsis", "installMode")
        except (OSError, ValueError):
            continue
        if other is not None and other != "currentUser":
            r.add("S15_INSTALL_MODE", f"{merge}: bundle.windows.nsis.installMode is {other!r}, but {why}")


def verify(path, windows_conf, root_lock, root_package, requirements_dir):
    """Runs every rule on one workflow file; returns (report, job count, jobs that reference secrets)."""
    r = Report()
    try:
        with open(path, encoding="utf-8") as f:
            text = f.read()
        doc = yaml.safe_load(text)
    except (OSError, yaml.YAMLError) as e:
        r.add("WORKFLOW_FILE", f"cannot read {path} as YAML: {e}")
        return r, 0, []
    if not isinstance(doc, dict):
        r.add("WORKFLOW_FILE", f"{path} is not a mapping")
        return r, 0, []
    jobs = doc.get("jobs") if isinstance(doc.get("jobs"), dict) else {}
    jobs = {str(k): (v if isinstance(v, dict) else {}) for k, v in jobs.items()}
    for name, job in jobs.items():
        steps = job.get("steps") if isinstance(job.get("steps"), list) else []
        if any(not isinstance(s, dict) for s in steps):
            r.add("WORKFLOW_FILE", f"job {name}: a step is not a mapping")
        job["steps"] = [s for s in steps if isinstance(s, dict)]
        for i, step in enumerate(job["steps"]):
            if "with" in step and not isinstance(step["with"], dict):
                r.add("WORKFLOW_FILE", f"job {name} step {i}: with: is not a mapping")
                step["with"] = {}
    check_triggers(doc, r)
    check_permissions(doc, jobs, r)
    check_runners(jobs, r)
    check_actions(text, jobs, r)
    check_installs(jobs, requirements_dir, r)
    check_root_lockfile(root_lock, root_package, r)
    secret_jobs = check_layout_and_secrets(doc, jobs, r)
    check_sign_job(jobs, r)
    check_artifacts(jobs, r)
    check_publish(jobs, r)
    check_unsigned(jobs, r)
    check_s3(doc, jobs, r)
    check_required(jobs, r)
    check_install_mode(windows_conf, r)
    return r, len(jobs), secret_jobs


# --- command line --------------------------------------------------------------------------------------------------
def parser():
    ap = argparse.ArgumentParser(description="Structural checks of the release workflow (see the module docstring).")
    ap.add_argument("path", nargs="?", default=WORKFLOW)
    ap.add_argument("--windows-conf", default="src-tauri/tauri.windows.conf.json")
    ap.add_argument("--root-lock", default="package-lock.json")
    ap.add_argument("--root-package", default="package.json")
    ap.add_argument("--requirements-dir", default=".github")
    ap.add_argument("--controls", metavar="DIR", help="run the control workflows of DIR instead")
    return ap


def run_with(args):
    return verify(args.path, args.windows_conf, args.root_lock, args.root_package, args.requirements_dir)


def header(path):
    """The control's header comments: (description, expected rules or None for pass, extra oracle arguments)."""
    fields = {}
    with open(path, encoding="utf-8") as f:
        for line in f:
            m = re.match(r"#\s*(control|expect|oracle-args):\s*(.*?)\s*$", line)
            if m:
                fields[m.group(1)] = m.group(2)
            elif not line.startswith("#"):
                break
    expect = fields.get("expect", "")
    expected = None if expect == "pass" else set(expect.split())
    return fields.get("control", ""), expected, shlex.split(fields.get("oracle-args", ""))


def run_controls(folder):
    files = sorted(glob.glob(os.path.join(folder, "*.yml")))
    lines, failures, baselines, controls, held = [], [], 0, 0, 0
    for path in files:
        name = os.path.basename(path)
        what, expected, extra = header(path)
        if expected is not None and not expected:
            failures.append(f"{name}: no '# expect:' header")
            continue
        report, _, _ = run_with(parser().parse_args([path] + extra))
        got = report.rules()
        if expected is None:
            baselines += 1
            if got:
                failures.append(f"{name}: the baseline must pass, but the oracle reports {', '.join(sorted(got))}: " + "; ".join(f"[{a}] {b}" for a, b in report.problems))
            else:
                lines.append(f"BASELINE PASSES ({name})")
            continue
        controls += 1
        if got == expected:
            held += 1
            lines.append(f"CONTROL {name}: failed as required with {', '.join(sorted(got))} ({what})")
        else:
            failures.append(f"{name}: expected {', '.join(sorted(expected))}, got {', '.join(sorted(got)) or 'no failure'} ({what}): " + "; ".join(f"[{a}] {b}" for a, b in report.problems))
    legacy = os.path.join(os.path.dirname(os.path.normpath(folder)), LEGACY_FIXTURE)
    if os.path.isfile(legacy):
        report, _, _ = run_with(parser().parse_args([legacy]))
        missing = LEGACY_RULES - report.rules()
        if missing:
            failures.append(f"{LEGACY_FIXTURE}: the older negative control no longer fails with {', '.join(sorted(missing))}")
        else:
            lines.append(f"LEGACY CONTROL {LEGACY_FIXTURE}: still fails with {', '.join(sorted(LEGACY_RULES))} (and {len(report.rules() - LEGACY_RULES)} newer rules)")
    else:
        lines.append(f"LEGACY CONTROL {LEGACY_FIXTURE}: not found, skipped")
    if baselines == 0:
        failures.append("no baseline (# expect: pass) in the folder")
    for line in lines:
        print(line)
    if failures or controls == 0:
        print("FAIL:\n - " + "\n - ".join(failures or ["no control workflows found"]))
        print(f"WORKFLOW CONTROLS NOT AS REQUIRED ({held} of {controls})")
        return 1
    print(f"WORKFLOW CONTROLS FAILED AS REQUIRED ({held} of {controls})")
    return 0


def main():
    args = parser().parse_args()
    if args.controls:
        return run_controls(args.controls)
    report, count, secret_jobs = run_with(args)
    if report.problems:
        print("FAIL:\n - " + "\n - ".join(f"[{rule}] {message}" for rule, message in report.problems))
        return 1
    print(f"WORKFLOW VERIFIED ({count} jobs, secrets only in: {', '.join(secret_jobs) or 'none'})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
