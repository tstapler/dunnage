# Add a cache kind with a plugin

Teach dunnage about a cache of your own without changing the repository. A plugin is one TOML file; dunnage
reads it on every run. This is for caches that only you have, such as a work tool's download directory.

## Write the file

Put one file per kind in `$XDG_CONFIG_HOME/dunnage/kinds.d/` (default `~/.config/dunnage/kinds.d/`):

```toml
# ~/.config/dunnage/kinds.d/my-tool.toml
id = "my-tool"
roots = ["~/.cache/my-tool/downloads"]
busy_processes = ["my-tool"]          # optional: skip while a process with this name runs
lock_file = "~/.cache/my-tool/.lock"  # optional: skip while another process holds this flock
```

Then make the directory and file private to you, or dunnage refuses them:

```bash
mkdir -p ~/.config/dunnage/kinds.d && chmod 700 ~/.config/dunnage/kinds.d
chmod 600 ~/.config/dunnage/kinds.d/my-tool.toml
```

## Use it

```bash
dunnage --kinds plugin                       # dry run: every plugin root, labelled plugin:my-tool
dunnage --apply --kinds plugin               # delete them (a guarded kind needs no --plan-id)
```

All plugin kinds sit behind one selector, `plugin`. Each row is labelled `plugin:<id>`, and the plan prints a note
naming the file the row came from. Roots are removed by the same delete engine as a built-in cache: by file
descriptor, refusing links and other filesystems, under the run lock, with measured freed bytes and an audit record.

`dunnage watch` lists plugin roots in its review plan and never applies them.

## What a plugin cannot do

- `tier` may be left out or written `"guarded"`. `"safe"` and `"destructive"` are refused, so a plugin is never
  applied by `watch --apply-safe` and always has to be named in `--kinds`.
- `id` is 1 to 32 characters of `a-z 0-9 - _` and may not be a built-in id (`caches`, `uv`, `bazel`, `plugin`, ...)
  or another plugin's id.
- Each root is an exact directory, written `~/...` or as an absolute path, with no `..` and no `.`. It must be at
  least two levels below your home (so not `$HOME`, and not a folder directly in it), must not be or hold a path
  that dunnage protects (`~/.ssh`, `~/.gnupg`, dunnage's own config, state and cache directories), must not hold a
  built-in cache root, and no part of it may be a symbolic link. A link swapped in after the file was read is
  caught again just before each delete.
- The file must be a regular file owned by you, not writable by group or others, and so must the `kinds.d`
  directory. Anything else is ignored.

## When a file is refused

A refused file never stops the run. It appears as a `Notes:` line (`plugin file <path>: <why>; ignored, nothing
in it was used`) and, under `--json`, in `plugin_errors[]` (see [json-schema.md](../json-schema.md)). The other
files still load.

## Audit

`dunnage audit verify` judges a logged plugin removal against the plugin files that load when you run it, the way
it uses the roots in `config.toml`. If you delete or break the file, an older removal of that root is reported as
outside the allowed roots. The reviewed table in `ci/allowed-roots.txt` is compiled in and a plugin cannot add to it.

## Limits

- `--kinds plugin` names every plugin at once; there is no way to select one plugin by id. Leave a plugin's file out of `kinds.d` to stop it being listed.
- The audit record carries the selector `plugin` and the path, not the plugin file's name; the dry-run note names the file.
