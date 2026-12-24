"""Record human evidence for a MANUAL gate (no CHECK/EXPECT) in an unlazy ledger.
Usage: python -I scripts/gates/mark-manual.py <ledger.md> <GATE_ID> "<evidence text>"
Refuses to touch runnable gates (those with CHECK:). Preserves CRLF/LF.
"""
import re
import sys

path, gid, evidence = sys.argv[1], sys.argv[2], sys.argv[3]
raw = open(path, "rb").read().decode("utf-8")
nl = "\r\n" if "\r\n" in raw else "\n"
lines = raw.split(nl)
start = None
for i, l in enumerate(lines):
    if re.match(rf"^- \[[ xX]\] {re.escape(gid)}:", l):
        start = i
        break
if start is None:
    sys.exit(f"gate {gid} not found")
end = start + 1
while end < len(lines) and lines[end].startswith("  "):
    end += 1
block = lines[start:end]
if any(b.strip().startswith("CHECK:") for b in block):
    sys.exit(f"gate {gid} is runnable; refusing to write manual evidence")
lines[start] = re.sub(r"^- \[[ xX]\]", "- [x]", lines[start])
ev = evidence.replace("\n", " ").strip()
for j in range(start + 1, end):
    if lines[j].strip().startswith("EVIDENCE:"):
        lines[j] = "  EVIDENCE: " + ev
        break
else:
    lines.insert(end, "  EVIDENCE: " + ev)
open(path, "wb").write(nl.join(lines).encode("utf-8"))
print(f"manual evidence recorded for {gid}")
