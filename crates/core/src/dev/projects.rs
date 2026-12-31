//! Project artifact and linked Git worktree discovery.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

use crate::platform;
use crate::scan;

use super::types::{
    DevEnv, DevEvidence, DevGroup, DevItem, DevItemKind, DevSafety, DevScanConfig, ReclaimableSize,
};

const MAX_DEPTH: usize = 8;
const GITDIR_READ_LIMIT: u64 = 4096;
const GIT_CMD_TIMEOUT: Duration = Duration::from_millis(1500);
const GIT_STDOUT_LIMIT: usize = 256 * 1024;
const WORKTREE_IN_USE_SECS: u64 = 600;
const INSTALL_IN_USE_SECS: u64 = 60;
const LOCKFILE_MAX_ANCESTORS: usize = 4;

/// Hidden folders inside a project where coding tools put linked worktrees.
const HIDDEN_WORKTREE_DIRS: &[[&str; 2]] = &[
    [".claude", "worktrees"],
    [".codex", "worktrees"],
    [".cursor", "worktrees"],
    [".opencode", "worktrees"],
];

/// Global tool worktree roots under `home`.
const GLOBAL_WORKTREE_ROOTS: &[&[&str]] = &[
    &[".t3", "worktrees"],
    &[".claude", "worktrees"],
    &[".codex", "worktrees"],
    &[".cursor", "worktrees"],
];

/// Lockfiles that prove a `node_modules` directory can be reproducibly reinstalled.
const JS_LOCKFILES: &[&str] = &[
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "bun.lock",
    "bun.lockb",
    "npm-shrinkwrap.json",
];

/// Exact project marker files indicating a parent directory is a buildable project.
const PROJECT_MARKER_FILES: &[&str] = &[
    "package.json",
    "tsconfig.json",
    "Cargo.toml",
    "pyproject.toml",
    "Makefile",
];

/// Prefixed project marker filenames (e.g. `vite.config.ts`).
const PROJECT_MARKER_PREFIXES: &[&str] = &["vite.config.", "next.config.", "webpack.config."];

/// Exact build config files that prove build outputs (`dist`/`build`/`out`) can be rebuilt.
const BUILD_CONFIG_FILES: &[&str] = &[
    "tsconfig.json",
    "Cargo.toml",
    "pyproject.toml",
    "Makefile",
    "vite.config.js",
    "vite.config.ts",
    "vite.config.mjs",
    "vite.config.mts",
    "vite.config.cjs",
    "vite.config.cts",
    "next.config.js",
    "next.config.ts",
    "next.config.mjs",
    "next.config.cjs",
    "next.config.mts",
    "webpack.config.js",
    "webpack.config.ts",
    "webpack.config.cjs",
    "webpack.config.mjs",
    "rollup.config.js",
    "rollup.config.ts",
    "rollup.config.mjs",
    "rollup.config.cjs",
];

/// Top-level folders directly inside `home` that are skipped during project discovery.
const HOME_SKIP_DIRS: &[&str] = &[
    "library",
    ".trash",
    "applications",
    "movies",
    "music",
    "pictures",
    "public",
    "onedrive",
    "dropbox",
    "google drive",
    "icloud drive",
    "box",
    "appdata",
    "cloudstorage",
];

struct WalkRoot {
    path: PathBuf,
    is_home: bool,
}

struct ArtifactSpec {
    rel_parts: &'static [&'static str],
    label: &'static str,
    kind_slug: &'static str,
    subtitle: &'static str,
    explanation: &'static str,
    /// Given the project and the folder, whether the folder really is this artifact.
    proof: fn(&Path, &Path) -> bool,
    rule: ArtifactRule,
}

