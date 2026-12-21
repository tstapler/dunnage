# Run `dunnage watch` on a timer

Check the disk every hour, and act when it passes 80% used. These steps are for a user session (systemd
`--user`). Nothing here is installed for you: you run each command.

`dunnage` is not published yet, so build it from source first:

```bash
cargo install --path crates/cli   # puts `dunnage` in ~/.cargo/bin
```

## What the trigger does

- Under the threshold it exits `0` after one `statvfs` read per filesystem. It does not scan any tree.
- At or over the threshold it prints the plan for the safe kinds (`caches`, `uv`) and the plan for the kinds
  that need your review (`worktrees`, `build-dirs`, `cargo-home`, `bazel`, `plugin`, `docker`,
  `docker-images`), with each plan's `plan-id`.
- It applies only the safe kinds, and only when you pass `--apply-safe`. It never applies a guarded or
  destructive kind: you do that yourself with the printed `--plan-id`.
- After an apply that freed bytes it will not apply again for `--min-interval` (default `6h`); an apply that freed nothing (every row skipped) leaves the next run free to retry. It re-arms when usage falls
  `--hysteresis` points (default `5`) below the threshold. That memory is `watch.json` in the state directory.

## Install the timer

```bash
mkdir -p ~/.config/systemd/user
cp packaging/systemd/dunnage-watch.service packaging/systemd/dunnage-watch.timer ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now dunnage-watch.timer
systemctl --user list-timers dunnage-watch.timer
```

The shipped service only reports. To let it apply the safe kinds, add `--apply-safe` to the `ExecStart` line
(`systemctl --user edit --full dunnage-watch.service`), then `systemctl --user daemon-reload`. In a unit file a
literal `%` is written `%%`.

A user timer stops when you log out unless lingering is on: `loginctl enable-linger "$USER"`.

## Try it by hand first

```bash
dunnage watch --above 1%            # forces "over the threshold": a dry run, deletes nothing
dunnage --json watch --above 80%    # the same decision as one JSON document (see docs/json-schema.md)
```

Top-level flags such as `--json`, `--top` and `--root` go before `watch`. `watch` has its own `--above`,
`--hysteresis`, `--min-interval`, `--apply-safe` and `--path` (repeatable; the default is `/` and your home).

## Read the result

| Where | What | Command |
|---|---|---|
| journal | the report of each run | `journalctl --user -u dunnage-watch.service -n 100` |
| `outcome.jsonl` | one line per run: verdict and bytes | `tail -n 5 ~/.local/state/dunnage/outcome.jsonl` |
| `audit.jsonl` | every deletion, with measured bytes | `dunnage audit verify` |
| `watch.json` | armed or cooling down, time of the last apply | `cat ~/.local/state/dunnage/watch.json` |

The directory is `$XDG_STATE_HOME/dunnage` when that is set. `dunnage audit verify` re-checks each logged
deletion against the reviewed table of allowed roots and exits non-zero if one is outside it.

Exit codes: `0` under the threshold (or back under it after the apply), `10` over it with nothing left to do now
(report only, cooldown, or still over after the apply), `1`/`2`/`3` from the apply itself, `64` usage,
`74` a filesystem could not be read. The unit lists `10` in `SuccessExitStatus`, so a report-only run is not
shown as failed.

## When it is over the threshold and frees nothing

Read the `Needs your review` part of the report, pick what you accept, and run the printed command, for example
`dunnage --apply --kinds bazel --plan-id <id>`. A skipped item says why (`locked`, `in-use`, ...) and is
left alone: `uv` while `~/.cache/uv/.lock` is held or a `uvx` tool is running, `bazel` while a
process is using them. Run again when nothing is.

## Limits

- `uv` cleans the default cache location only. If `UV_CACHE_DIR` or `XDG_CACHE_HOME` points uv elsewhere (a timer's environment often differs from your shell's), the row is skipped instead of pruning a cache nobody checked.
- Every run, including a healthy one, appends a status line to `outcome.jsonl`; `watch.json` is written only after an apply or a re-arm.
- `bazel` cleans only the disk and repository caches listed in the README. Bazel output bases are hash-named
  and the delete engine's allowed-root rules cannot express that, so use `bazel clean --expunge` for those.
- `~/.stapler-squad/worktrees` and `~/.aimee` are deliberately not cleaned.
- The percentage is that of the whole filesystem, as `df` shows it. On overlayfs (container and dev-workspace
  roots) directories and the regular files inside them can report different `st_dev` values, so `du -x`
  undercounts there. `watch` reads `statvfs` and the walker compares `st_dev` for directories only, so neither is
  affected; if `du -x` and `df` disagree on such a host, trust `df`. `--path` must be a directory.
- The units pass `systemd-analyze verify --user` apart from the binary path, which only exists after `cargo install`. They were not installed, enabled or run on a host by the author of this change.
