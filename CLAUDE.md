# claude-permissions-hook

PreToolUse hook for Claude Code on `Bash|PowerShell`: splits a compound command into parts and checks each one against
`permissions.allow/deny/ask` from the standard settings. Decisions are in
[initial-decisions.md](docs/design/initial-decisions.md); do not overturn them without discussion.

- Communicate with the user in Russian.
- All docs and code comments are in English.
- Discussion and a plan first, then code.
- No commits without an explicit command.