/// How a proven artifact gets its verdict. The text is the reason shown for it.
enum ArtifactRule {
    Safe(&'static str),
    Review(&'static str),
    /// Only the tool's own command clears it properly.
    Command {
        command: &'static str,
        reason: &'static str,
    },
    /// Safe when Git ignores it.
    GitIgnored,
    /// Safe when Git ignores it and the project has a build script or config.
    BuildOutput,
    NodeModules,
    Pods,
}

const ARTIFACT_SPECS: &[ArtifactSpec] = &[
    ArtifactSpec {
        rel_parts: &["target"],
        label: "target",
        kind_slug: "build",
        subtitle: "Rust build output",
        explanation: "Cargo builds this again automatically. The next build will be slower.",
        proof: has_rust_target_proof,
        rule: ArtifactRule::Safe("Cargo.toml and Cargo build markers present"),
    },
    ArtifactSpec {
        rel_parts: &["node_modules"],
        label: "node_modules",
        kind_slug: "deps",
        subtitle: "JavaScript dependencies",
        explanation: "Installed from your lockfile. If you use pnpm, most of this space may be shared with the pnpm store, so removing it alone may free very little.",
        proof: has_node_modules_proof,
        rule: ArtifactRule::NodeModules,
    },
    ArtifactSpec {
        rel_parts: &[".venv"],
        label: ".venv",
        kind_slug: "deps",
        subtitle: "Python virtual environment",
        explanation: "Can be recreated from your project's dependencies.",
        proof: has_python_venv_proof,
        rule: ArtifactRule::Safe("Python virtual environment (pyvenv.cfg present)"),
    },
    ArtifactSpec {
        rel_parts: &["venv"],
        label: "venv",
        kind_slug: "deps",
        subtitle: "Python virtual environment",
        explanation: "Can be recreated from your project's dependencies.",
        proof: has_python_venv_proof,
        rule: ArtifactRule::Safe("Python virtual environment (pyvenv.cfg present)"),
    },
    ArtifactSpec {
        rel_parts: &[".next"],
        label: ".next",
        kind_slug: "build",
        subtitle: "Next.js build output",
        explanation: "Next.js rebuilds this automatically on the next dev or build run.",
        proof: has_next_proof,
        rule: ArtifactRule::Safe("Next.js build output; rebuilt automatically"),
    },
    ArtifactSpec {
        rel_parts: &[".turbo"],
        label: ".turbo",
        kind_slug: "build",
        subtitle: "Turborepo cache",
        explanation: "Turborepo regenerates this cache as needed.",
        proof: has_turbo_proof,
        rule: ArtifactRule::Safe("Turborepo cache; regenerated automatically"),
    },
    ArtifactSpec {
        rel_parts: &[".mastra", "output"],
        label: ".mastra/output",
        kind_slug: "build",
        subtitle: "Mastra build output",
        explanation: "Mastra regenerates this output on the next build.",
        proof: has_mastra_output_proof,
        rule: ArtifactRule::Safe("Mastra build output; rebuilt automatically"),
    },
    ArtifactSpec {
        rel_parts: &["dist"],
        label: "dist",
        kind_slug: "build",
        subtitle: "Build output",
        explanation: "Build output directory.",
        proof: has_build_output_marker,
        rule: ArtifactRule::BuildOutput,
    },
    ArtifactSpec {
        rel_parts: &["build"],
        label: "build",
        kind_slug: "build",
        subtitle: "Build output",
        explanation: "Build output directory.",
        proof: has_build_output_marker,
        rule: ArtifactRule::BuildOutput,
    },
    ArtifactSpec {
        rel_parts: &["out"],
        label: "out",
        kind_slug: "build",
        subtitle: "Build output",
        explanation: "Build output directory.",
        proof: has_build_output_marker,
        rule: ArtifactRule::BuildOutput,
    },
    ArtifactSpec {
        rel_parts: &[".nuxt"],
        label: ".nuxt",
        kind_slug: "build",
        subtitle: "Nuxt build output",
        explanation: "Nuxt generates this again on the next dev or build run.",
        proof: |project, _| {
            is_real_file(&project.join("package.json"))
                || has_file_starting(project, "nuxt.config.")
        },
        rule: ArtifactRule::Safe("Nuxt build output; rebuilt automatically"),
    },
    ArtifactSpec {
        rel_parts: &[".svelte-kit"],
        label: ".svelte-kit",
        kind_slug: "build",
        subtitle: "SvelteKit build output",
        explanation: "SvelteKit generates this again on the next dev or build run.",
        proof: |project, _| {
            is_real_file(&project.join("package.json"))
                || has_file_starting(project, "svelte.config.")
        },
        rule: ArtifactRule::Safe("SvelteKit build output; rebuilt automatically"),
    },
    ArtifactSpec {
        rel_parts: &[".astro"],
        label: ".astro",
        kind_slug: "build",
        subtitle: "Astro generated files",
        explanation: "Astro generates this again on the next dev or build run.",
        proof: has_astro_proof,
        rule: ArtifactRule::Safe("Astro generated files; rebuilt automatically"),
    },
    ArtifactSpec {
        rel_parts: &[".parcel-cache"],
        label: ".parcel-cache",
        kind_slug: "build",
        subtitle: "Parcel cache",
        explanation: "Parcel builds this cache again. The next build will be slower.",
        proof: |project, _| is_real_file(&project.join("package.json")),
        rule: ArtifactRule::Safe("Parcel cache; regenerated automatically"),
    },
    ArtifactSpec {
        rel_parts: &[".angular", "cache"],
        label: ".angular/cache",
        kind_slug: "build",
        subtitle: "Angular build cache",
        explanation: "Angular builds this cache again. The next build will be slower.",
        proof: |project, _| {
            is_real_file(&project.join("angular.json"))
                || is_real_file(&project.join("package.json"))
        },
        rule: ArtifactRule::Safe("Angular build cache; regenerated automatically"),
    },
    // Nx lists its cached builds in a database elsewhere. With only this folder gone, Nx 21
    // reports a build as restored from the cache without writing any of its files.
    ArtifactSpec {
        rel_parts: &[".nx", "cache"],
        label: ".nx/cache",
        kind_slug: "build",
        subtitle: "Nx cache",
        explanation: "Run this command in the project folder to clear the cache. Do not delete the folder yourself: Nx can then report builds as done without creating their files.",
        proof: |project, _| is_real_file(&project.join("nx.json")),
        rule: ArtifactRule::Command {
            command: "npx nx reset",
            reason: "Nx keeps a separate record of this cache; run the command in the project folder",
        },
    },
    ArtifactSpec {
        rel_parts: &["Pods"],
        label: "Pods",
        kind_slug: "deps",
        subtitle: "CocoaPods dependencies",
        explanation: "Run pod install to download these again.",
        proof: |project, _| is_real_file(&project.join("Podfile")),
        rule: ArtifactRule::Pods,
    },
    ArtifactSpec {
        rel_parts: &[".build"],
        label: ".build",
        kind_slug: "build",
        subtitle: "Swift package build output",
        explanation: "Swift builds this again and downloads the package's dependencies again. The next build will be slower.",
        proof: |project, _| is_real_file(&project.join("Package.swift")),
        rule: ArtifactRule::Safe("Swift package build output; rebuilt automatically"),
    },
    ArtifactSpec {
        rel_parts: &[".zig-cache"],
        label: ".zig-cache",
        kind_slug: "build",
        subtitle: "Zig build cache",
        explanation: "Zig builds this cache again. The next build will be slower.",
        proof: |project, _| is_real_file(&project.join("build.zig")),
        rule: ArtifactRule::Safe("Zig build cache; regenerated automatically"),
    },
    ArtifactSpec {
        rel_parts: &["zig-out"],
        label: "zig-out",
        kind_slug: "build",
        subtitle: "Zig build output",
        explanation: "Zig creates this again on the next build.",
        proof: |project, _| is_real_file(&project.join("build.zig")),
        rule: ArtifactRule::GitIgnored,
    },
    ArtifactSpec {
        rel_parts: &["obj"],
        label: "obj",
        kind_slug: "build",
        subtitle: ".NET intermediate files",
        explanation: ".NET creates this again on the next restore or build.",
        proof: has_dotnet_obj_proof,
        rule: ArtifactRule::GitIgnored,
    },
    // `bin` is where a .NET app runs from, so it can hold databases and files the app wrote.
    ArtifactSpec {
        rel_parts: &["bin"],
        label: "bin",
        kind_slug: "build",
        subtitle: ".NET build output",
        explanation: ".NET builds this again, but an app run from here may have saved its own files in it, such as a database. Check before removing it.",
        proof: |project, bin| has_dotnet_project(project) && has_dotnet_configuration(bin),
        rule: ArtifactRule::Review("May hold files saved by the app itself"),
    },
    ArtifactSpec {
        rel_parts: &[".tox"],
        label: ".tox",
        kind_slug: "build",
        subtitle: "tox environments",
        explanation: "tox creates these environments again on the next run.",
        proof: |project, _| {
            ["tox.ini", "tox.toml", "pyproject.toml", "setup.cfg"]
                .iter()
                .any(|name| is_real_file(&project.join(name)))
        },
        rule: ArtifactRule::Safe("tox environments; recreated automatically"),
    },
    ArtifactSpec {
        rel_parts: &[".nox"],
        label: ".nox",
        kind_slug: "build",
        subtitle: "Nox environments",
        explanation: "Nox creates these environments again on the next run.",
        proof: |project, _| is_real_file(&project.join("noxfile.py")),
        rule: ArtifactRule::Safe("Nox environments; recreated automatically"),
    },
    ArtifactSpec {
        rel_parts: &[".pytest_cache"],
        label: ".pytest_cache",
        kind_slug: "build",
        subtitle: "pytest cache",
        explanation: "pytest creates this cache again on the next run.",
        proof: has_cache_tag,
        rule: ArtifactRule::Safe("pytest cache; regenerated automatically"),
    },
    ArtifactSpec {
        rel_parts: &[".mypy_cache"],
        label: ".mypy_cache",
        kind_slug: "build",
        subtitle: "mypy cache",
        explanation: "mypy creates this cache again on the next run.",
        proof: has_cache_tag,
        rule: ArtifactRule::Safe("mypy cache; regenerated automatically"),
    },
    ArtifactSpec {
        rel_parts: &[".ruff_cache"],
        label: ".ruff_cache",
        kind_slug: "build",
        subtitle: "Ruff cache",
        explanation: "Ruff creates this cache again on the next run.",
        proof: has_cache_tag,
        rule: ArtifactRule::Safe("Ruff cache; regenerated automatically"),
    },
    ArtifactSpec {
        rel_parts: &["_build"],
        label: "_build",
        kind_slug: "build",
        subtitle: "Elixir build output",
        explanation: "Mix builds this again on the next compile.",
        proof: has_mix_build_proof,
        rule: ArtifactRule::Safe("Elixir build output; rebuilt automatically"),
    },
];

pub(super) struct ArtifactEvaluation {
    pub(super) label: &'static str,
    pub(super) kind_slug: &'static str,
    pub(super) subtitle: &'static str,
    pub(super) explanation: String,
    pub(super) safety: DevSafety,
    pub(super) in_use: bool,
    pub(super) command: Option<&'static str>,
    pub(super) project_dir: PathBuf,
    pub(super) reasons: Vec<String>,
}

pub(super) struct WorktreeAdmin {
    pub(super) main_repo: PathBuf,
    pub(super) gitdir: PathBuf,
    pub(super) locked: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct GitMergeStatus {
    pub(super) branch: Option<String>,
    pub(super) merged_into: Option<String>,
    pub(super) upstream_gone: bool,
    pub(super) on_default_branch: bool,
}

pub(super) struct StandaloneGitInfo {
    pub(super) merge_status: GitMergeStatus,
    pub(super) uncommitted_count: usize,
    pub(super) unpushed_commits: bool,
    pub(super) has_stashes: bool,
    pub(super) git_checked: bool,
}

impl StandaloneGitInfo {
    pub(super) fn is_clean(&self) -> bool {
        self.git_checked && self.uncommitted_count == 0 && !self.has_stashes
    }
}

pub(super) struct WorktreeInspection {
    pub(super) owner: &'static str,
    pub(super) main_repo: Option<PathBuf>,
    pub(super) main_exists: bool,
    pub(super) in_use: bool,
    pub(super) command: Option<String>,
    pub(super) uncommitted_count: usize,
    pub(super) unpushed_commits: bool,
    pub(super) detached_unpushed_commits: bool,
    pub(super) has_stashes: bool,
    pub(super) merge_status: GitMergeStatus,
    pub(super) state: Option<&'static str>,
    pub(super) suggested_action: Option<&'static str>,
    pub(super) subtitle: String,
    pub(super) newest_mtime: Option<u64>,
    pub(super) reasons: Vec<String>,
    pub(super) explanation: String,
}

impl WorktreeInspection {
    pub(super) fn is_dirty_or_unshared(&self) -> bool {
        self.uncommitted_count > 0
            || self.unpushed_commits
            || self.detached_unpushed_commits
            || self.has_stashes
    }

    pub(super) fn needs_review(&self) -> bool {
        self.is_dirty_or_unshared()
            || (self.merge_status.merged_into.is_none() && self.merge_status.upstream_gone)
    }
}

pub(super) fn detect_projects(
    env: &DevEnv,
    config: &DevScanConfig,
    cancel: &(dyn Fn() -> bool + Sync),
) -> Vec<DevItem> {
    let mut roots = Vec::new();
    let t3_scratch_root = env.home.as_ref().map(|h| h.join(".t3").join("scratch"));

    if let Some(home) = &env.home {
        roots.push(WalkRoot {
            path: home.clone(),
            is_home: true,
        });
    }

    for extra in &config.extra_project_roots {
        roots.push(WalkRoot {
            path: extra.clone(),
            is_home: false,
        });
    }

    if let Some(scratch) = &t3_scratch_root {
        roots.push(WalkRoot {
            path: scratch.clone(),
            is_home: false,
        });
    }

    if let Some(home) = &env.home {
        for parts in GLOBAL_WORKTREE_ROOTS {
            let mut path = home.clone();
            for part in *parts {
                path.push(part);
            }
            roots.push(WalkRoot {
                path,
                is_home: false,
            });
        }
    }

    let canonical_scratch = t3_scratch_root
        .as_deref()
        .filter(|p| is_real_dir(p))
        .map(canonical_key);
    let home_key = env
        .home
        .as_deref()
        .filter(|p| is_real_dir(p))
        .map(canonical_key);

    let mut walker = Walker {
        env,
        home_key,
        canonical_scratch,
        cancel,
        visited: HashSet::new(),
        emitted_items: HashSet::new(),
        emitted_prunable: HashSet::new(),
        items: Vec::new(),
    };

    for root in &roots {
        if !is_real_dir(&root.path) || platform::is_excluded(&root.path) {
            continue;
        }
        walker.walk_dir(&root.path, 0, root.is_home);
    }

    walker.items
}

struct Walker<'a> {
    env: &'a DevEnv,
    home_key: Option<PathBuf>,
    canonical_scratch: Option<PathBuf>,
    cancel: &'a (dyn Fn() -> bool + Sync),
    visited: HashSet<PathBuf>,
    emitted_items: HashSet<PathBuf>,
    emitted_prunable: HashSet<String>,
    items: Vec<DevItem>,
}

impl Walker<'_> {
    fn walk_dir(&mut self, dir: &Path, depth: usize, is_home: bool) {
        if (self.cancel)() {
            return;
        }
        let dir_key = canonical_key(dir);
        if !self.visited.insert(dir_key.clone()) {
            return;
        }

        // Linked worktrees: record the worktree AND scan rebuildable artifacts inside it.
        if self.add_worktree(dir, &dir_key, depth) {
            return;
        }

        // Main Git repo: ask Git for all linked and prunable worktrees.
        if is_real_dir(&dir.join(".git")) {
            self.discover_repo_worktrees(dir, &dir_key, depth);
        }

        for parts in HIDDEN_WORKTREE_DIRS {
            if let Some(container) = resolve_real_dir_parts(dir, parts) {
                self.add_hidden_worktrees(&container, 2, depth + 1);
            }
        }

        let skip_children = self.collect_dir_artifacts(dir, &dir_key, None);

        if depth >= MAX_DEPTH {
            return;
        }

        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };

        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() || !file_type.is_dir() {
                continue;
            }

            let name = entry.file_name();
            let name_str = name.to_string_lossy();

            // Do not recursively walk arbitrary hidden directories.
            if name_str.starts_with('.') {
                continue;
            }

            if is_home && depth == 0 && is_home_skip_dir(&name_str) {
                continue;
            }

            let child = entry.path();
            if platform::is_excluded(&child) {
                continue;
            }

            let child_key = canonical_key(&child);
            if skip_children.contains(&child_key) {
                continue;
            }

            self.walk_dir(&child, depth + 1, is_home);
        }
    }

    /// Detect and emit proven build/dependency artifacts directly under `dir`.
    /// Returns canonical keys of top-level artifact directories that should not be recursed into.
    fn collect_dir_artifacts(
        &mut self,
        dir: &Path,
        dir_key: &Path,
        mut safe_parts: Option<&mut Vec<String>>,
    ) -> Vec<PathBuf> {
        let project_name = format_project_name(dir, dir_key, self.canonical_scratch.as_deref());
        let mut skip_children = Vec::new();

        for spec in ARTIFACT_SPECS {
            let Some(artifact_path) = resolve_real_dir_parts(dir, spec.rel_parts) else {
                continue;
            };
            if !(spec.proof)(dir, &artifact_path) {
                continue;
            }
            let artifact_key = canonical_key(&artifact_path);
            if spec.rel_parts.len() == 1 {
                skip_children.push(artifact_key.clone());
            }

            let eval = evaluate_artifact_spec(
                spec,
                dir,
                &artifact_path,
                self.env,
                self.home_key.as_deref(),
            );
            let path_str = artifact_path.to_string_lossy().into_owned();

            if eval.safety == DevSafety::Safe
                && let Some(parts) = safe_parts.as_deref_mut()
                && !parts.contains(&path_str)
            {
                parts.push(path_str.clone());
            }

            if !self.emitted_items.insert(artifact_key) {
                continue;
            }

            let reclaimable = if eval.safety.selectable() {
                ReclaimableSize::Measuring
            } else {
                ReclaimableSize::NotApplicable
            };

            self.items.push(DevItem {
                id: path_str.clone(),
                group: DevGroup::Projects,
                kind: DevItemKind::ProjectArtifact,
                title: format!("{project_name} / {}", eval.label),
                subtitle: eval.subtitle.into(),
                explanation: eval.explanation,
                path: Some(path_str),
                safety: eval.safety,
                command: eval.command.map(str::to_owned),
                allocated_bytes: scan::stored_size(&artifact_path),
                reclaimable,
                modified: modified_secs(&artifact_path),
                evidence: Some(DevEvidence {
                    owner: Some("project".into()),
                    session_id: None,
                    project: Some(project_name.clone()),
                    project_exists: Some(true),
                    state: None,
                    in_use: eval.in_use,
                    suggested_action: Some(
                        match eval.safety {
                            DevSafety::Safe => "delete",
                            DevSafety::Review => "review",
                            DevSafety::InUse | DevSafety::Keep => "keep",
                            DevSafety::Command => "review",
                        }
                        .into(),
                    ),
                    rebuildable_bytes: None,
                    original_file_count: 0,
                    reasons: eval.reasons,
                    safe_parts: Vec::new(),
                    ..Default::default()
                }),
            });
        }

        skip_children
    }

    /// Scan inside a linked worktree for rebuildable build/dependency artifacts.
    fn scan_worktree_artifacts(
        &mut self,
        dir: &Path,
        depth: usize,
        safe_parts: &mut Vec<String>,
        visited_wt: &mut HashSet<PathBuf>,
    ) {
        if (self.cancel)() {
            return;
        }
        let dir_key = canonical_key(dir);
        if !visited_wt.insert(dir_key.clone()) {
            return;
        }

        let skip_children = self.collect_dir_artifacts(dir, &dir_key, Some(safe_parts));

        if depth >= MAX_DEPTH {
            return;
        }

        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };

        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() || !file_type.is_dir() {
                continue;
            }
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.starts_with('.') {
                continue;
            }
            let child = entry.path();
            if platform::is_excluded(&child) {
                continue;
            }
            let child_key = canonical_key(&child);
            if skip_children.contains(&child_key) {
                continue;
            }
            self.scan_worktree_artifacts(&child, depth + 1, safe_parts, visited_wt);
        }
    }

    /// Record `dir` if it is a linked worktree, and scan its internal build/dep artifacts.
    fn add_worktree(&mut self, dir: &Path, dir_key: &Path, depth: usize) -> bool {
        let Some(mut item) =
            detect_linked_worktree(dir, dir_key, self.canonical_scratch.as_deref(), self.env)
        else {
            return false;
        };
        if !self.emitted_items.insert(dir_key.to_path_buf()) {
            return true;
        }

        let mut safe_parts = Vec::new();
        let mut visited_wt = HashSet::new();
        self.scan_worktree_artifacts(dir, depth, &mut safe_parts, &mut visited_wt);
        safe_parts.sort();
        if let Some(evidence) = item.evidence.as_mut() {
            evidence.safe_parts = safe_parts;
        }
        self.items.push(item);
        true
    }

    /// Ask a main Git repository for all linked and prunable worktrees.
    fn discover_repo_worktrees(&mut self, repo_dir: &Path, repo_key: &Path, depth: usize) {
        let Some(output) = git_stdout(repo_dir, &["worktree", "list", "--porcelain"], true) else {
            return;
        };
        let entries = parse_worktree_list_porcelain(&output);
        if entries.len() <= 1 {
            return;
        }

        let main_name = format_project_name(repo_dir, repo_key, self.canonical_scratch.as_deref());
        let main_str = repo_dir.to_string_lossy();

        for entry in entries.into_iter().skip(1) {
            if (self.cancel)() {
                return;
            }
            let entry_key = canonical_key(&entry.path);
            if entry_key == *repo_key {
                continue;
            }

            let exists = is_real_dir(&entry.path);
            if entry.prunable || !exists {
                let stale_path = entry.path.to_string_lossy().into_owned();
                let prunable_key = format!("prunable:{}:{stale_path}", repo_key.display());
                if !self.emitted_prunable.insert(prunable_key.clone()) {
                    continue;
                }
                let wt_name = entry
                    .path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .filter(|n| !n.is_empty())
                    .unwrap_or_else(|| stale_path.clone());
                let command = shell_quote(&main_str, cfg!(windows))
                    .map(|quoted| format!("git -C {quoted} worktree prune"));
                let (safety, explanation) = if command.is_some() {
                    (
                        DevSafety::Command,
                        format!(
                            "Git still tracks a missing worktree at {stale_path}. Run `git worktree prune` to clean up its metadata."
                        ),
                    )
                } else {
                    (
                        DevSafety::Keep,
                        format!(
                            "Git still tracks a missing worktree at {stale_path}, but a safe prune command could not be constructed."
                        ),
                    )
                };
                let mut reasons =
                    vec![format!("Worktree directory no longer exists: {stale_path}")];
                if entry.locked {
                    reasons.push("worktree is locked".into());
                }
                if entry.prunable {
                    reasons.push("Marked prunable by Git".into());
                }

                let suggested_action = if command.is_some() {
                    "prune_worktree"
                } else {
                    "keep"
                };

                self.items.push(DevItem {
                    id: prunable_key,
                    group: DevGroup::Projects,
                    kind: DevItemKind::GitWorktree,
                    title: format!("{wt_name} (stale worktree)"),
                    subtitle: "Prunable Git worktree".into(),
                    explanation,
                    path: None,
                    safety,
                    command,
                    allocated_bytes: Some(0),
                    reclaimable: ReclaimableSize::NotApplicable,
                    modified: None,
                    evidence: Some(DevEvidence {
                        owner: Some(worktree_owner(&entry.path).into()),
                        session_id: None,
                        project: Some(main_name.clone()),
                        project_exists: Some(true),
                        state: Some("prunable".into()),
                        in_use: false,
                        suggested_action: Some(suggested_action.into()),
                        rebuildable_bytes: Some(0),
                        original_file_count: 0,
                        reasons,
                        safe_parts: Vec::new(),
                        ..Default::default()
                    }),
                });
                continue;
            }

            if platform::is_excluded(&entry.path) {
                continue;
            }
            self.add_worktree(&entry.path, &entry_key, depth.saturating_add(1));
        }
    }

    /// Look up to `levels` folders down for linked worktrees, and for nothing else.
    fn add_hidden_worktrees(&mut self, container: &Path, levels: usize, depth: usize) {
        let Ok(entries) = fs::read_dir(container) else {
            return;
        };
        for entry in entries.flatten() {
            if (self.cancel)() {
                return;
            }
            let child = entry.path();
            if !is_real_dir(&child) {
                continue;
            }
            if !self.add_worktree(&child, &canonical_key(&child), depth) && levels > 1 {
                self.add_hidden_worktrees(&child, levels - 1, depth + 1);
            }
        }
    }
}

