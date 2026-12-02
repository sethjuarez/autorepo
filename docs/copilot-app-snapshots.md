# Copilot app Project snapshots

`autorepo app` backs up a whole persistent Copilot app Project and restores it into another app home. It is built for demo machines: curate a real Project once, then reset a demo home to it in one command.

The implementation is `crates/autorepo-copilot-app`. It depends on SQLite and the file system only, not on packs or GitHub-write code, so it can ship as a standalone binary later.

## What a snapshot holds

`autorepo app backup <PROJECT_OR_SESSION_ID> --out <DIR>` reads the source home (default `~\.copilot`) read-only. It captures:

- The root Project session, its child sessions and chats, and the links between them.
- Chat history and checkpoints (`session-state\<id>\…`, `session-store.db` rows).
- Library files, open canvases, and automations.
- PR and needs-input chips, and worktree branch info.

The snapshot is a directory with `manifest.json`, the rows (`rows\*.json`), and the copied files (`files\…`). It holds full transcripts, so treat it as private. Never commit a snapshot.

`autorepo app inspect <DIR>` lists the sessions, titles, turn counts, automations, and transforms applied.

## Curate once: `transform`

```powershell
autorepo app transform .\snapshots\waypoint --rules .\docs\examples\app-snapshots\ai-tour-act3.rules.yml --out .\snapshots\waypoint-act3
```

Transform writes a new snapshot and never changes its input. Apply it when you build the demo snapshot, not on each reset. The rule ops are listed in the README under "Copilot app Project snapshots".

Don't rewrite the source home path (`C:\Users\<you>\.copilot`) with `replace_text`. Restore needs to find it to remap paths into the target home.

## Restore

```powershell
autorepo app restore .\snapshots\waypoint-act3 --copilot-home C:\Demos\home --dry-run
autorepo app restore .\snapshots\waypoint-act3 --copilot-home C:\Demos\home --yes
```

Each restore makes an independent copy:

- **New ids.** Every session, Project, automation, and canvas id is remapped, so the same snapshot can be restored many times into one home. Both Projects coexist in the sidebar.
- **Paths.** Source home paths are rewritten to the target home. A worktree path that already exists gets a suffix.
- **Automations.** They are restored paused.
- **Cloud ids.** `mc_*` ids are stripped so the copy doesn't claim the original's cloud tasks.
- **Worktrees.** `--materialize-worktrees` (or `autorepo app materialize`) recreates them as real git checkouts on their branches.

Restore refuses, with exit code 3, when:

- The target is the live `~\.copilot` and `--allow-live-copilot-home` isn't set (`LIVE_HOME_REFUSED`).
- The app for that home is running (`APP_RUNNING`).
- The snapshot's `data.db` `user_version` differs from the target's (`SCHEMA_MISMATCH`). Install the same app version on both machines, then retry.
- The target has no `data.db` (`MISSING_DATA_DB`). Launch the app once with `--config-dir <home>` and sign in first.

## Reset a demo home: `reset`

```powershell
autorepo app reset --snapshot .\snapshots\waypoint-act3 --home C:\Demos\home `
  --app "$env:LOCALAPPDATA\Programs\GitHub Copilot\github.exe" --dry-run --json

autorepo app reset --snapshot .\snapshots\waypoint-act3 --home C:\Demos\home `
  --app "$env:LOCALAPPDATA\Programs\GitHub Copilot\github.exe" --force-close --close-timeout 5 --yes --json
```

Reset runs these steps:

1. **Preflight.** It checks everything before touching anything: the snapshot, the home, the schema version, and that `--app` is a real executable. It also finds the running app instances.
2. **close-app.** It closes only processes whose command line has `--config-dir <home>`. It never closes the default-home app (no `--config-dir`), because that would kill every running agent session. If the pid that owns the home (`run\app-owner.pid`) has no matching `--config-dir` on its command line, it refuses with `AMBIGUOUS_INSTANCE` rather than guess. A graceful close that times out fails with `APP_RUNNING` unless `--force-close` is set. The Copilot app (1.6.0) hides to the tray when asked to close, so a graceful close never finishes. Pass `--force-close --close-timeout 5`. Forcing is safe here because the home is replaced from the base anyway.
3. **capture-base.** First reset only: it copies the home to `<home>.reset-base`, skipping `run`, `logs`, and `crash-reports`.
4. **stage → restore → swap.** It copies the base to a staging folder next to the home, restores the snapshot into staging, then swaps staging into place. `webview2` is carried over from the current home. If anything fails before the swap, the old home stays intact.
5. **launch.** It runs `<app> --config-dir <home>`.
6. **wait-ready.** Ready means the app wrote fresh `run\app-owner.pid` and `run\ws.port` files after launch, and the owner pid is alive. That happens once the app's local server is up, usually within 2 seconds; the window paints a moment later. It fails with `READY_TIMEOUT` after `--ready-timeout` seconds (default 120), or with `APP_EXITED` if the app exits first.

