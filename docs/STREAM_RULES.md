# Stream Rules

Stream rules watch model output as it streams in and take an action when a
pattern matches. They live in two optional JSON files:

- Global: `~/.jcode/stream-rules.json`
- Project-local: `.jcode/stream-rules.json` (loaded after global, so project
  rules can supplement or override)

Persisted per-rule state (cooldown timestamps, total fire counts) is stored in
`~/.jcode/stream-rules-state.json` automatically.

## Rule DSL

```json
{
  "rules": [
    {
      "name": "warn-on-secrets",
      "pattern": "sk-[A-Za-z0-9]{20,}",
      "inject": "Do not print API keys. Replace it with a placeholder.",
      "match_on": "delta",
      "action": "inject",
      "once_per_turn": true,
      "cooldown_secs": 60,
      "severity": "error"
    },
    {
      "name": "sanitize-paths",
      "pattern": "/Users/([a-z]+)/",
      "action": "replace",
      "replacement": "~/$1/"
    },
    {
      "name": "refuse-destructive",
      "pattern": "rm -rf /",
      "action": "stop",
      "stop_message": "Refusing to describe destructive commands."
    }
  ]
}
```

### Fields

| Field | Default | Meaning |
|---|---|---|
| `name` | required | Unique rule name (used for once-per-turn and cooldown tracking) |
| `pattern` | required | Regex matched against the selected output portion |
| `inject` | `""` | System reminder injected for `action: "inject"` |
| `match_on` | `"buffer"` | What to test: `"buffer"` (all output since the last turn retry), `"delta"` (only text appended since the previous check), `"line"` (only the last line) |
| `action` | `"inject"` | `"inject"` (reminder + retry turn), `"replace"` (rewrite matched text in the buffered output and continue streaming), `"stop"` (halt the turn) |
| `replacement` | `""` | Replacement text for `action: "replace"` |
| `stop_message` | `""` | Message surfaced for `action: "stop"` |
| `once_per_turn` | `false` | Fire at most once per turn |
| `cooldown_secs` | `0` | Minimum seconds between fires; persisted across turns and restarts |
| `max_fires_per_turn` | `0` | Max fires per turn; `0` is unlimited |
| `enabled` | `true` | Set to `false` to disable a rule without deleting it |
| `severity` | `"warning"` | `"warning"` or `"error"` |

### Capture groups

`inject`, `replacement`, and `stop_message` templates can reference regex
capture groups as `$1`, `$2`, ... They are expanded from the matched text.

### Actions

- **inject**: sets a system reminder, clears the buffered output, and retries
  the turn so the model can correct itself.
- **replace**: substitutes the matched region inside the buffered output with
  `replacement` and keeps streaming. No retry.
- **stop**: halts the turn with `stop_message` surfaced to the caller.

## Backward compatibility

Files written for the original format (`name`, `pattern`, `inject`,
`once_per_turn`, `severity`) keep working unchanged; every new field has a
default that preserves the legacy `inject` behavior.