/// Whether `path` is still a build artifact that its project's marker files vouch for.
pub(super) fn artifact_proof_holds(path: &Path) -> bool {
    ARTIFACT_SPECS.iter().any(|spec| {
        let rel: PathBuf = spec.rel_parts.iter().collect();
        if !path.ends_with(&rel) {
            return false;
        }
        path.ancestors()
            .nth(spec.rel_parts.len())
            .is_some_and(|project| {
                resolve_real_dir_parts(project, spec.rel_parts).is_some()
                    && (spec.proof)(project, path)
            })
    })
}

/// Evaluate a single candidate artifact path for `explain_path_with`.
pub(super) fn evaluate_artifact_path(path: &Path, env: &DevEnv) -> Option<ArtifactEvaluation> {
    if !is_real_dir(path) {
        return None;
    }
    let home_key = env
        .home
        .as_deref()
        .filter(|p| is_real_dir(p))
        .map(canonical_key);
    for spec in ARTIFACT_SPECS {
        let rel: PathBuf = spec.rel_parts.iter().collect();
        if !path.ends_with(&rel) {
            continue;
        }
        let Some(project_dir) = path.ancestors().nth(spec.rel_parts.len()) else {
            continue;
        };
        if !(spec.proof)(project_dir, path) {
            continue;
        }
        return Some(evaluate_artifact_spec(
            spec,
            project_dir,
            path,
            env,
            home_key.as_deref(),
        ));
    }
    None
}

fn evaluate_artifact_spec(
    spec: &ArtifactSpec,
    project_dir: &Path,
    artifact_path: &Path,
    env: &DevEnv,
    home_key: Option<&Path>,
) -> ArtifactEvaluation {
    let mut in_use = false;
    let (safety, explanation, reasons) = match &spec.rule {
        ArtifactRule::NodeModules => {
            let lockfile = find_js_lockfile(project_dir, home_key);
            if just_installed(artifact_path, env) {
                in_use = true;
                let mut reasons = vec!["Modified within the last minute; may be in use".into()];
                if lockfile.is_some() {
                    reasons.push("Lockfile present; can be reinstalled".into());
                } else {
                    reasons.push("No lockfile found".into());
                }
                (
                    DevSafety::InUse,
                    "This node_modules folder was modified within the last minute and may currently be installing or in use.".into(),
                    reasons,
                )
            } else if lockfile.is_some() {
                (
                    DevSafety::Safe,
                    spec.explanation.into(),
                    vec!["Lockfile present; can be reinstalled".into()],
                )
            } else {
                (
                    DevSafety::Review,
                    "No lockfile was found in this project or nearby parent directories, so reinstalling may not reproduce the exact same dependency versions.".into(),
                    vec!["No lockfile found".into()],
                )
            }
        }
        ArtifactRule::BuildOutput => {
            let git_ignored = is_git_ignored(project_dir, spec.label);
            let has_build = has_build_script_or_config(project_dir);
            if git_ignored && has_build {
                (
                    DevSafety::Safe,
                    "Git-ignored build output in a project with a build script or config. Removing it is safe; rebuild when needed.".into(),
                    vec![
                        "Ignored by Git".into(),
                        "Build script or config present".into(),
                    ],
                )
            } else {
                let mut reasons = Vec::new();
                if !git_ignored {
                    reasons.push("Not ignored by Git".into());
                }
                if !has_build {
                    reasons.push("No build script or config found".into());
                }
                let explanation = format!(
                    "Build output folder requires review before removing: {}.",
                    reasons.join("; ")
                );
                (DevSafety::Review, explanation, reasons)
            }
        }
        ArtifactRule::Pods => {
            let has_lockfile = is_real_file(&project_dir.join("Podfile.lock"));
            if just_installed(artifact_path, env) {
                in_use = true;
                (
                    DevSafety::InUse,
                    "This Pods folder was modified within the last minute and may currently be installing or in use.".into(),
                    vec!["Modified within the last minute; may be in use".into()],
                )
            } else if !has_lockfile {
                (
                    DevSafety::Review,
                    "There is no Podfile.lock, so installing again may give you different versions.".into(),
                    vec!["No Podfile.lock found".into()],
                )
            } else if !is_git_ignored(project_dir, spec.label) {
                (
                    DevSafety::Review,
                    "Git does not ignore this folder. Some projects keep Pods in Git on purpose, and it may hold your own changes.".into(),
                    vec!["Not ignored by Git".into()],
                )
            } else {
                (
                    DevSafety::Safe,
                    spec.explanation.into(),
                    vec![
                        "Podfile.lock present; can be reinstalled".into(),
                        "Ignored by Git".into(),
                    ],
                )
            }
        }
        ArtifactRule::GitIgnored => {
            if is_git_ignored(project_dir, spec.label) {
                (
                    DevSafety::Safe,
                    spec.explanation.into(),
                    vec!["Ignored by Git".into()],
                )
            } else {
                (
                    DevSafety::Review,
                    "Git does not ignore this folder, so it may hold files you want to keep."
                        .into(),
                    vec!["Not ignored by Git".into()],
                )
            }
        }
        ArtifactRule::Safe(reason) => (
            DevSafety::Safe,
            spec.explanation.into(),
            vec![(*reason).into()],
        ),
        ArtifactRule::Review(reason) => (
            DevSafety::Review,
            spec.explanation.into(),
            vec![(*reason).into()],
        ),
        ArtifactRule::Command { reason, .. } => (
            DevSafety::Command,
            spec.explanation.into(),
            vec![(*reason).into()],
        ),
    };

    ArtifactEvaluation {
        label: spec.label,
        kind_slug: spec.kind_slug,
        subtitle: spec.subtitle,
        explanation,
        safety,
        in_use,
        command: match spec.rule {
            ArtifactRule::Command { command, .. } => Some(command),
            _ => None,
        },
        project_dir: project_dir.to_path_buf(),
        reasons,
    }
}

/// Find top-level rebuildable (`Safe`) artifact directories inside a linked worktree.
pub(super) fn find_worktree_safe_parts(worktree: &Path, env: &DevEnv) -> Vec<PathBuf> {
    let home_key = env
        .home
        .as_deref()
        .filter(|p| is_real_dir(p))
        .map(canonical_key);
    let mut parts = Vec::new();
    let mut visited = HashSet::new();
    collect_worktree_safe_parts(
        worktree,
        0,
        env,
        home_key.as_deref(),
        &mut visited,
        &mut parts,
    );
    parts.sort();
    parts
}

fn collect_worktree_safe_parts(
    dir: &Path,
    depth: usize,
    env: &DevEnv,
    home_key: Option<&Path>,
    visited: &mut HashSet<PathBuf>,
    out: &mut Vec<PathBuf>,
) {
    let dir_key = canonical_key(dir);
    if !visited.insert(dir_key) {
        return;
    }

    let mut skip_children = Vec::new();
    for spec in ARTIFACT_SPECS {
        let Some(artifact_path) = resolve_real_dir_parts(dir, spec.rel_parts) else {
            continue;
        };
        if !(spec.proof)(dir, &artifact_path) {
            continue;
        }
        let artifact_key = canonical_key(&artifact_path);
        if spec.rel_parts.len() == 1 {
            skip_children.push(artifact_key);
        }
        let eval = evaluate_artifact_spec(spec, dir, &artifact_path, env, home_key);
        if eval.safety == DevSafety::Safe {
            out.push(artifact_path);
        }
    }

    if depth >= MAX_DEPTH {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() || !file_type.is_dir() {
            continue;
        }
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        let child = entry.path();
        if platform::is_excluded(&child) {
            continue;
        }
        if skip_children.contains(&canonical_key(&child)) {
            continue;
        }
        collect_worktree_safe_parts(&child, depth + 1, env, home_key, visited, out);
    }
}

/// Infer which tool owns a linked worktree from its path.
pub(super) fn worktree_owner(path: &Path) -> &'static str {
    let normalized = path.to_string_lossy().replace('\\', "/");
    let lower = if cfg!(windows) {
        normalized.to_ascii_lowercase()
    } else {
        normalized
    };
    if lower.contains("/.claude/worktrees/") || lower.ends_with("/.claude/worktrees") {
        "claude"
    } else if lower.contains("/.codex/worktrees/") || lower.ends_with("/.codex/worktrees") {
        "codex"
    } else if lower.contains("/.cursor/worktrees/") || lower.ends_with("/.cursor/worktrees") {
        "cursor"
    } else if lower.contains("/.t3/worktrees/") || lower.ends_with("/.t3/worktrees") {
        "t3"
    } else if lower.contains("/.opencode/worktrees/") || lower.ends_with("/.opencode/worktrees") {
        "opencode"
    } else {
        "project"
    }
}

