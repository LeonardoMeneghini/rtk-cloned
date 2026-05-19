# CodeBuddy Code Hook

This directory contains RTK integration files for [CodeBuddy Code](https://cnb.cool/codebuddy/codebuddy-code).

## How it works

RTK installs a `PreToolUse` hook into `~/.codebuddy/settings.json`. When CodeBuddy Code
runs a Bash tool, the hook intercepts the command and rewrites it to use `rtk`, reducing
LLM token consumption by 60-90%.

## Setup

```bash
rtk init -g --agent codebuddy
```

## Files

- `rtk-awareness.md` — Slim RTK awareness instructions written to `~/.codebuddy/CODEBUDDY.md`

## Hook format

CodeBuddy Code uses the same `PreToolUse` JSON protocol as Claude Code:

```json
{
  "tool_name": "Bash",
  "tool_input": { "command": "git status" }
}
```

The hook responds with:

```json
{
  "hookSpecificOutput": {
    "hookEventName": "PreToolUse",
    "updatedInput": { "command": "rtk git status" }
  }
}
```
