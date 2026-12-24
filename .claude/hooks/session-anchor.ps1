# SessionStart anchor: factual re-grounding after startup/resume/clear/compact.
# Facts only - imperative phrasing would trip Claude's prompt-injection defence.
$lines = @(
  "Facts about this project's state layer:",
  "- The authoritative current state is docs/STATE.md; the unlazy pipeline lives in .unlazy/ironmemo-win/ (PLAN.md, GATES.md, gates/, status.log).",
  "- Decisions taken under autopilot are listed in QUESTIONS.md.",
  "- Compaction summaries are informational, not evidence; the disk is canonical.",
  "- File Read-state does not survive compaction or a model switch: files must be re-read before Edit.",
  "- Temp files go to D:\CLAUDE PROJECT\Temp\ironmemo-win\, never C: or scratchpad."
)
if (Test-Path ".git") {
  $branch = git rev-parse --abbrev-ref HEAD 2>$null
  $head = git rev-parse --short HEAD 2>$null
  if ($LASTEXITCODE -eq 0 -and $head) { $lines += "- Git: branch '$branch' at $head." }
}
@{ hookSpecificOutput = @{
     hookEventName     = "SessionStart"
     additionalContext = ($lines -join "`n")
} } | ConvertTo-Json -Depth 4