/// Parse a linked worktree's `.git` file to find its main repository and admin dir.
pub(super) fn resolve_worktree_admin(worktree: &Path) -> Option<WorktreeAdmin> {
    let dot_git = worktree.join(".git");
    let meta = fs::symlink_metadata(&dot_git).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let mut buf = Vec::new();
    File::open(&dot_git)
        .ok()?
        .take(GITDIR_READ_LIMIT)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() as u64 >= GITDIR_READ_LIMIT {
        return None;
    }
    let text = String::from_utf8(buf).ok()?;
    let target = text.strip_prefix("gitdir:")?.trim();
    if target.chars().any(char::is_control) {
        return None;
    }
    let mut gitdir = PathBuf::from(target);
    if gitdir.is_relative() {
        gitdir = dunce::canonicalize(worktree.join(gitdir)).ok()?;
    }
    // `<main>/.git/worktrees/<name>`
    let worktrees = gitdir.parent()?;
    let dot_git_dir = worktrees.parent()?;
    if worktrees.file_name()? != "worktrees" || dot_git_dir.file_name()? != ".git" {
        return None;
    }
    let main_repo: PathBuf = dot_git_dir.parent()?.components().collect();
    if !main_repo.join(".git").is_dir() {
        return None;
    }
    let locked = fs::symlink_metadata(gitdir.join("locked")).is_ok();
    Some(WorktreeAdmin {
        main_repo,
        gitdir,
        locked,
    })
}

/// A copyable `git worktree remove` command, or `None` when one cannot be built safely.
pub(super) fn worktree_remove_command(worktree: &Path) -> Option<String> {
    let admin = resolve_worktree_admin(worktree)?;
    let main = shell_quote(admin.main_repo.to_str()?, cfg!(windows))?;
    let worktree = shell_quote(worktree.to_str()?, cfg!(windows))?;
    Some(format!("git -C {main} worktree remove {worktree}"))
}

/// Return whether `dir` is a linked Git worktree (`.git` file pointing into `.../worktrees/...`).
pub(super) fn is_linked_worktree(dir: &Path) -> bool {
    let dot_git = dir.join(".git");
    let Ok(meta) = fs::symlink_metadata(&dot_git) else {
        return false;
    };
    if !meta.file_type().is_file() {
        return false;
    }
    let Ok(mut file) = File::open(&dot_git) else {
        return false;
    };
    let mut buf = Vec::new();
    if file
        .by_ref()
        .take(GITDIR_READ_LIMIT)
        .read_to_end(&mut buf)
        .is_err()
    {
        return false;
    }
    let text = String::from_utf8_lossy(&buf);
    let trimmed = text.trim();
    trimmed.starts_with("gitdir:")
        && (trimmed.contains("/worktrees/") || trimmed.contains("\\worktrees\\"))
}

/// Strictly read-only, offline Git merge and upstream status inspection.
pub(super) fn inspect_git_merge_status(repo: &Path) -> GitMergeStatus {
    // Step 1: Current branch (None for detached HEAD).
    let branch = git_stdout(repo, &["symbolic-ref", "--quiet", "--short", "HEAD"], true)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());

    // Step 2: Default base ref.
    let base_ref = git_stdout(
        repo,
        &[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
        true,
    )
    .map(|s| s.trim().to_owned())
    .filter(|s| {
        !s.is_empty() && git_status_ok(repo, &["rev-parse", "--verify", "--quiet", s], true)
    })
    .or_else(|| {
        const CANDIDATES: [(&str, &str); 4] = [
            ("refs/remotes/origin/main", "origin/main"),
            ("refs/remotes/origin/master", "origin/master"),
            ("refs/heads/main", "main"),
            ("refs/heads/master", "master"),
        ];
        CANDIDATES
            .into_iter()
            .find(|(full, _)| {
                git_status_ok(repo, &["rev-parse", "--verify", "--quiet", full], true)
            })
            .map(|(_, label)| label.to_owned())
    });

    let base_short = base_ref
        .as_deref()
        .map(|b| b.rsplit('/').next().unwrap_or(b));
    let on_default_branch =
        branch.is_some() && base_short.is_some() && branch.as_deref() == base_short;

    // Step 3: Upstream [gone] check.
    let upstream_gone = if let Some(ref b) = branch {
        let ref_name = format!("refs/heads/{b}");
        git_stdout(
            repo,
            &["for-each-ref", "--format=%(upstream:track)", &ref_name],
            true,
        )
        .is_some_and(|out| out.trim() == "[gone]")
    } else {
        false
    };

    // Step 4: Merged check (when not on the default branch and a base ref exists).
    let merged_into = if !on_default_branch
        && let Some(ref base) = base_ref
        && git_status_ok(repo, &["rev-parse", "--verify", "--quiet", "HEAD"], true)
    {
        if git_status_ok(repo, &["merge-base", "--is-ancestor", "HEAD", base], true) {
            Some(base.clone())
        } else if let Some(cherry_out) = git_stdout(repo, &["cherry", base, "HEAD"], true) {
            let lines: Vec<&str> = cherry_out
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .collect();
            if !lines.is_empty() && lines.iter().all(|l| l.starts_with("- ")) {
                Some(base.clone())
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    GitMergeStatus {
        branch,
        merged_into,
        upstream_gone,
        on_default_branch,
    }
}

/// Inspect a standalone Git repository (`.git` directory) with read-only, offline Git commands.
pub(super) fn inspect_standalone_git_repo(dir: &Path) -> Option<StandaloneGitInfo> {
    if !is_real_dir(&dir.join(".git")) {
        return None;
    }
    let merge_status = inspect_git_merge_status(dir);
    let mut uncommitted_count = 0usize;
    let mut unpushed_commits = false;
    let mut has_stashes = false;
    let mut git_checked = false;

    if let Some(status_out) = git_stdout(dir, &["status", "--porcelain"], true) {
        git_checked = true;
        uncommitted_count = status_out.lines().filter(|l| !l.is_empty()).count();
    }
    if merge_status.merged_into.is_none()
        && let Some(log_out) = git_stdout(
            dir,
            &[
                "log",
                "--ignore-missing",
                "HEAD",
                "--branches",
                "--not",
                "--remotes",
                "--oneline",
                "-n",
                "1",
            ],
            true,
        )
    {
        git_checked = true;
        unpushed_commits = log_out.lines().any(|l| !l.trim().is_empty());
    }
    if let Some(stash_out) = git_stdout(dir, &["stash", "list"], true) {
        git_checked = true;
        has_stashes = stash_out.lines().any(|l| !l.trim().is_empty());
    }

    Some(StandaloneGitInfo {
        merge_status,
        uncommitted_count,
        unpushed_commits,
        has_stashes,
        git_checked,
    })
}

/// Format a human-readable message for a merged branch or detached HEAD.
pub(super) fn format_merged_label(branch: Option<&str>, base: &str) -> String {
    match branch {
        Some(b) => format!("Branch '{b}' is already merged into {base}"),
        None => format!("HEAD is already merged into {base}"),
    }
}

/// Inspect a linked Git worktree with read-only Git commands.
pub(super) fn inspect_worktree(dir: &Path, env: &DevEnv) -> Option<WorktreeInspection> {
    if !is_linked_worktree(dir) {
        return None;
    }

    let owner = worktree_owner(dir);
    let admin = resolve_worktree_admin(dir);
    let main_repo = admin.as_ref().map(|a| a.main_repo.clone());
    let main_exists = main_repo.is_some();
    let locked = admin.as_ref().is_some_and(|a| a.locked);
    let command = admin.as_ref().and_then(|a| {
        let main = shell_quote(a.main_repo.to_str()?, cfg!(windows))?;
        let wt = shell_quote(dir.to_str()?, cfg!(windows))?;
        Some(format!("git -C {main} worktree remove {wt}"))
    });

    let mut newest_mtime = modified_secs(dir).max(modified_secs(&dir.join(".git")));
    if let Some(a) = &admin {
        newest_mtime = newest_mtime
            .max(modified_secs(&a.gitdir.join("index")))
            .max(modified_secs(&a.gitdir.join("HEAD")));
    }

    let recently_modified =
        newest_mtime.is_some_and(|m| env.now_secs.saturating_sub(m) < WORKTREE_IN_USE_SECS);
    let in_use = locked || recently_modified;

    let merge_status = if main_exists {
        inspect_git_merge_status(dir)
    } else {
        GitMergeStatus::default()
    };

    let mut uncommitted_count = 0usize;
    let mut unpushed_commits = false;
    let mut detached_unpushed_commits = false;
    let mut has_stashes = false;
    let mut git_checked = merge_status.merged_into.is_some();

    if main_exists {
        if let Some(status_out) = git_stdout(dir, &["status", "--porcelain"], true) {
            git_checked = true;
            uncommitted_count = status_out.lines().filter(|l| !l.is_empty()).count();
        }
        // Skip unpushed checks when merge status already confirmed the branch is in `base`.
        if merge_status.merged_into.is_none()
            && let Some(branch_out) = git_stdout(dir, &["rev-parse", "--abbrev-ref", "HEAD"], true)
        {
            git_checked = true;
            if branch_out.trim() == "HEAD" {
                if let Some(log_out) = git_stdout(
                    dir,
                    &[
                        "log",
                        "--ignore-missing",
                        "HEAD",
                        "--not",
                        "--branches",
                        "--not",
                        "--remotes",
                        "--oneline",
                        "-n",
                        "1",
                    ],
                    true,
                ) {
                    detached_unpushed_commits = log_out.lines().any(|l| !l.trim().is_empty());
                }
            } else if let Some(log_out) = git_stdout(
                dir,
                &[
                    "log",
                    "--ignore-missing",
                    "HEAD",
                    "--not",
                    "--remotes",
                    "--oneline",
                    "-n",
                    "1",
                ],
                true,
            ) {
                unpushed_commits = log_out.lines().any(|l| !l.trim().is_empty());
            }
        }
        if let Some(stash_out) = git_stdout(dir, &["stash", "list"], true) {
            git_checked = true;
            has_stashes = stash_out.lines().any(|l| !l.trim().is_empty());
        }
    }

    let is_dirty = uncommitted_count > 0 || has_stashes;
    let mut reasons = Vec::new();
    let (state, suggested_action, subtitle, explanation) = if let Some(base) =
        merge_status.merged_into.as_deref()
    {
        let merged_reason = format_merged_label(merge_status.branch.as_deref(), base);
        reasons.push(merged_reason.clone());
        if locked {
            reasons.push("worktree is locked".into());
        }
        if recently_modified {
            reasons.push("modified within the last 10 minutes".into());
        }
        if uncommitted_count == 1 {
            reasons.push("1 uncommitted file".into());
        } else if uncommitted_count > 1 {
            reasons.push(format!("{uncommitted_count} uncommitted files"));
        }
        if has_stashes {
            reasons.push("stashed changes".into());
        }

        let state = Some("merged");
        let subtitle = format!("Merged into {base}");

        if !main_exists || command.is_none() {
            reasons.push("Main repository could not be resolved".into());
            (
                state,
                Some("keep"),
                subtitle,
                format!(
                    "{merged_reason}, but its main repository could not be worked out, so Storage Saver does not offer to remove it."
                ),
            )
        } else if !is_dirty && !in_use {
            reasons.push("Clean worktree — suggested for removal".into());
            (
                state,
                Some("remove_worktree"),
                subtitle,
                format!(
                    "A linked Git worktree. {merged_reason} with no uncommitted changes. Remove it with the `git worktree remove` command (without --force)."
                ),
            )
        } else {
            let mut warnings = Vec::new();
            if locked {
                warnings.push("worktree is locked".into());
            }
            if recently_modified {
                warnings.push("modified within the last 10 minutes".into());
            }
            if uncommitted_count == 1 {
                warnings.push("1 uncommitted file".into());
            } else if uncommitted_count > 1 {
                warnings.push(format!("{uncommitted_count} uncommitted files"));
            }
            if has_stashes {
                warnings.push("stashed changes".into());
            }
            (
                state,
                Some("review"),
                subtitle,
                format!(
                    "A linked Git worktree. {merged_reason}, but {}. Review before removing with Git (without --force).",
                    warnings.join(", ")
                ),
            )
        }
    } else {
        if locked {
            reasons.push("worktree is locked".into());
        }
        if recently_modified {
            reasons.push("modified within the last 10 minutes".into());
        }
        if uncommitted_count == 1 {
            reasons.push("1 uncommitted file".into());
        } else if uncommitted_count > 1 {
            reasons.push(format!("{uncommitted_count} uncommitted files"));
        }
        if unpushed_commits {
            reasons.push("branch not pushed".into());
        }
        if detached_unpushed_commits {
            reasons.push("detached HEAD with commits not on any branch".into());
        }
        if has_stashes {
            reasons.push("stashed changes".into());
        }
        if merge_status.upstream_gone {
            reasons.push(
                    "Remote tracking branch is gone (PR may be squash-merged or closed); review before removing"
                        .into(),
                );
        }
        if !main_exists {
            reasons.push("Main repository could not be resolved".into());
        } else if reasons.is_empty() {
            if git_checked {
                reasons.push("Clean linked worktree (no uncommitted or unpushed work)".into());
            } else {
                reasons.push("Linked worktree; Git status could not be verified".into());
            }
        }

        let state = if locked { Some("locked") } else { None };
        let needs_review = uncommitted_count > 0
            || unpushed_commits
            || detached_unpushed_commits
            || has_stashes
            || merge_status.upstream_gone;
        let suggested_action = if !main_exists || command.is_none() || in_use {
            Some("keep")
        } else if needs_review {
            Some("review")
        } else {
            Some("remove_worktree")
        };

        let explanation = if !main_exists {
            "A linked Git worktree whose main repository could not be worked out, so Storage Saver does not offer to remove it.".into()
        } else if locked {
            "A locked linked Git worktree. Unlock or finish work in it before removing.".into()
        } else if recently_modified {
            "A linked Git worktree modified within the last 10 minutes; it may still be in use."
                .into()
        } else if needs_review {
            let mut findings = Vec::new();
            if uncommitted_count == 1 {
                findings.push("1 uncommitted file".into());
            } else if uncommitted_count > 1 {
                findings.push(format!("{uncommitted_count} uncommitted files"));
            }
            if unpushed_commits {
                findings.push("branch not pushed".into());
            }
            if detached_unpushed_commits {
                findings.push("detached HEAD with commits not on any branch".into());
            }
            if has_stashes {
                findings.push("stashed changes".into());
            }
            if merge_status.upstream_gone {
                findings.push("remote tracking branch is gone".into());
            }
            format!(
                "A linked Git worktree ({}). Remove it with Git (without --force) after reviewing.",
                findings.join(", ")
            )
        } else {
            "A clean linked Git worktree. Remove it with Git so the main repository's worktree list stays clean.".into()
        };

        (state, suggested_action, "Git worktree".into(), explanation)
    };

    Some(WorktreeInspection {
        owner,
        main_repo,
        main_exists,
        in_use,
        command,
        uncommitted_count,
        unpushed_commits,
        detached_unpushed_commits,
        has_stashes,
        merge_status,
        state,
        suggested_action,
        subtitle,
        newest_mtime,
        reasons,
        explanation,
    })
}

/// Quote a path for pasting into a shell, refusing what cannot be quoted safely.
fn shell_quote(text: &str, windows: bool) -> Option<String> {
    if text.chars().any(char::is_control) {
        return None;
    }
    if windows {
        // PowerShell and cmd still expand these inside double quotes.
        let unsafe_chars = ['"', '$', '`', '%', '\u{201c}', '\u{201d}', '\u{201e}'];
        (!text.contains(unsafe_chars)).then(|| format!("\"{text}\""))
    } else {
        Some(format!("'{}'", text.replace('\'', "'\\''")))
    }
}

fn detect_linked_worktree(
    dir: &Path,
    dir_key: &Path,
    canonical_scratch: Option<&Path>,
    env: &DevEnv,
) -> Option<DevItem> {
    let info = inspect_worktree(dir, env)?;
    let project_name = format_project_name(dir, dir_key, canonical_scratch);
    let dir_str = dir.to_string_lossy().into_owned();

    let safety = if info.command.is_none() || !info.main_exists {
        DevSafety::Keep
    } else if info.in_use {
        DevSafety::InUse
    } else if info.needs_review() {
        DevSafety::Review
    } else {
        DevSafety::Command
    };

    let main_label = info
        .main_repo
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned());
    let upstream_gone = info
        .merge_status
        .branch
        .as_ref()
        .map(|_| info.merge_status.upstream_gone);

    Some(DevItem {
        id: dir_str.clone(),
        group: DevGroup::Projects,
        kind: DevItemKind::GitWorktree,
        title: format!("{project_name} (worktree)"),
        subtitle: info.subtitle,
        explanation: info.explanation,
        path: Some(dir_str),
        safety,
        command: info.command,
        allocated_bytes: scan::stored_size(dir),
        reclaimable: ReclaimableSize::NotApplicable,
        modified: info.newest_mtime.or_else(|| modified_secs(dir)),
        evidence: Some(DevEvidence {
            owner: Some(info.owner.into()),
            session_id: None,
            project: main_label,
            project_exists: Some(info.main_exists),
            state: info.state.map(str::to_owned),
            in_use: info.in_use,
            branch: info.merge_status.branch,
            merged_into: info.merge_status.merged_into,
            upstream_gone,
            suggested_action: info.suggested_action.map(str::to_owned),
            rebuildable_bytes: None,
            original_file_count: 0,
            reasons: info.reasons,
            safe_parts: Vec::new(),
        }),
    })
}

struct PorcelainWorktree {
    path: PathBuf,
    prunable: bool,
    locked: bool,
}

fn parse_worktree_list_porcelain(output: &str) -> Vec<PorcelainWorktree> {
    let mut entries = Vec::new();
    let mut current: Option<PorcelainWorktree> = None;

    for line in output.lines() {
        if line.is_empty() {
            if let Some(entry) = current.take() {
                entries.push(entry);
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("worktree ") {
            if let Some(entry) = current.take() {
                entries.push(entry);
            }
            current = Some(PorcelainWorktree {
                path: PathBuf::from(rest),
                prunable: false,
                locked: false,
            });
        } else if let Some(entry) = current.as_mut() {
            if line == "prunable" || line.starts_with("prunable ") {
                entry.prunable = true;
            } else if line == "locked" || line.starts_with("locked ") {
                entry.locked = true;
            }
        }
    }
    if let Some(entry) = current {
        entries.push(entry);
    }
    entries
}

/// Return whether a read-only Git command exits with status 0.
pub(super) fn git_status_ok(repo: &Path, args: &[&str], set_ceiling: bool) -> bool {
    git_stdout(repo, args, set_ceiling).is_some()
}

/// Run a read-only Git command with a short timeout and bounded stdout.
/// Returns `Some(stdout)` only when the process exits with status 0.
pub(super) fn git_stdout(repo: &Path, args: &[&str], set_ceiling: bool) -> Option<String> {
    let mut cmd = Command::new("git");
    cmd.args([
        "-c",
        "core.fsmonitor=false",
        "-c",
        "log.showSignature=false",
        "-C",
    ])
    .arg(repo)
    .args(args)
    .env("GIT_OPTIONAL_LOCKS", "0")
    .env_remove("GIT_DIR")
    .env_remove("GIT_WORK_TREE")
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null());
    if set_ceiling && let Some(parent) = repo.parent() {
        cmd.env("GIT_CEILING_DIRECTORIES", parent);
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd.spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = mpsc::channel();

    let reader = thread::spawn(move || {
        let mut collected = Vec::new();
        let mut buf = [0u8; 4096];
        while let Ok(n) = stdout.read(&mut buf) {
            if n == 0 {
                break;
            }
            let remaining = GIT_STDOUT_LIMIT.saturating_sub(collected.len());
            if remaining > 0 {
                collected.extend_from_slice(&buf[..n.min(remaining)]);
            }
        }
        let _ = tx.send(collected);
    });

    let deadline = Instant::now() + GIT_CMD_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };

    let bytes = rx.recv_timeout(Duration::from_millis(200)).ok();
    let _ = reader.join();

    let status = status?;
    if !status.success() {
        return None;
    }
    String::from_utf8(bytes?).ok()
}

fn is_git_ignored(project_dir: &Path, name: &str) -> bool {
    git_stdout(project_dir, &["check-ignore", "-q", name], false).is_some()
}

fn find_js_lockfile(project_dir: &Path, home_key: Option<&Path>) -> Option<PathBuf> {
    let mut current = Some(project_dir);
    for _ in 0..=LOCKFILE_MAX_ANCESTORS {
        let Some(dir) = current else {
            break;
        };
        if let Some(hk) = home_key
            && canonical_key(dir) == hk
        {
            break;
        }
        for lockfile in JS_LOCKFILES {
            let candidate = dir.join(lockfile);
            if is_real_file(&candidate) {
                return Some(candidate);
            }
        }
        // Stop walking up once we have checked the repository root.
        if fs::symlink_metadata(dir.join(".git")).is_ok() {
            break;
        }
        current = dir.parent();
    }
    None
}

fn has_build_output_marker(project_dir: &Path, _artifact_dir: &Path) -> bool {
    for marker in PROJECT_MARKER_FILES {
        if is_real_file(&project_dir.join(marker)) {
            return true;
        }
    }
    has_file_named(project_dir, |name| {
        PROJECT_MARKER_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
    })
}

fn has_file_starting(dir: &Path, prefix: &str) -> bool {
    has_file_named(dir, |name| name.starts_with(prefix))
}

/// Whether `dir` directly holds a regular file whose name matches.
fn has_file_named(dir: &Path, matches: impl Fn(&str) -> bool) -> bool {
    fs::read_dir(dir).is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            entry.file_type().is_ok_and(|ft| ft.is_file())
                && entry.file_name().to_str().is_some_and(&matches)
        })
    })
}