The launched app is fully detached: it gets null stdio, its own process group, and none of autorepo's handles. A caller reading stdout to EOF gets EOF as soon as autorepo exits.

The result data is `{ dryRun, home, base, actions, pid, version, dbVersion, readyMs, closedPids, restore }`.

Reset is idempotent because every run starts from the same base. The base holds whatever the home held at the first reset. To change it (for example after signing in again), close the app and delete `<home>.reset-base`.

Measured on the real Waypoint Project (23 sessions, 28,506 files, 20 worktrees):

| Step | Time |
| --- | --- |
| `backup` | 35 s |
| `transform` with `ai-tour-act3.rules.yml` | 72 s |
| `reset --force-close --materialize-worktrees` | about 3 min; ready about 1.7 s after launch |

A second app instance with its own `--config-dir` runs alongside the default-home app. Both stay up, and reset never touches the default one.

CTRL_C and CTRL_BREAK cancel. Before the swap, the staging folder is removed and the home is untouched. The result is `ok:false` with code `CANCELLED` and exit code 130.

## Automation contract

Every `app` command supports `--json`:

```json
{"type":"progress","phase":"restore","pct":40,"message":"restoring rows"}
{"type":"log","level":"info","message":"closed pid 1234"}
{"type":"result","ok":true,"data":{"pid":5678,"home":"C:\\Demos\\home","readyMs":8200}}
```

- stdout holds only NDJSON, with exactly one `result` line, always last. Human text goes to stderr.
- Commands never prompt. Writes need `--yes`; without it, they fail with `CONFIRMATION_REQUIRED`.
- Usage errors also emit a `result` (`USAGE`) when `--json` is set.

| Exit code | Meaning | Error codes |
| --- | --- | --- |
| 0 | ok | |
| 2 | usage | `USAGE` |
| 3 | precondition failed | `APP_RUNNING`, `LIVE_HOME_REFUSED`, `SCHEMA_MISMATCH`, `MISSING_DATA_DB`, `TARGET_EXISTS`, `SESSION_EXISTS`, `AMBIGUOUS_INSTANCE`, `CONFIRMATION_REQUIRED`, `NOT_FOUND`, `NOT_EXECUTABLE` |
| 4 | runtime failure | `READY_TIMEOUT`, `APP_EXITED`, `RUNTIME_ERROR` |
| 130 | cancelled | `CANCELLED` |

## AI Tour runbook

The story has three acts:

- **Act 1 (live).** A fresh Project, prompted with "build a contract-policy agent", finishes in about three minutes.
- **Act 2.** The Snipsy fast-forward clip.
- **Act 3, "a week later".** A restored, curated Waypoint Project whose first root message is the Act 1 prompt, so it reads as the same Project grown up.

Build the Act 3 snapshot once, on the machine that owns the real Project:

```powershell
autorepo app backup <WAYPOINT_PROJECT_ID> --out C:\Demos\snapshots\waypoint
autorepo app transform C:\Demos\snapshots\waypoint `
  --rules .\docs\examples\app-snapshots\ai-tour-act3.rules.yml `
  --out C:\Demos\snapshots\waypoint-act3
autorepo app inspect C:\Demos\snapshots\waypoint-act3
```

Edit `ai-tour-act3.rules.yml` so its `replace_first_user_message` text matches the Act 1 prompt character for character, and its `rename_project` title matches what the app names the Act 1 Project.

On each demo machine:

1. Install the same Copilot app version the snapshot was built with. Restore checks the schema version.
2. Create the demo home once: launch `github.exe --config-dir C:\Demos\home` and sign in. Then close it.
3. Before each show, run `autorepo app reset … --yes` (or let Snipsy run it with `--json`). The app comes back up on the demo home with the Act 3 Project in the sidebar.
4. Run Act 1 live in the same app window. The new Project appears next to the restored one, so no restart is needed on stage.

## Safety

- Backup only reads the source home.
- Restore and reset target isolated homes. The live `~\.copilot` needs an explicit flag, and reset never closes the default-home app.
- On Windows, `github.exe --config-dir <home>` still writes a little state under `~\.copilot\ep`.
- Snapshots and demo homes hold transcripts and, once signed in, auth state. Keep them out of repositories and delete test homes when you're done.
- Pack `app_snapshot` warmup items only print these commands; `autorepo warm` never writes app state.
