# Storage Saver

Desktop disk usage analyzer and cleanup assistant for developers, on macOS and Windows.
Built in Rust with [GPUI Kit](https://gpui-kit.com).

It finds ordinary large files and the leftovers coding tools leave behind: Git worktrees,
`node_modules` and `target` folders, package caches, AI tool history, temp sessions, and Docker
images. Files always go through the Trash or Recycle Bin, and protected paths stay blocked. Docker
items are the exception: removing them is permanent.

> [!WARNING]
> Be careful about what you delete. You are responsible for it; see the [disclaimer](#disclaimer).

- **Browse**: folder-by-folder size table with sorting and live directory measurements, for the
  boot disk and any other local drive.
- **Disk Map**: interactive sunburst chart of nested folders and free space.
- **Largest Files**: streaming scan of the largest files. On macOS it covers the drive you are
  viewing, or every drive from This Mac; on Windows it covers every fixed drive.
- **Developer**: temp files, project artifacts, package caches, AI tools, and Docker, each with a
  safety verdict (`safe`, `review`, `command`, `in use`, or `keep`).
- **AI Advisor**: read-only cleanup recommendations from your local Claude Code or Cursor CLI,
  with move-to-Trash / Recycle Bin actions you confirm.
- **CLI**: `storage-saver scan` and `storage-saver explain` use the same developer rules and never
  delete files. See [docs/agent-cli.md](docs/agent-cli.md).

The GitHub repository is
[jkwok678/storage-saver-for-developers](https://github.com/jkwok678/storage-saver-for-developers).
The old `storage-saver` URLs redirect there.

## Download

Published builds are on
[GitHub Releases](https://github.com/jkwok678/storage-saver-for-developers/releases).

| Platform | File |
|---|---|
| macOS on Apple silicon, 12 or later | `Storage-Saver-*-macos-arm64.dmg` |
| Windows 10/11 x64 | `Storage-Saver-*-windows-x64-setup.exe` |

Open the `.dmg` and drag the app to Applications, or run the Windows installer. Both packages are
currently unsigned by Apple or Microsoft, so the first launch may need **Open Anyway** (macOS) or
**More info → Run anyway** (Windows).

## Platforms

Storage Saver runs on macOS 12 or later (Apple silicon) and Windows 10/11 (x64).

Building on Windows needs the Visual Studio Build Tools with the "Desktop development with C++"
workload. On macOS the Command Line Tools are enough; full Xcode is not needed.
`rust-toolchain.toml` pins the Rust version because GPUI needs a recent one.

## Running

```sh
cargo run              # opens the boot disk (macOS) or This PC (Windows)
cargo run -- ~/Code    # opens a folder
```

The interface is in `crates/app`; scanning, the Trash, developer cleanup, and the AI code are in
`crates/core`; the read-only CLI is in `crates/cli`.

The app takes its light or dark look and its date and number formats from the system.

## Read-only CLI for coding agents

`storage-saver` (`crates/cli`) exposes the same classification and safety verdicts without ever
deleting files:

```sh
cargo run -p storage-saver-cli -- scan --json
cargo run -p storage-saver-cli -- explain ~/.claude/cache --json
```

See [docs/agent-cli.md](docs/agent-cli.md) for filtering options, the JSON field reference, and a
copy-pasteable `AGENTS.md` snippet. [AGENTS.md](AGENTS.md) in this repository is the short version
for agents working on Storage Saver itself.

## Packaging

[cargo-packager](https://github.com/crabnebula-dev/cargo-packager) makes the macOS `.app` and `.dmg`
and the Windows installer. Its settings are in `crates/app/Cargo.toml`, which also gives the version.

```sh
cargo install --locked --version 0.11.8 cargo-packager
cargo build --release --locked -p storage-saver-gpui
cargo packager --release -p storage-saver-gpui --formats app,dmg   # macOS
cargo packager --release -p storage-saver-gpui --formats nsis      # Windows
```

The packages are written to `target/release/native`. On macOS, `CI=true` skips the Finder step that
arranges the `.dmg` window. The `.app` needs macOS 12 or later and is only signed ad hoc, and the
Windows installer is unsigned and per user, so both systems warn when a downloaded copy is first
opened.

## Updates

An installed release looks for a newer one when it starts, unless that is turned off in Settings, and
installs it when the user asks. It reads `latest.json` from the latest GitHub release and only accepts
downloads signed with the project's update key. Other builds have no key and never update themselves.

Releases are for macOS on Apple silicon and Windows x64.

### Once, before the first release

The update key is already created. Keep the private key and its password somewhere safe, and out of
the repository. Without them, installed copies can never be updated again.

To sign and notarize the macOS app, also set the secrets `APPLE_SIGNING_IDENTITY`, `APPLE_CERTIFICATE`
(the `.p12` in Base64), `APPLE_CERTIFICATE_PASSWORD`, `APPLE_ID`, `APPLE_PASSWORD` (an app-specific
password) and `APPLE_TEAM_ID`.

### Each release

1. Raise the version in `crates/app/Cargo.toml`, run `cargo check` to update `Cargo.lock`, and merge that.
2. Tag it: `git tag v0.2.0 && git push origin v0.2.0`.
3. `.github/workflows/release.yml` tests, builds and signs it, and makes a draft release.
4. Try the packages from the draft, edit its notes, and publish it. Installed copies now find it.

## Code quality

CI (`.github/workflows/ci.yml`) runs these on macOS and Windows, then builds the packages:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

See [CONTRIBUTING.md](CONTRIBUTING.md) for the crate layout and how to send a change.

## Disclaimer

Be careful about what you delete. Safety verdicts and AI suggestions can be wrong, so check each item
and back up anything important first. Emptying the Trash or Recycle Bin and removing Docker items
cannot be undone.

Storage Saver is provided as is, without warranty of any kind. You are responsible for what you
delete, and to the extent the law allows, its authors are not liable for lost data or any other damage
from using it.

## License

Storage Saver is licensed under the [Apache License 2.0](LICENSE).
