# Crash Recovery

## Tab / content crash

Isolated mode: Content Process death is detected by `ContentProcessManager`.
The Browser stays up, marks affected tabs, respawns with backoff, and restores
those tabs. Repeated crashes trip a crash-loop lock until the user retries.

In-process mode: a Servo WebView crash is handled inside the Browser Process.
Recovery is recreate + navigate. This is resilience, not isolation.

UI: crashed tab keeps URL / title; other tabs stay open.

## Hang

A watchdog thread watches heartbeats from the UI/engine loop.

```
healthy → no progress → suspected → confirmed hang
  → mark session dirty
  → recover if the main thread returns
  → else process exit → restore from checkpoint
```

If the entire process is frozen, userland cannot unwind Servo. Recovery is
exit + session restore. Slow pages are not treated as hangs; thresholds stay
conservative.

## Browser crash / kill

```
startup
  → running.lock present? → unclean exit
  → load session.json
  → restore tabs, order, active tab, window geometry, profile
```

Minimum restored: tab URLs, order, active tab, window geometry, profile id.

## Session files

```
<profile>/
├── session.json
├── session.json.tmp
└── running.lock
```

Writes: encode → write tmp → fsync → rename. Checkpoints on tab create/close,
navigate, switch, periodic timer, and clean shutdown.

Never store passwords or cookies in session JSON.

| Event | running.lock | session |
|-------|--------------|---------|
| Start | create / replace | load prior |
| Clean exit | remove | final checkpoint |
| Crash / kill | left behind | last checkpoint used |

`window.lock` stops two windows from opening the same profile. A stale lock
from a dead pid is reused. See also [CONTAINERS.md](CONTAINERS.md).