fn has_build_script_or_config(project_dir: &Path) -> bool {
    for cfg in BUILD_CONFIG_FILES {
        if is_real_file(&project_dir.join(cfg)) {
            return true;
        }
    }
    let pkg_json = project_dir.join("package.json");
    if is_real_file(&pkg_json)
        && let Ok(contents) = fs::read_to_string(&pkg_json)
        && let Ok(value) = serde_json::from_str::<serde_json::Value>(&contents)
        && value
            .get("scripts")
            .and_then(|s| s.get("build"))
            .and_then(|b| b.as_str())
            .is_some_and(|s| !s.trim().is_empty())
    {
        return true;
    }
    false
}

fn format_project_name(dir: &Path, dir_key: &Path, canonical_scratch: Option<&Path>) -> String {
    if let Some(scratch_root) = canonical_scratch
        && let Ok(rel) = dir_key.strip_prefix(scratch_root)
        && !rel.as_os_str().is_empty()
    {
        let rel_display = rel.to_string_lossy().replace('\\', "/");
        return format!("T3 scratch: {rel_display}");
    }

    dir.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| dir.to_string_lossy().into_owned())
}

fn has_rust_target_proof(project_dir: &Path, target_dir: &Path) -> bool {
    is_real_file(&project_dir.join("Cargo.toml"))
        && (is_real_file(&target_dir.join(".rustc_info.json"))
            || is_real_file(&target_dir.join("CACHEDIR.TAG"))
            || is_real_dir(&target_dir.join("debug"))
            || is_real_dir(&target_dir.join("release")))
}

fn has_node_modules_proof(project_dir: &Path, _artifact_dir: &Path) -> bool {
    is_real_file(&project_dir.join("package.json"))
}

fn has_python_venv_proof(_project_dir: &Path, venv_dir: &Path) -> bool {
    is_real_file(&venv_dir.join("pyvenv.cfg"))
}

fn has_next_proof(project_dir: &Path, _artifact_dir: &Path) -> bool {
    is_real_file(&project_dir.join("package.json"))
        || is_real_file(&project_dir.join("next.config.js"))
        || is_real_file(&project_dir.join("next.config.mjs"))
        || is_real_file(&project_dir.join("next.config.ts"))
        || is_real_file(&project_dir.join("next.config.cjs"))
}

fn has_turbo_proof(project_dir: &Path, _artifact_dir: &Path) -> bool {
    is_real_file(&project_dir.join("package.json")) || is_real_file(&project_dir.join("turbo.json"))
}

fn has_mastra_output_proof(project_dir: &Path, _artifact_dir: &Path) -> bool {
    is_real_file(&project_dir.join("package.json"))
}

/// Astronomer's Airflow CLI, also called Astro, keeps its settings in `.astro/config.yaml`.
fn has_astro_proof(project_dir: &Path, artifact_dir: &Path) -> bool {
    has_file_starting(project_dir, "astro.config.")
        && fs::symlink_metadata(artifact_dir.join("config.yaml")).is_err()
}

fn has_dotnet_project(project_dir: &Path) -> bool {
    has_file_named(project_dir, |name| {
        [".csproj", ".fsproj", ".vbproj"]
            .iter()
            .any(|extension| name.ends_with(extension))
    })
}

/// `bin` and `obj` are common names, so look for what a .NET build puts in them.
fn has_dotnet_configuration(dir: &Path) -> bool {
    is_real_dir(&dir.join("Debug")) || is_real_dir(&dir.join("Release"))
}

fn has_dotnet_obj_proof(project_dir: &Path, obj_dir: &Path) -> bool {
    has_dotnet_project(project_dir)
        && (is_real_file(&obj_dir.join("project.assets.json")) || has_dotnet_configuration(obj_dir))
}

fn has_cache_tag(_project_dir: &Path, cache_dir: &Path) -> bool {
    is_real_file(&cache_dir.join("CACHEDIR.TAG"))
}

