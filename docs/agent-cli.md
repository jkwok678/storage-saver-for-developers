# Storage Saver Read-Only CLI (`storage-saver`)

The `storage-saver` CLI lets humans and coding agents inspect developer disk usage and explain individual paths using the same classification and safety rules as the Storage Saver desktop app.

The project lives at [jkwok678/storage-saver-for-developers](https://github.com/jkwok678/storage-saver-for-developers). From a checkout, run the CLI with `cargo run -p storage-saver-cli -- …`.

## Why It Is Strictly Read-Only

The CLI **never deletes, trashes, moves, or modifies files**. Destructive subcommands (`trash`, `delete`, `rm`, `remove`, `clean`) are explicitly rejected with exit code `2`.

Separating inspection from deletion prevents automated agents from accidentally removing active sessions, uncommitted Git worktrees, transcripts, or credentials. Review findings first, then delete approved items manually in the Storage Saver desktop app (or run safe non-`--force` Git commands yourself).

## Privacy

The CLI inspects filesystem metadata and tool directory structure only. It never reads or prints transcript contents, prompt text, session titles, or credentials.

## Build and Run

```sh
# Build the CLI binary only (no GUI dependencies required)
cargo build --release -p storage-saver-cli

# Run directly with cargo
cargo run -p storage-saver-cli -- scan --json
cargo run -p storage-saver-cli -- explain ~/.claude/cache --json
```

## Commands and Examples

### `storage-saver scan [OPTIONS]`

Runs the developer cleanup scan across temp files, project artifacts, package caches, and AI tools.

```sh
# Human-readable summary
storage-saver scan

# Machine-readable JSON
storage-saver scan --json

# Filter by kind and owner (repeatable or comma-separated)
storage-saver scan --json --kind scratch,worktree --tool claude,codex
storage-saver scan --json --kind deps --kind build --tool project

# Only list items whose branch is merged or whose remote branch is gone
storage-saver scan --merged --json

# Scan an extra project root and customize thresholds
storage-saver scan --json --root ~/Code --old-session-days 14 --min-bytes 5242880
```

Options:
- `--json`: emit pretty-printed JSON.
- `--merged`: only show items whose `evidence.merged_into` is set or `evidence.upstream_gone` is `true`.
- `--kind <KIND>`: `worktree`, `deps`, `build`, `scratch`, `cache`, `history`, `temp`, `protected`.
- `--tool <TOOL>`: `claude`, `codex`, `antigravity`, `opencode`, `cursor`, `t3`, `pi`, `xcode`, `android`, `flutter`, `huggingface`, `ollama`, `jetbrains`, `project`, `system`.
- `--root <DIR>`: add an extra project root to scan (repeatable).
- `--old-session-days <N>`: override age threshold for old sessions (default: `30`).
- `--min-bytes <N>`: override minimum size in bytes for temp entries (default: `1048576` / 1 MiB).

### `storage-saver explain <PATH> [--json]`

Explains a single path directly without running a full disk scan. Leading `~/` and relative paths are resolved automatically. Missing paths still return a structured explanation with `"exists": false` and exit code `0`.

```sh
# Human-readable summary
storage-saver explain ~/Code/my-app/target

# Machine-readable JSON
storage-saver explain ~/.codex/worktrees/my-feature --json
```

## JSON Field Reference

### `explain --json` (`PathExplanation`)

| Field | Type | Meaning |
| --- | --- | --- |
| `path` | `string` | Evaluated path. |
| `exists` | `bool` | Whether the path exists on disk. |
| `verdict` | `string` | Safety verdict: `safe`, `review`, `command`, `in_use`, or `keep`. |
| `kind` | `string` | Category slug: `worktree`, `deps`, `build`, `scratch`, `cache`, `history`, `temp`, `protected`, or `unknown`. |
| `owner` | `string?` | Tool or area that owns the path (`claude`, `codex`, `antigravity`, `opencode`, `cursor`, `t3`, `pi`, `xcode`, `android`, `flutter`, `huggingface`, `ollama`, `jetbrains`, `project`, `system`). |
| `project` | `string?` | Associated project name or decoded path label, if known. |
| `project_exists` | `bool?` | Whether the associated project or main repo still exists. |
| `state` | `string?` | Lifecycle state when known (for example `running`, `recent`, `resumable`, `orphaned`, `locked`). |
| `in_use` | `bool` | Whether an active session or process guard blocks cleanup. |
| `branch` | `string?` | Current Git branch name, when the path is a Git checkout or worktree. |
| `merged_into` | `string?` | Base/target ref the branch is confirmed merged into (for example `origin/main`), if known. |
| `upstream_gone` | `bool?` | Whether the branch's upstream tracking branch has been deleted on the remote. |
| `suggested_action` | `string?` | Scanner-suggested action (for example `delete`, `remove_worktree`, `prune_worktree`, `review`, `keep`). |
| `allocated_bytes` | `number?` | Disk space currently allocated (omitted if unknown or protected). |
| `rebuildable_bytes` | `number` | Bytes that are safely rebuildable (`0` when in use or not safe). |
| `original_file_count` | `number` | Count of loose non-rebuildable files found in a scratch folder. |
| `reasons` | `string[]` | Human-readable evidence explaining the verdict. |
| `safe_parts` | `string[]` | Rebuildable subdirectories inside a `review` or `command` item. |
| `command` | `string?` | Suggested safe command to run manually (for example `git worktree remove ...` or `pnpm store prune`). |

### `scan --json`

Returns an envelope containing `scanned_at`, `filters` (`kinds`, `tools`, `merged_only`), `count`, `total_allocated_bytes`, `total_reclaimable_bytes`, and `items` (sorted by `allocated_bytes` descending, then `title` ascending). Each item contains `id`, `group`, `verdict`, `kind`, `owner`, `title`, `subtitle`, `explanation`, `path`, `allocated_bytes`, `reclaimable_bytes`, `modified`, `command`, and `evidence` (which may include `branch`, `merged_into`, `upstream_gone`, and `suggested_action`).

## `AGENTS.md` / Coding-Agent Snippet

Paste this snippet into your repository's `AGENTS.md` (or skill instructions for Claude Code, Codex, OpenCode, Cursor, or Antigravity):

```markdown
## Disk Cleanup Inspection (`storage-saver`)

Before recommending cleanup for developer caches, scratch folders, build artifacts, or Git worktrees:

1. Run `storage-saver explain "<path>" --json` for a specific path, or `storage-saver scan --json [--kind ...] [--tool ...]` for a broader survey.
2. Summarize the findings clearly for the user using `verdict`, `kind`, `owner`, `in_use`, `allocated_bytes`, `rebuildable_bytes`, `original_file_count`, `reasons`, `safe_parts`, and `command`.
3. **Never upgrade a safety verdict** (for example, do not treat `review`, `command`, `in_use`, or `keep` as `safe`).
4. **Never delete files yourself** — do not run `rm`, `rmdir`, `trash`, `git clean -fd`, or `git worktree remove --force`.
5. Direct the user to review and delete approved items manually in the **Storage Saver** desktop app, or show the exact safe, non-`--force` command from `command` for the user to run themselves.
```