/// Mix builds into `_build/<environment>/lib`.
fn has_mix_build_proof(project_dir: &Path, build_dir: &Path) -> bool {
    is_real_file(&project_dir.join("mix.exs"))
        && fs::read_dir(build_dir).is_ok_and(|entries| {
            entries
                .flatten()
                .any(|entry| is_real_dir(&entry.path()) && is_real_dir(&entry.path().join("lib")))
        })
}

/// Whether a package manager changed this folder in the last minute.
fn just_installed(dir: &Path, env: &DevEnv) -> bool {
    modified_secs(dir).is_some_and(|m| env.now_secs.saturating_sub(m) < INSTALL_IN_USE_SECS)
}

/// Walk path segments step-by-step ensuring no segment is a symlink and the final path is a directory.
fn resolve_real_dir_parts(base: &Path, parts: &[&str]) -> Option<PathBuf> {
    let mut current = base.to_path_buf();
    for part in parts {
        current.push(part);
        if !is_real_dir(&current) {
            return None;
        }
    }
    Some(current)
}

fn is_home_skip_dir(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    HOME_SKIP_DIRS.contains(&lower.as_str())
}

fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_dir())
}

fn is_real_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_file())
}

fn canonical_key(path: &Path) -> PathBuf {
    let resolved = dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    #[cfg(windows)]
    {
        platform::lowercase(&resolved)
    }
    #[cfg(not(windows))]
    {
        resolved
    }
}

fn modified_secs(path: &Path) -> Option<u64> {
    fs::symlink_metadata(path)
        .ok()?
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    fn make_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "storage-saver-projects-test-{}-{}-{}",
            label,
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn current_secs() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    fn test_env(home: PathBuf) -> DevEnv {
        DevEnv {
            home: Some(home),
            temp_dir: None,
            shared_tmp: None,
            claude_config_dir: None,
            claude_tmp_dir: None,
            codex_home: None,
            pi_dir: None,
            xdg_cache_home: None,
            xdg_data_home: None,
            local_app_data: None,
            uid: None,
            // Place the test clock ahead of newly created files so recency guards
            // only trigger in tests that explicitly test them.
            now_secs: current_secs() + 86_400,
        }
    }

    fn run_git(repo: &Path, args: &[&str]) {
        let output = Command::new("git")
            .args([
                "-C",
                repo.to_str().unwrap(),
                "-c",
                "user.email=test@example.com",
                "-c",
                "user.name=Test",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .expect("git must be installed for tests");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn detects_proven_artifacts_and_ignores_unproven_dirs() {
        let root = make_temp_dir("artifacts");
        let rust_proj = root.join("rust-app");
        fs::create_dir_all(rust_proj.join("target").join("debug")).unwrap();
        fs::write(rust_proj.join("Cargo.toml"), "[package]\nname = \"app\"\n").unwrap();

        let fake_target = root.join("docs");
        fs::create_dir_all(fake_target.join("target").join("debug")).unwrap();

        let js_proj = root.join("web-app");
        fs::create_dir_all(js_proj.join("node_modules")).unwrap();
        fs::create_dir_all(js_proj.join(".next")).unwrap();
        fs::create_dir_all(js_proj.join(".turbo")).unwrap();
        fs::create_dir_all(js_proj.join(".mastra").join("output")).unwrap();
        fs::create_dir_all(js_proj.join("dist")).unwrap();
        fs::create_dir_all(js_proj.join("build")).unwrap();
        fs::create_dir_all(js_proj.join("vendor")).unwrap();
        fs::write(js_proj.join("package.json"), "{}").unwrap();
        fs::write(js_proj.join("package-lock.json"), "{}").unwrap();

        let py_proj = root.join("py-app");
        fs::create_dir_all(py_proj.join(".venv")).unwrap();
        fs::write(
            py_proj.join(".venv").join("pyvenv.cfg"),
            "home = /usr/bin\n",
        )
        .unwrap();
        fs::create_dir_all(py_proj.join("venv")).unwrap();

        let config = DevScanConfig::default();
        let items = detect_projects(&test_env(root.clone()), &config, &|| false);

        let titles: Vec<&str> = items.iter().map(|item| item.title.as_str()).collect();
        assert!(titles.contains(&"rust-app / target"), "{titles:?}");
        assert!(!titles.contains(&"docs / target"), "{titles:?}");
        assert!(titles.contains(&"web-app / node_modules"), "{titles:?}");
        assert!(titles.contains(&"web-app / .next"), "{titles:?}");
        assert!(titles.contains(&"web-app / .turbo"), "{titles:?}");
        assert!(titles.contains(&"web-app / .mastra/output"), "{titles:?}");
        assert!(titles.contains(&"web-app / dist"), "{titles:?}");
        assert!(titles.contains(&"web-app / build"), "{titles:?}");
        assert!(!titles.contains(&"web-app / vendor"), "{titles:?}");
        assert!(titles.contains(&"py-app / .venv"), "{titles:?}");
        assert!(!titles.contains(&"py-app / venv"), "{titles:?}");
        assert_eq!(items.len(), 8, "{titles:?}");

        let nm = items
            .iter()
            .find(|i| i.title == "web-app / node_modules")
            .unwrap();
        assert_eq!(nm.safety, DevSafety::Safe);
        assert!(
            nm.evidence
                .as_ref()
                .unwrap()
                .reasons
                .iter()
                .any(|r| r.contains("Lockfile present"))
        );

        let dist = items.iter().find(|i| i.title == "web-app / dist").unwrap();
        assert_eq!(dist.safety, DevSafety::Review);
        assert!(
            dist.evidence
                .as_ref()
                .unwrap()
                .reasons
                .iter()
                .any(|r| r == "Not ignored by Git")
        );

        let _ = fs::remove_dir_all(&root);
    }

    fn write_all(root: &Path, files: &[&str]) {
        for file in files {
            let path = root.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        }
    }

    fn scan(root: &Path) -> Vec<DevItem> {
        detect_projects(
            &test_env(root.to_path_buf()),
            &DevScanConfig::default(),
            &|| false,
        )
    }

    /// The scan's verdict for a folder, checked against what `explain` says about it.
    fn verdict(items: &[DevItem], root: &Path, rel: &str) -> Option<DevSafety> {
        let path: PathBuf = root.join(rel).components().collect();
        let scanned = items
            .iter()
            .find(|item| item.path.as_deref() == path.to_str())
            .map(|item| (item.safety, item.command.clone()));
        let explained = evaluate_artifact_path(&path, &test_env(root.to_path_buf()))
            .map(|eval| (eval.safety, eval.command.map(str::to_owned)));
        assert_eq!(scanned, explained, "{rel}");
        assert_eq!(scanned.is_some(), artifact_proof_holds(&path), "{rel}");
        scanned.map(|(safety, _)| safety)
    }

    #[test]
    fn finds_build_folders_by_their_project_files() {
        let root = make_temp_dir("frameworks");
        write_all(
            &root,
            &[
                "nuxt/nuxt.config.ts",
                "nuxt/.nuxt/nuxt.d.ts",
                "svelte/package.json",
                "svelte/.svelte-kit/tsconfig.json",
                "astro/astro.config.mjs",
                "astro/.astro/types.d.ts",
                "parcel/package.json",
                "parcel/.parcel-cache/data.mdb",
                "angular/angular.json",
                "angular/.angular/cache/x",
                "swift/Package.swift",
                "swift/.build/workspace-state.json",
                "zig/build.zig",
                "zig/.zig-cache/x",
                "py/tox.ini",
                "py/.tox/x",
                "py/noxfile.py",
                "py/.nox/x",
                "py/.pytest_cache/CACHEDIR.TAG",
                "py/.mypy_cache/CACHEDIR.TAG",
                "py/.ruff_cache/CACHEDIR.TAG",
                "elixir/mix.exs",
                "elixir/_build/dev/lib/app/x",
                // The same names without the project or contents that identify them.
                "other/.nuxt/x",
                "other/.svelte-kit/x",
                "other/.parcel-cache/x",
                "other/.angular/cache/x",
                "other/.nx/cache/x",
                "other/.build/x",
                "other/.zig-cache/x",
                "other/zig-out/x",
                "other/Pods/x",
                "other/.tox/x",
                "other/.nox/x",
                "other/.mypy_cache/x",
                "other/_build/dev/lib/x",
                "sphinx/mix.exs",
                "sphinx/_build/html/index.html",
            ],
        );
        let items = scan(&root);
        let safe = [
            "nuxt/.nuxt",
            "svelte/.svelte-kit",
            "astro/.astro",
            "parcel/.parcel-cache",
            "angular/.angular/cache",
            "swift/.build",
            "zig/.zig-cache",
            "py/.tox",
            "py/.nox",
            "py/.pytest_cache",
            "py/.mypy_cache",
            "py/.ruff_cache",
            "elixir/_build",
        ];
        for rel in safe {
            assert_eq!(verdict(&items, &root, rel), Some(DevSafety::Safe), "{rel}");
        }
        assert_eq!(items.len(), safe.len());
        for rel in ["other/.build", "other/_build", "sphinx/_build"] {
            assert_eq!(verdict(&items, &root, rel), None, "{rel}");
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn leaves_astronomer_settings_alone() {
        let root = make_temp_dir("astronomer");
        write_all(
            &root,
            &[
                "airflow/package.json",
                "airflow/.astro/config.yaml",
                "both/astro.config.mjs",
                "both/.astro/config.yaml",
            ],
        );
        let items = scan(&root);
        assert_eq!(verdict(&items, &root, "airflow/.astro"), None);
        assert_eq!(verdict(&items, &root, "both/.astro"), None);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn nx_cache_is_only_cleared_by_nx() {
        let root = make_temp_dir("nx");
        write_all(&root, &["app/nx.json", "app/.nx/cache/run.json"]);
        let items = scan(&root);
        assert_eq!(
            verdict(&items, &root, "app/.nx/cache"),
            Some(DevSafety::Command)
        );
        assert_eq!(items[0].command.as_deref(), Some("npx nx reset"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn git_decides_for_folders_that_may_hold_kept_files() {
        let root = make_temp_dir("ignored");
        for project in ["ignored", "kept"] {
            write_all(
                &root.join(project),
                &[
                    "App.csproj",
                    "obj/project.assets.json",
                    "bin/Debug/net9.0/App.dll",
                    "build.zig",
                    "zig-out/bin/app",
                    "Podfile",
                    "Podfile.lock",
                    "Pods/Manifest.lock",
                ],
            );
            run_git(&root.join(project), &["init", "-b", "main"]);
        }
        fs::write(
            root.join("ignored/.gitignore"),
            "obj/\nbin/\nzig-out/\nPods/\n",
        )
        .unwrap();
        // Ignored, but with nothing to pin the versions.
        write_all(&root, &["ignored/ios/Podfile", "ignored/ios/Pods/x"]);
        // A script folder and a folder of 3D models beside a .NET project.
        write_all(
            &root,
            &["game/Game.csproj", "game/bin/run.sh", "game/obj/tree.obj"],
        );

        let items = scan(&root);
        for name in ["obj", "zig-out", "Pods"] {
            let ignored = verdict(&items, &root, &format!("ignored/{name}"));
            assert_eq!(ignored, Some(DevSafety::Safe), "{name}");
            let kept = verdict(&items, &root, &format!("kept/{name}"));
            assert_eq!(kept, Some(DevSafety::Review), "{name}");
        }
        for rel in ["ignored/bin", "kept/bin", "ignored/ios/Pods"] {
            assert_eq!(
                verdict(&items, &root, rel),
                Some(DevSafety::Review),
                "{rel}"
            );
        }
        assert_eq!(verdict(&items, &root, "game/bin"), None);
        assert_eq!(verdict(&items, &root, "game/obj"), None);

        // One committed file is enough to need a look.
        run_git(&root.join("ignored"), &["add", "-f", "obj"]);
        let items = scan(&root);
        assert_eq!(
            verdict(&items, &root, "ignored/obj"),
            Some(DevSafety::Review)
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn detects_node_modules_lockfile_in_project_and_monorepo_parent() {
        let root = make_temp_dir("lockfile");

        // Monorepo package with lockfile in repo root.
        let mono = root.join("mono");
        let pkg = mono.join("packages").join("web");
        fs::create_dir_all(mono.join(".git")).unwrap();
        fs::write(mono.join("pnpm-lock.yaml"), "lockfileVersion: 9\n").unwrap();
        fs::create_dir_all(pkg.join("node_modules")).unwrap();
        fs::write(pkg.join("package.json"), "{}").unwrap();

        // Standalone project without any lockfile.
        let no_lock = root.join("no-lock");
        fs::create_dir_all(no_lock.join("node_modules")).unwrap();
        fs::write(no_lock.join("package.json"), "{}").unwrap();

        // Project whose lockfile sits outside its own `.git` boundary should NOT inherit it.
        let parent_with_lock = root.join("outer");
        let nested_repo = parent_with_lock.join("inner-repo");
        fs::create_dir_all(nested_repo.join(".git")).unwrap();
        fs::write(parent_with_lock.join("yarn.lock"), "").unwrap();
        fs::create_dir_all(nested_repo.join("node_modules")).unwrap();
        fs::write(nested_repo.join("package.json"), "{}").unwrap();

        let items = detect_projects(&test_env(root.clone()), &DevScanConfig::default(), &|| {
            false
        });
        let find = |title: &str| items.iter().find(|i| i.title == title).unwrap();

        let mono_nm = find("web / node_modules");
        assert_eq!(mono_nm.safety, DevSafety::Safe);

        let no_lock_nm = find("no-lock / node_modules");
        assert_eq!(no_lock_nm.safety, DevSafety::Review);
        assert!(
            no_lock_nm
                .evidence
                .as_ref()
                .unwrap()
                .reasons
                .iter()
                .any(|r| r == "No lockfile found")
        );

        let inner_nm = find("inner-repo / node_modules");
        assert_eq!(inner_nm.safety, DevSafety::Review);

        // Freshly modified node_modules (now_secs == mtime) is treated as InUse.
        let mut live_env = test_env(root.clone());
        live_env.now_secs = current_secs();
        let live_items = detect_projects(&live_env, &DevScanConfig::default(), &|| false);
        let live_mono_nm = live_items
            .iter()
            .find(|i| i.title == "web / node_modules")
            .unwrap();
        assert_eq!(live_mono_nm.safety, DevSafety::InUse);
        assert!(live_mono_nm.evidence.as_ref().unwrap().in_use);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn evaluates_dist_build_out_with_gitignore_and_build_script() {
        let root = make_temp_dir("dist-build-out");

        // Safe: gitignored + package.json scripts.build.
        let safe_proj = root.join("safe-app");
        fs::create_dir_all(safe_proj.join("dist")).unwrap();
        fs::write(
            safe_proj.join("package.json"),
            r#"{"scripts":{"build":"vite build"}}"#,
        )
        .unwrap();
        fs::write(safe_proj.join(".gitignore"), "dist/\nout/\n").unwrap();
        fs::create_dir_all(safe_proj.join("out")).unwrap();
        run_git(&safe_proj, &["init", "-b", "main"]);

        // Review: gitignored, but no build script or config.
        let no_script = root.join("no-script");
        fs::create_dir_all(no_script.join("dist")).unwrap();
        fs::write(no_script.join("package.json"), r#"{"name":"x"}"#).unwrap();
        fs::write(no_script.join(".gitignore"), "dist/\n").unwrap();
        run_git(&no_script, &["init", "-b", "main"]);

        // Review: has build script, but NOT gitignored.
        let not_ignored = root.join("not-ignored");
        fs::create_dir_all(not_ignored.join("build")).unwrap();
        fs::write(
            not_ignored.join("package.json"),
            r#"{"scripts":{"build":"tsc"}}"#,
        )
        .unwrap();
        run_git(&not_ignored, &["init", "-b", "main"]);

        // Safe in monorepo subdir: gitignored by repo root .gitignore + tsconfig.json.
        let mono = root.join("mono");
        let sub = mono.join("packages").join("lib");
        fs::create_dir_all(sub.join("dist")).unwrap();
        fs::write(mono.join(".gitignore"), "**/dist/\n").unwrap();
        fs::write(sub.join("tsconfig.json"), "{}").unwrap();
        run_git(&mono, &["init", "-b", "main"]);

        let items = detect_projects(&test_env(root.clone()), &DevScanConfig::default(), &|| {
            false
        });
        let find = |title: &str| items.iter().find(|i| i.title == title).unwrap();

        assert_eq!(find("safe-app / dist").safety, DevSafety::Safe);
        assert_eq!(find("safe-app / out").safety, DevSafety::Safe);
        assert!(artifact_proof_holds(&safe_proj.join("dist")));
        assert!(artifact_proof_holds(&safe_proj.join("out")));

        let ns = find("no-script / dist");
        assert_eq!(ns.safety, DevSafety::Review);
        assert!(
            ns.evidence
                .as_ref()
                .unwrap()
                .reasons
                .iter()
                .any(|r| r == "No build script or config found")
        );

        let ni = find("not-ignored / build");
        assert_eq!(ni.safety, DevSafety::Review);
        assert!(
            ni.evidence
                .as_ref()
                .unwrap()
                .reasons
                .iter()
                .any(|r| r == "Not ignored by Git")
        );

        assert_eq!(find("lib / dist").safety, DevSafety::Safe);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn detects_linked_worktree_and_its_build_artifacts() {
        let root = make_temp_dir("worktree");
        let wt = root.join("my-wt");
        fs::create_dir_all(wt.join("target").join("debug")).unwrap();
        fs::write(wt.join("Cargo.toml"), "[package]\n").unwrap();
        let admin = root
            .join("main-repo")
            .join(".git")
            .join("worktrees")
            .join("my-wt");
        fs::create_dir_all(&admin).unwrap();
        fs::write(wt.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();

        let normal_repo = root.join("normal-repo");
        fs::create_dir_all(normal_repo.join(".git")).unwrap();
        fs::create_dir_all(normal_repo.join("node_modules")).unwrap();
        fs::write(normal_repo.join("package.json"), "{}").unwrap();
        fs::write(normal_repo.join("package-lock.json"), "{}").unwrap();

        let items = detect_projects(&test_env(root.clone()), &DevScanConfig::default(), &|| {
            false
        });
        assert_eq!(items.len(), 3, "{items:?}");

        let wt_item = items
            .iter()
            .find(|item| item.kind == DevItemKind::GitWorktree)
            .unwrap();
        assert_eq!(wt_item.title, "my-wt (worktree)");
        assert_eq!(wt_item.safety, DevSafety::Command);
        assert_eq!(wt_item.reclaimable, ReclaimableSize::NotApplicable);
        assert!(
            wt_item
                .command
                .as_deref()
                .is_some_and(|cmd| cmd.starts_with("git -C ") && !cmd.contains("--force"))
        );
        let ev = wt_item.evidence.as_ref().unwrap();
        assert_eq!(ev.owner.as_deref(), Some("project"));
        assert_eq!(ev.project_exists, Some(true));
        assert_eq!(
            ev.safe_parts,
            vec![wt.join("target").to_string_lossy().into_owned()]
        );

        let wt_target = items
            .iter()
            .find(|item| item.title == "my-wt / target")
            .unwrap();
        assert_eq!(wt_target.kind, DevItemKind::ProjectArtifact);
        assert_eq!(wt_target.safety, DevSafety::Safe);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn inspects_real_worktrees_for_dirty_unpushed_detached_stash_and_prunable() {
        let root = make_temp_dir("git-worktree-real");
        let remote = root.join("remote.git");
        let main = root.join("main");
        fs::create_dir_all(&remote).unwrap();
        fs::create_dir_all(&main).unwrap();

        run_git(&remote, &["init", "--bare", "-b", "main"]);
        run_git(&main, &["init", "-b", "main"]);
        run_git(
            &main,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        fs::write(main.join("README.md"), "init\n").unwrap();
        run_git(&main, &["add", "."]);
        run_git(&main, &["commit", "-m", "initial"]);
        run_git(&main, &["push", "-u", "origin", "main"]);

        // 1. Dirty + unpushed worktree inside `.claude/worktrees/dirty-wt`
        let dirty_wt = main.join(".claude").join("worktrees").join("dirty-wt");
        fs::create_dir_all(dirty_wt.parent().unwrap()).unwrap();
        run_git(
            &main,
            &[
                "worktree",
                "add",
                "-b",
                "feat/dirty",
                dirty_wt.to_str().unwrap(),
            ],
        );
        fs::write(dirty_wt.join("new.txt"), "unpushed\n").unwrap();
        run_git(&dirty_wt, &["add", "new.txt"]);
        run_git(&dirty_wt, &["commit", "-m", "unpushed commit"]);
        fs::write(dirty_wt.join("a.txt"), "1").unwrap();
        fs::write(dirty_wt.join("b.txt"), "2").unwrap();
        fs::create_dir_all(dirty_wt.join("node_modules")).unwrap();
        fs::write(dirty_wt.join("package.json"), "{}").unwrap();
        fs::write(dirty_wt.join("package-lock.json"), "{}").unwrap();

        // 2. Detached HEAD worktree with an orphan commit
        let detached_wt = root.join("detached-wt");
        run_git(
            &main,
            &["worktree", "add", "--detach", detached_wt.to_str().unwrap()],
        );
        fs::write(detached_wt.join("orphan.txt"), "x").unwrap();
        run_git(&detached_wt, &["add", "orphan.txt"]);
        run_git(&detached_wt, &["commit", "-m", "detached commit"]);

        // 3. Clean worktree pushed to origin, then add a stash on main (shared across repo)
        let prunable_wt = root.join("gone-wt");
        run_git(
            &main,
            &[
                "worktree",
                "add",
                "-b",
                "feat/gone",
                prunable_wt.to_str().unwrap(),
            ],
        );
        fs::remove_dir_all(&prunable_wt).unwrap();

        // Stash in main repo so worktrees see a stash
        fs::write(main.join("README.md"), "modified for stash\n").unwrap();
        run_git(&main, &["stash", "push", "-m", "temp"]);

        let env = test_env(root.clone());
        let dirty_info = inspect_worktree(&dirty_wt, &env).unwrap();
        assert_eq!(dirty_info.owner, "claude");
        assert!(dirty_info.main_exists);
        assert!(
            dirty_info.uncommitted_count >= 2,
            "{:?}",
            dirty_info.reasons
        );
        assert!(dirty_info.unpushed_commits, "{:?}", dirty_info.reasons);
        assert!(dirty_info.has_stashes, "{:?}", dirty_info.reasons);
        assert!(
            dirty_info
                .command
                .as_deref()
                .is_some_and(|c| c.starts_with("git -C ") && !c.contains("--force"))
        );

        let detached_info = inspect_worktree(&detached_wt, &env).unwrap();
        assert!(
            detached_info.detached_unpushed_commits,
            "{:?}",
            detached_info.reasons
        );
        assert!(
            detached_info
                .reasons
                .iter()
                .any(|r| r.contains("detached HEAD"))
        );

        // Full walk discovers dirty-wt, detached-wt, dirty-wt/node_modules, AND prunable gone-wt.
        let items = detect_projects(&env, &DevScanConfig::default(), &|| false);
        let dirty_item = items
            .iter()
            .find(|i| i.title == "dirty-wt (worktree)")
            .unwrap();
        assert_eq!(
            dirty_item.evidence.as_ref().unwrap().owner.as_deref(),
            Some("claude")
        );
        assert!(
            dirty_item
                .evidence
                .as_ref()
                .unwrap()
                .safe_parts
                .iter()
                .any(|p| p.ends_with("node_modules"))
        );
        assert!(items.iter().any(|i| i.title == "dirty-wt / node_modules"));

        let prunable_item = items
            .iter()
            .find(|i| i.title == "gone-wt (stale worktree)")
            .unwrap();
        assert_eq!(prunable_item.path, None);
        assert_eq!(prunable_item.safety, DevSafety::Command);
        assert!(
            prunable_item
                .command
                .as_deref()
                .is_some_and(|c| c.contains("worktree prune"))
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn discovers_t3_scratch_and_deduplicates_overlapping_roots() {
        let root = make_temp_dir("t3");
        let scratch_proj = root.join(".t3").join("scratch").join("demo");
        fs::create_dir_all(scratch_proj.join("target").join("release")).unwrap();
        fs::write(scratch_proj.join("Cargo.toml"), "[package]\n").unwrap();

        let config = DevScanConfig {
            extra_project_roots: vec![root.join(".t3").join("scratch")],
            ..DevScanConfig::default()
        };
        let items = detect_projects(&test_env(root.clone()), &config, &|| false);
        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(items[0].title, "T3 scratch: demo / target");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn skips_home_library_and_arbitrary_hidden_dirs() {
        let root = make_temp_dir("skip");
        let lib_proj = root.join("Library").join("proj");
        fs::create_dir_all(lib_proj.join("node_modules")).unwrap();
        fs::write(lib_proj.join("package.json"), "{}").unwrap();

        let hidden_proj = root.join(".cache").join("proj");
        fs::create_dir_all(hidden_proj.join("node_modules")).unwrap();
        fs::write(hidden_proj.join("package.json"), "{}").unwrap();

        let items = detect_projects(&test_env(root.clone()), &DevScanConfig::default(), &|| {
            false
        });
        assert!(items.is_empty(), "{items:?}");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn does_not_recurse_inside_detected_artifact_dirs() {
        let root = make_temp_dir("no-recurse");
        let proj = root.join("app");
        fs::create_dir_all(
            proj.join("node_modules")
                .join("nested")
                .join("node_modules"),
        )
        .unwrap();
        fs::write(proj.join("package.json"), "{}").unwrap();
        fs::write(
            proj.join("node_modules")
                .join("nested")
                .join("package.json"),
            "{}",
        )
        .unwrap();

        let items = detect_projects(&test_env(root.clone()), &DevScanConfig::default(), &|| {
            false
        });
        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(items[0].title, "app / node_modules");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn respects_max_depth() {
        let root = make_temp_dir("depth");
        let mut deep = root.clone();
        for i in 1..=8 {
            deep = deep.join(format!("d{i}"));
        }
        fs::create_dir_all(deep.join("node_modules")).unwrap();
        fs::write(deep.join("package.json"), "{}").unwrap();

        let too_deep = deep.join("d9");
        fs::create_dir_all(too_deep.join("node_modules")).unwrap();
        fs::write(too_deep.join("package.json"), "{}").unwrap();

        let items = detect_projects(&test_env(root.clone()), &DevScanConfig::default(), &|| {
            false
        });
        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(items[0].title, "d8 / node_modules");

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn ignores_symlinked_artifact_and_mastra_parent() {
        use std::os::unix::fs::symlink;

        let root = make_temp_dir("symlink");
        let outside = make_temp_dir("outside");
        fs::create_dir_all(outside.join("output")).unwrap();

        let proj = root.join("app");
        fs::create_dir_all(&proj).unwrap();
        fs::write(proj.join("package.json"), "{}").unwrap();
        symlink(&outside, proj.join("node_modules")).unwrap();
        symlink(&outside, proj.join(".mastra")).unwrap();

        let items = detect_projects(&test_env(root.clone()), &DevScanConfig::default(), &|| {
            false
        });
        assert!(items.is_empty(), "{items:?}");

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
    }

    fn make_worktree(main: &Path, worktree: &Path) {
        let admin = main.join(".git").join("worktrees").join("wt");
        fs::create_dir_all(&admin).unwrap();
        fs::create_dir_all(worktree).unwrap();
        fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", admin.display()),
        )
        .unwrap();
    }

    #[test]
    fn worktree_commands_are_shell_safe() {
        assert_eq!(shell_quote("/a/it's", false).unwrap(), r"'/a/it'\''s'");
        assert_eq!(shell_quote("/a/$(x)`y`", false).unwrap(), "'/a/$(x)`y`'");
        assert_eq!(shell_quote("C:/a b", true).unwrap(), "\"C:/a b\"");
        assert_eq!(shell_quote("C:/$(x)", true), None);
        assert_eq!(shell_quote("/a\nrm -rf ~", false), None);

        let root = make_temp_dir("quote");
        let main = root.join("main");
        let wt = root.join("it's $(boom)");
        make_worktree(&main, &wt);
        let command = worktree_remove_command(&wt);
        if cfg!(windows) {
            assert_eq!(command, None);
        } else {
            let command = command.unwrap();
            let expected = format!(
                "git -C '{}' worktree remove '{}'",
                main.display(),
                wt.display().to_string().replace('\'', "'\\''")
            );
            assert_eq!(command, expected);
            assert!(!command.contains("--force"));
        }

        // Main repository gone: no command, and the item is kept.
        fs::remove_dir_all(&main).unwrap();
        assert_eq!(worktree_remove_command(&wt), None);
        let items = detect_projects(&test_env(root.clone()), &DevScanConfig::default(), &|| {
            false
        });
        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(items[0].safety, DevSafety::Keep);
        assert_eq!(items[0].command, None);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn finds_worktrees_in_hidden_tool_dirs() {
        let root = make_temp_dir("hidden-wt");
        let project = root.join("app");
        make_worktree(
            &project,
            &project.join(".claude").join("worktrees").join("a"),
        );
        make_worktree(
            &project,
            &project
                .join(".codex")
                .join("worktrees")
                .join("id")
                .join("b"),
        );
        make_worktree(
            &project,
            &project.join(".cursor").join("worktrees").join("c"),
        );
        make_worktree(
            &project,
            &project.join(".opencode").join("worktrees").join("d"),
        );

        let items = detect_projects(&test_env(root.clone()), &DevScanConfig::default(), &|| {
            false
        });
        let mut titles: Vec<&str> = items.iter().map(|item| item.title.as_str()).collect();
        titles.sort_unstable();
        assert_eq!(
            titles,
            [
                "a (worktree)",
                "b (worktree)",
                "c (worktree)",
                "d (worktree)"
            ]
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cancelled_project_walk_finds_nothing() {
        let root = make_temp_dir("cancel");
        let project = root.join("app");
        fs::create_dir_all(project.join("node_modules")).unwrap();
        fs::write(project.join("package.json"), "{}").unwrap();

        let items = detect_projects(&test_env(root.clone()), &DevScanConfig::default(), &|| true);
        assert!(items.is_empty(), "{items:?}");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn detects_merged_cherry_picked_dirty_unmerged_and_gone_worktrees() {
        let root = make_temp_dir("merge-status");
        let main = root.join("main");
        fs::create_dir_all(&main).unwrap();
        run_git(&main, &["init", "-b", "main"]);
        fs::write(main.join("README.md"), "base\n").unwrap();
        run_git(&main, &["add", "."]);
        run_git(&main, &["commit", "-m", "initial"]);

        // 1. Regular merge worktree (clean)
        let wt_merged = root.join("wt-merged");
        run_git(
            &main,
            &[
                "worktree",
                "add",
                "-b",
                "feat/merged",
                wt_merged.to_str().unwrap(),
            ],
        );
        fs::write(wt_merged.join("merged.txt"), "m\n").unwrap();
        run_git(&wt_merged, &["add", "."]);
        run_git(&wt_merged, &["commit", "-m", "feat merged"]);
        run_git(
            &main,
            &["merge", "--no-ff", "feat/merged", "-m", "merge feat"],
        );

        // 2. Cherry-picked worktree (clean, different SHA, same patch)
        let wt_cp = root.join("wt-cp");
        run_git(
            &main,
            &["worktree", "add", "-b", "feat/cp", wt_cp.to_str().unwrap()],
        );
        fs::write(wt_cp.join("cp.txt"), "cherry\n").unwrap();
        run_git(&wt_cp, &["add", "."]);
        run_git(&wt_cp, &["commit", "-m", "feat cp"]);
        run_git(&main, &["cherry-pick", "feat/cp"]);

        // 3. Dirty merged worktree
        let wt_dirty_merged = root.join("wt-dirty-merged");
        run_git(
            &main,
            &[
                "worktree",
                "add",
                "-b",
                "feat/dirty-merged",
                wt_dirty_merged.to_str().unwrap(),
            ],
        );
        fs::write(wt_dirty_merged.join("dm.txt"), "dm\n").unwrap();
        run_git(&wt_dirty_merged, &["add", "."]);
        run_git(&wt_dirty_merged, &["commit", "-m", "feat dm"]);
        run_git(
            &main,
            &[
                "merge",
                "--no-ff",
                "feat/dirty-merged",
                "-m",
                "merge feat dm",
            ],
        );
        fs::write(wt_dirty_merged.join("untracked.txt"), "dirty\n").unwrap();

        // 4. Unmerged worktree
        let wt_unmerged = root.join("wt-unmerged");
        run_git(
            &main,
            &[
                "worktree",
                "add",
                "-b",
                "feat/unmerged",
                wt_unmerged.to_str().unwrap(),
            ],
        );
        fs::write(wt_unmerged.join("wip.txt"), "wip\n").unwrap();
        run_git(&wt_unmerged, &["add", "."]);
        run_git(&wt_unmerged, &["commit", "-m", "feat wip"]);

        // Main repo itself is on default branch — never reported as merged.
        let main_status = inspect_git_merge_status(&main);
        assert!(main_status.on_default_branch);
        assert_eq!(main_status.branch.as_deref(), Some("main"));
        assert_eq!(main_status.merged_into, None);

        let env = test_env(root.clone());
        let items = detect_projects(&env, &DevScanConfig::default(), &|| false);
        let find = |title: &str| {
            items
                .iter()
                .find(|i| i.title == title)
                .unwrap_or_else(|| panic!("missing {title} in {items:?}"))
        };

        let merged_item = find("wt-merged (worktree)");
        assert_eq!(merged_item.safety, DevSafety::Command);
        assert_eq!(merged_item.subtitle, "Merged into main");
        let merged_ev = merged_item.evidence.as_ref().unwrap();
        assert_eq!(merged_ev.branch.as_deref(), Some("feat/merged"));
        assert_eq!(merged_ev.merged_into.as_deref(), Some("main"));
        assert_eq!(merged_ev.state.as_deref(), Some("merged"));
        assert_eq!(
            merged_ev.suggested_action.as_deref(),
            Some("remove_worktree")
        );
        assert!(
            merged_ev
                .reasons
                .iter()
                .any(|r| r.contains("already merged"))
        );

        let cp_item = find("wt-cp (worktree)");
        assert_eq!(cp_item.safety, DevSafety::Command);
        let cp_ev = cp_item.evidence.as_ref().unwrap();
        assert_eq!(cp_ev.branch.as_deref(), Some("feat/cp"));
        assert_eq!(cp_ev.merged_into.as_deref(), Some("main"));
        assert_eq!(cp_ev.state.as_deref(), Some("merged"));
        assert_eq!(cp_ev.suggested_action.as_deref(), Some("remove_worktree"));
        assert!(
            !cp_ev
                .reasons
                .iter()
                .any(|r| r.contains("branch not pushed")),
            "{:?}",
            cp_ev.reasons
        );

        let dm_item = find("wt-dirty-merged (worktree)");
        assert_eq!(dm_item.safety, DevSafety::Review);
        let dm_ev = dm_item.evidence.as_ref().unwrap();
        assert_eq!(dm_ev.merged_into.as_deref(), Some("main"));
        assert_eq!(dm_ev.state.as_deref(), Some("merged"));
        assert_eq!(dm_ev.suggested_action.as_deref(), Some("review"));
        assert!(dm_ev.reasons.iter().any(|r| r.contains("already merged")));
        assert!(dm_ev.reasons.iter().any(|r| r.contains("uncommitted")));

        let unmerged_item = find("wt-unmerged (worktree)");
        assert_eq!(unmerged_item.safety, DevSafety::Review);
        let unmerged_ev = unmerged_item.evidence.as_ref().unwrap();
        assert_eq!(unmerged_ev.branch.as_deref(), Some("feat/unmerged"));
        assert_eq!(unmerged_ev.merged_into, None);
        assert_eq!(unmerged_ev.suggested_action.as_deref(), Some("review"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn detects_upstream_gone_without_merge() {
        let root = make_temp_dir("upstream-gone");
        let remote = root.join("remote.git");
        let main = root.join("main");
        fs::create_dir_all(&remote).unwrap();
        fs::create_dir_all(&main).unwrap();

        run_git(&remote, &["init", "--bare", "-b", "main"]);
        run_git(&main, &["init", "-b", "main"]);
        run_git(
            &main,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        fs::write(main.join("README.md"), "init\n").unwrap();
        run_git(&main, &["add", "."]);
        run_git(&main, &["commit", "-m", "initial"]);
        run_git(&main, &["push", "-u", "origin", "main"]);

        let wt = root.join("wt-gone-branch");
        run_git(
            &main,
            &[
                "worktree",
                "add",
                "-b",
                "feat/squashed",
                wt.to_str().unwrap(),
            ],
        );
        fs::write(wt.join("squashed.txt"), "s\n").unwrap();
        run_git(&wt, &["add", "."]);
        run_git(&wt, &["commit", "-m", "feat squashed"]);
        run_git(&wt, &["push", "-u", "origin", "feat/squashed"]);

        // Delete remote branch and prune so local tracking status becomes [gone].
        run_git(&remote, &["branch", "-D", "feat/squashed"]);
        run_git(&main, &["remote", "prune", "origin"]);

        let env = test_env(root.clone());
        let info = inspect_worktree(&wt, &env).unwrap();
        assert_eq!(info.merge_status.branch.as_deref(), Some("feat/squashed"));
        assert_eq!(info.merge_status.merged_into, None);
        assert!(info.merge_status.upstream_gone);
        assert_eq!(info.suggested_action, Some("review"));
        assert!(
            info.reasons
                .iter()
                .any(|r| r.contains("Remote tracking branch is gone"))
        );

        let _ = fs::remove_dir_all(&root);
    }
}
