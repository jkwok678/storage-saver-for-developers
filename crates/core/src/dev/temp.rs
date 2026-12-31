//! Temporary file and Claude Code temp session detection.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, Metadata};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

use rayon::prelude::*;

use super::projects::{
    format_merged_label, inspect_git_merge_status, inspect_standalone_git_repo, inspect_worktree,
    is_linked_worktree, worktree_remove_command,
};
use super::trash::{CLAUDE_IN_USE_SECS, active_claude_sessions};
use super::types::{
    DevEnv, DevEvidence, DevGroup, DevItem, DevItemKind, DevSafety, DevScanConfig, ReclaimableSize,
};
use crate::platform;

const DAY_SECS: u64 = 86_400;
const EPHEMERAL_SESSION_DIRS: &[&str] = &["tasks", "tool-results", "bash-edit-diff"];
/// Inspection limits. A tree that exceeds them is reported as incomplete, never as Safe.
const INSPECT_MAX_DEPTH: usize = 64;
const INSPECT_MAX_ENTRIES: usize = 1_000_000;
const MAX_GIT_STATUS_CHECKS: usize = 3;
const GIT_STATUS_TIMEOUT: Duration = Duration::from_millis(1500);
const GIT_FILE_READ_LIMIT: u64 = 4096;

const SKIP_EXACT: &[&str] = &[
    "audiocomponentregistrar",
    "audioconverterservice",
    "csexattrcryptoservice",
    "crashhandlerservice",
    "reportcrashservice",
    "sandboxhelper",
    "statuskitagent",
    "diagnostics",
    ".addressbooklocks",
    ".links",
    "cc-socks",
];

const SKIP_PREFIXES: &[&str] = &[
    "com.apple.",
    "temporarydirectory.",
    "ccd-ssh.",
    "ssh-",
    "claude-mcp-browser-bridge-",
    "launch-",
    ".com.google.chrome.",
    ".org.chromium.",
];

const SKIP_SUFFIXES: &[&str] = &[".sock", ".lock", ".pid"];

pub(super) fn detect_temp(
    env: &DevEnv,
    config: &DevScanConfig,
    cancel: &(dyn Fn() -> bool + Sync),
) -> Vec<DevItem> {
    let claude_roots = claude_temp_roots(env);
    let mut items = detect_claude_temp_sessions(env, &claude_roots, cancel);
    detect_temp_roots(env, config, &claude_roots, cancel, &mut items);
    items
}

/// Folders that hold Claude Code temp sessions, laid out as `<root>/<project>/<session-uuid>`.
pub(super) fn claude_temp_roots(env: &DevEnv) -> Vec<PathBuf> {
    let user_dir_name = if cfg!(windows) {
        Some("claude".to_string())
    } else {
        env.uid.map(|uid| format!("claude-{uid}"))
    };

    let mut candidates = Vec::new();
    if let (Some(shared), Some(uid)) = (&env.shared_tmp, env.uid) {
        candidates.push(shared.join(format!("claude-{uid}")));
    }
    if cfg!(windows)
        && let Some(temp) = &env.temp_dir
    {
        candidates.push(temp.join("claude"));
    }
    if let Some(dir) = &env.claude_tmp_dir {
        match user_dir_name.map(|name| dir.join(name)) {
            Some(child) if is_real_dir(&child) => candidates.push(child),
            _ => candidates.push(dir.clone()),
        }
    }

    let mut seen = HashSet::new();
    candidates.retain(|root| is_real_dir(root) && seen.insert(canonical_key(root)));
    candidates
}

pub(super) fn is_session_uuid(name: &str) -> bool {
    name.len() == 36
        && name.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

struct SessionCandidate {
    dir: PathBuf,
    session_id: String,
    project_label: String,
    has_transcript: bool,
}

fn detect_claude_temp_sessions(
    env: &DevEnv,
    roots: &[PathBuf],
    cancel: &(dyn Fn() -> bool + Sync),
) -> Vec<DevItem> {
    if roots.is_empty() {
        return Vec::new();
    }
    let default_claude_dir = env.home.as_ref().map(|h| h.join(".claude"));
    let claude_config_dir = env
        .claude_config_dir
        .as_deref()
        .or(default_claude_dir.as_deref());
    let active_sessions = active_claude_sessions(claude_config_dir);

    let mut candidates = Vec::new();
    let mut seen = HashSet::new();
    for root in roots {
        let Ok(project_entries) = fs::read_dir(root) else {
            continue;
        };
        for project_entry in project_entries.flatten() {
            if cancel() {
                return Vec::new();
            }
            let project_dir = project_entry.path();
            if !is_real_dir(&project_dir) {
                continue;
            }
            let Some(encoded_project) = project_dir.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let project_label = decode_project_label(encoded_project);
            let transcript_ids = collect_transcript_ids(claude_config_dir, encoded_project);

            let Ok(session_entries) = fs::read_dir(&project_dir) else {
                continue;
            };
            for session_entry in session_entries.flatten() {
                let dir = session_entry.path();
                let Some(session_id) = dir.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if !is_session_uuid(session_id) || !is_real_dir(&dir) {
                    continue;
                }
                let session_id = session_id.to_owned();
                if !seen.insert(canonical_key(&dir)) {
                    continue;
                }
                candidates.push(SessionCandidate {
                    has_transcript: transcript_ids.contains(&session_id),
                    project_label: project_label.clone(),
                    session_id,
                    dir,
                });
            }
        }
    }

    candidates
        .into_par_iter()
        .flat_map(|candidate| {
            if cancel() {
                return Vec::new();
            }
            session_items(env, candidate, &active_sessions, cancel)
        })
        .collect()
}

fn session_items(
    env: &DevEnv,
    candidate: SessionCandidate,
    active_sessions: &HashSet<String>,
    cancel: &(dyn Fn() -> bool + Sync),
) -> Vec<DevItem> {
    let SessionCandidate {
        dir,
        session_id,
        project_label,
        has_transcript,
    } = candidate;

    let inspection = inspect_tree(&dir, true, cancel);
    if !inspection.has_files && !inspection.incomplete {
        return Vec::new();
    }
    let latest_mtime = inspection.newest_mtime;
    let is_active = active_sessions.contains(&session_id);
    let age_secs = latest_mtime.map(|m| env.now_secs.saturating_sub(m));
    let is_recently_active = !is_active && age_secs.is_some_and(|a| a < CLAUDE_IN_USE_SECS);
    let is_recent_day = !is_active && !is_recently_active && age_secs.is_some_and(|a| a < DAY_SECS);
    let in_use = is_active || is_recently_active;
    let has_git = !inspection.git_repos.is_empty() || !inspection.git_worktrees.is_empty();
    let has_original_files = inspection.original_file_count > 0;

    let findings = if has_git && !in_use {
        check_git_work(&inspection, cancel)
    } else {
        GitFindings::default()
    };

    let only_one_worktree = inspection.git_repos.is_empty() && inspection.git_worktrees.len() == 1;
    let worktree_command =
        if only_one_worktree && !in_use && !is_recent_day && !inspection.incomplete {
            worktree_remove_command(&inspection.git_worktrees[0])
        } else {
            None
        };

    let has_git_dirty = findings.uncommitted
        || findings.unpushed
        || findings.stashed
        || (findings.merged_into.is_none() && findings.any_upstream_gone);
    let clean_merged = !in_use
        && !is_recent_day
        && !inspection.incomplete
        && findings.all_merged
        && !findings.uncommitted
        && !findings.stashed
        && !findings.unverified
        && !has_original_files;

    let (safety, reclaimable) = if in_use {
        (DevSafety::InUse, ReclaimableSize::NotApplicable)
    } else if is_recent_day {
        (DevSafety::Review, ReclaimableSize::Measuring)
    } else if worktree_command.is_some() && !has_git_dirty && !has_original_files {
        (DevSafety::Command, ReclaimableSize::NotApplicable)
    } else if has_git || inspection.incomplete || has_original_files {
        (DevSafety::Review, ReclaimableSize::Measuring)
    } else {
        (DevSafety::Safe, ReclaimableSize::Measuring)
    };

    let state = if is_active {
        "running"
    } else if is_recently_active || is_recent_day {
        "recent"
    } else if findings.all_merged {
        "merged"
    } else if has_transcript {
        "resumable"
    } else {
        "orphaned"
    };

    let suggested_action = if in_use || safety == DevSafety::Keep {
        Some("keep")
    } else if is_recent_day {
        Some("review")
    } else if clean_merged && worktree_command.is_some() {
        Some("remove_worktree")
    } else if clean_merged {
        Some("delete")
    } else if safety == DevSafety::Command && worktree_command.is_some() {
        Some("remove_worktree")
    } else if safety == DevSafety::Safe {
        Some("delete")
    } else {
        Some("review")
    };

    let mut reasons = Vec::new();
    if is_active {
        reasons.push("Session process is currently running".to_string());
    } else if is_recently_active {
        reasons.push("Session changed within the last hour".to_string());
    } else if is_recent_day {
        reasons
            .push("Session changed within the last 24 hours; review before removing".to_string());
    }
    if findings.all_merged
        && let Some(base) = findings.merged_into.as_deref()
    {
        reasons.push(format_merged_label(findings.branch.as_deref(), base));
        if clean_merged && worktree_command.is_some() {
            reasons.push("Clean worktree — suggested for removal".to_string());
        } else if clean_merged {
            reasons.push("Clean checkout — suggested for removal".to_string());
        }
    }
    if !inspection.git_repos.is_empty() {
        reasons.push(format!(
            "Contains {}",
            count_label(inspection.git_repos.len(), "Git checkout", "Git checkouts")
        ));
    }
    if !inspection.git_worktrees.is_empty() {
        reasons.push(format!(
            "Contains {}",
            count_label(
                inspection.git_worktrees.len(),
                "linked Git worktree",
                "linked Git worktrees"
            )
        ));
    }
    if findings.uncommitted {
        reasons.push("Has uncommitted Git changes".to_string());
    }
    if findings.unpushed {
        reasons.push("Has unpushed Git commits".to_string());
    }
    if findings.stashed {
        reasons.push("Has Git stashes".to_string());
    }
    if !findings.all_merged && findings.any_upstream_gone {
        reasons.push("Remote tracking branch is gone (PR may be squash-merged or closed)".into());
    }
    if has_original_files {
        reasons.push(format_original_files_reason(&inspection));
    }
    if inspection.incomplete {
        reasons.push("Folder could not be fully inspected".to_string());
    }
    if !has_transcript {
        reasons.push("No matching transcript found in ~/.claude/projects".to_string());
    }

    let safe_parts: Vec<String> = inspection
        .rebuildable_dirs
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();

    let subtitle = build_session_subtitle(
        is_active,
        is_recently_active,
        latest_mtime,
        env.now_secs,
        &inspection,
        &findings,
    );
    let explanation = build_session_explanation(
        is_active,
        is_recently_active,
        is_recent_day,
        &inspection,
        &findings,
        worktree_command.is_some(),
        clean_merged,
        has_transcript,
    );
    let path_str = dir.to_string_lossy().into_owned();
    let upstream_gone = (findings.checked_count > 0
        && (findings.branch.is_some() || findings.any_upstream_gone))
        .then_some(findings.any_upstream_gone);

    let mut out = vec![DevItem {
        id: path_str.clone(),
        group: DevGroup::TempFiles,
        kind: DevItemKind::ClaudeTempSession {
            session_id: session_id.clone(),
        },
        title: format!("Claude session: {project_label}"),
        subtitle,
        explanation,
        path: Some(path_str),
        safety,
        command: worktree_command,
        allocated_bytes: None,
        reclaimable,
        modified: latest_mtime,
        evidence: Some(DevEvidence {
            owner: Some("claude".to_string()),
            session_id: Some(session_id.clone()),
            project: Some(project_label.clone()),
            project_exists: None,
            state: Some(state.to_string()),
            in_use,
            branch: findings.branch,
            merged_into: findings.merged_into,
            upstream_gone,
            suggested_action: suggested_action.map(str::to_owned),
            rebuildable_bytes: None,
            original_file_count: inspection.original_file_count,
            reasons,
            safe_parts,
        }),
    }];

    // Expose each rebuildable directory inside non-InUse, non-Safe sessions separately so
    // users can reclaim build/dependency bloat while keeping loose notes or Git checkouts.
    if !in_use && safety != DevSafety::Safe {
        for rebuildable_dir in &inspection.rebuildable_dirs {
            let dir_name = rebuildable_dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("cache");
            let rb_path = rebuildable_dir.to_string_lossy().into_owned();
            let rb_modified = fs::symlink_metadata(rebuildable_dir)
                .ok()
                .and_then(|m| modified_secs(&m));
            out.push(DevItem {
                id: rb_path.clone(),
                group: DevGroup::TempFiles,
                kind: DevItemKind::ProjectArtifact,
                title: format!("Claude scratch: {project_label} / {dir_name}"),
                subtitle: "Rebuildable folder in Claude session".to_string(),
                explanation: format!(
                    "Rebuildable `{dir_name}` folder inside a Claude session scratchpad. Safe to remove while keeping loose files in the session."
                ),
                path: Some(rb_path),
                safety: DevSafety::Safe,
                command: None,
                allocated_bytes: None,
                reclaimable: ReclaimableSize::Measuring,
                modified: rb_modified,
                evidence: Some(DevEvidence {
                    owner: Some("claude".to_string()),
                    session_id: Some(session_id.clone()),
                    project: Some(project_label.clone()),
                    project_exists: None,
                    state: Some(state.to_string()),
                    in_use: false,
                    suggested_action: Some("delete".to_string()),
                    rebuildable_bytes: None,
                    original_file_count: 0,
                    reasons: vec![format!("Rebuildable `{dir_name}` folder inside Claude session")],
                    safe_parts: Vec::new(),
                    ..Default::default()
                }),
            });
        }
    }

    out
}

fn detect_temp_roots(
    env: &DevEnv,
    config: &DevScanConfig,
    claude_roots: &[PathBuf],
    cancel: &(dyn Fn() -> bool + Sync),
    items: &mut Vec<DevItem>,
) {
    let mut seen_roots = HashSet::new();
    let mut roots = Vec::new();
    for candidate in [env.temp_dir.as_deref(), env.shared_tmp.as_deref()]
        .into_iter()
        .flatten()
    {
        if !is_real_dir(candidate) {
            continue;
        }
        let key = canonical_key(candidate);
        if seen_roots.insert(key) {
            roots.push(candidate.to_path_buf());
        }
    }

    // Never offer a folder that is, or contains, a Claude temp root or a listed session.
    let claude_dirs: Vec<PathBuf> = claude_roots
        .iter()
        .cloned()
        .chain(
            items
                .iter()
                .filter_map(|item| item.path.as_deref().map(PathBuf::from)),
        )
        .map(|path| canonical_key(&path))
        .collect();

    for root in roots {
        let Ok(entries) = fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten() {
            if cancel() {
                return;
            }
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            let ft = meta.file_type();
            if ft.is_symlink() || !(ft.is_file() || ft.is_dir()) {
                continue;
            }
            if !owned_by_current_user(&meta, env.uid) {
                continue;
            }
            let key = canonical_key(&path);
            if claude_dirs.iter().any(|dir| dir.starts_with(&key)) {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let lower = name.to_ascii_lowercase();
            if lower.starts_with("storage-saver-") || is_skipped_temp_name(&lower) {
                continue;
            }

            if ft.is_file() {
                let bytes = platform::allocated_bytes(&path, &meta);
                if bytes < config.temp_min_bytes {
                    continue;
                }
            } else if is_empty_dir(&path) {
                continue;
            }

            let modified = modified_secs(&meta);
            let is_cache = ft.is_dir() && is_safe_temp_cache(&path, &lower);
            let (safety, subtitle, explanation, command, evidence) = if ft.is_dir()
                && is_linked_worktree(&path)
                && let Some(info) = inspect_worktree(&path, env)
            {
                let safety = if info.command.is_none() || !info.main_exists {
                    DevSafety::Keep
                } else if info.in_use {
                    DevSafety::InUse
                } else if info.needs_review() {
                    DevSafety::Review
                } else {
                    DevSafety::Command
                };
                let sub = if info.merge_status.merged_into.is_some() {
                    format!("{} · {}", info.subtitle, format_age(modified, env.now_secs))
                } else {
                    format!("Temp Git worktree · {}", format_age(modified, env.now_secs))
                };
                let upstream_gone = info
                    .merge_status
                    .branch
                    .as_ref()
                    .map(|_| info.merge_status.upstream_gone);
                let main_label = info
                    .main_repo
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned());
                (
                    safety,
                    sub,
                    info.explanation,
                    info.command,
                    Some(DevEvidence {
                        owner: Some(info.owner.into()),
                        project: main_label,
                        project_exists: Some(info.main_exists),
                        state: info.state.map(str::to_owned),
                        in_use: info.in_use,
                        branch: info.merge_status.branch,
                        merged_into: info.merge_status.merged_into,
                        upstream_gone,
                        suggested_action: info.suggested_action.map(str::to_owned),
                        reasons: info.reasons,
                        ..Default::default()
                    }),
                )
            } else if ft.is_dir()
                && let Some(info) = inspect_standalone_git_repo(&path)
            {
                let (sub, explanation, state, suggested_action, reasons) =
                    summarize_standalone_git_repo(&info, true, modified, env.now_secs);
                let upstream_gone = info
                    .merge_status
                    .branch
                    .as_ref()
                    .map(|_| info.merge_status.upstream_gone);
                (
                    DevSafety::Review,
                    sub,
                    explanation,
                    None,
                    Some(DevEvidence {
                        state,
                        branch: info.merge_status.branch,
                        merged_into: info.merge_status.merged_into,
                        upstream_gone,
                        suggested_action: Some(suggested_action.into()),
                        reasons,
                        ..Default::default()
                    }),
                )
            } else if is_cache {
                let sub = match modified {
                    Some(m) => format!("Temp cache · {}", format_age(Some(m), env.now_secs)),
                    None => "Temp cache".to_string(),
                };
                (
                    DevSafety::Safe,
                    sub,
                    "Rebuilt automatically when needed.".to_string(),
                    None,
                    None,
                )
            } else {
                let sub = match modified {
                    Some(m) => format!("Unknown owner · {}", format_age(Some(m), env.now_secs)),
                    None => "Unknown owner".to_string(),
                };
                (
                    DevSafety::Review,
                    sub,
                    "Found in a temporary folder, and Storage Saver cannot confirm what created it. Use Ask AI or Reveal to inspect before removing.".to_string(),
                    None,
                    None,
                )
            };

            let reclaimable =
                if command.is_some() || safety == DevSafety::InUse || safety == DevSafety::Keep {
                    ReclaimableSize::NotApplicable
                } else {
                    ReclaimableSize::Measuring
                };
            let path_str = path.to_string_lossy().into_owned();
            items.push(DevItem {
                id: path_str.clone(),
                group: DevGroup::TempFiles,
                kind: DevItemKind::TempEntry,
                title: name.to_string(),
                subtitle,
                explanation,
                path: Some(path_str),
                safety,
                command,
                allocated_bytes: None,
                reclaimable,
                modified,
                evidence,
            });
        }
    }
}

#[derive(Default)]
pub(super) struct Inspection {
    node_modules_count: usize,
    pub(super) rebuildable_dirs: Vec<PathBuf>,
    pub(super) original_file_count: usize,
    original_ext_counts: BTreeMap<String, usize>,
    pub(super) git_repos: Vec<PathBuf>,
    pub(super) git_worktrees: Vec<PathBuf>,
    pub(super) newest_mtime: Option<u64>,
    /// Anything other than empty folders was seen.
    has_files: bool,
    /// Something could not be read, or a limit or cancellation ended the walk early.
    pub(super) incomplete: bool,
}

impl Inspection {
    /// Fully inspected, with no Git data and no loose original files.
    pub(super) fn is_plain_scratch(&self) -> bool {
        !self.incomplete
            && self.git_repos.is_empty()
            && self.git_worktrees.is_empty()
            && self.original_file_count == 0
    }

    fn note_original_file(&mut self, name: &std::ffi::OsStr) {
        self.original_file_count += 1;
        let ext = Path::new(name)
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| format!(".{}", e.to_ascii_lowercase()))
            .unwrap_or_else(|| "no extension".to_string());
        *self.original_ext_counts.entry(ext).or_insert(0) += 1;
    }

    fn note_mtime(&mut self, meta: &Metadata) {
        self.newest_mtime = self.newest_mtime.max(modified_secs(meta));
    }

    fn note_dot_git(&mut self, dir: &Path, dot_git: &Path, meta: &Metadata) {
        self.has_files = true;
        if meta.file_type().is_file() && git_file_is_worktree(dot_git) {
            self.git_worktrees.push(dir.to_path_buf());
        } else {
            self.git_repos.push(dir.to_path_buf());
        }
        if meta.file_type().is_dir() {
            self.peek(dot_git);
        }
    }

    /// Look at the immediate children of a folder that is not walked.
    fn peek(&mut self, dir: &Path) {
        let Ok(entries) = fs::read_dir(dir) else {
            self.incomplete = true;
            return;
        };
        for entry in entries {
            match entry.and_then(|e| e.metadata()) {
                Ok(meta) => {
                    self.has_files = true;
                    self.note_mtime(&meta);
                }
                Err(_) => self.incomplete = true,
            }
        }
    }
}

/// Whether `child` is a known rebuildable dependency, build output, or cache directory.
pub(super) fn is_rebuildable_dir(name: &str, child: &Path) -> bool {
    match name {
        "node_modules" | ".next" | ".turbo" | "Caches" | "__pycache__" | ".pytest_cache"
        | ".nuxt" | ".svelte-kit" | ".mypy_cache" | ".ruff_cache" | ".zig-cache" => true,
        "target" => is_cargo_output(child),
        ".venv" | "venv" => child.join("pyvenv.cfg").is_file(),
        _ => false,
    }
}

/// Walk `root` without following symlinks, recording Git data, rebuildable folders,
/// loose original files, and the newest modification time.
///
/// `skip_heavy` leaves rebuildable dependency/build/cache folders unwalked. `.git` contents
/// are never walked.
pub(super) fn inspect_tree(
    root: &Path,
    skip_heavy: bool,
    cancel: &(dyn Fn() -> bool + Sync),
) -> Inspection {
    let mut result = Inspection::default();
    match fs::symlink_metadata(root) {
        Ok(meta) => result.note_mtime(&meta),
        Err(_) => result.incomplete = true,
    }
    let mut stack = vec![(root.to_path_buf(), 0usize, false, false)];
    let mut seen_entries = 0usize;

    while let Some((dir, depth, in_ephemeral, in_git)) = stack.pop() {
        if cancel() {
            result.incomplete = true;
            break;
        }
        let dir_is_git = in_git || fs::symlink_metadata(dir.join(".git")).is_ok();
        let Ok(entries) = fs::read_dir(&dir) else {
            result.incomplete = true;
            continue;
        };
        let mut subdirs = Vec::new();
        let (mut has_head, mut has_objects, mut has_refs) = (false, false, false);
        for entry in entries {
            seen_entries += 1;
            if seen_entries > INSPECT_MAX_ENTRIES {
                result.incomplete = true;
                return result;
            }
            // `DirEntry::metadata` does not follow symlinks.
            let Ok((entry, meta)) = entry.and_then(|e| e.metadata().map(|m| (e, m))) else {
                result.incomplete = true;
                continue;
            };
            result.note_mtime(&meta);
            let name = entry.file_name();
            if name.eq_ignore_ascii_case(".git") {
                result.note_dot_git(&dir, &entry.path(), &meta);
                continue;
            }
            if !meta.file_type().is_dir() {
                result.has_files = true;
                if meta.file_type().is_file() && !in_ephemeral && !dir_is_git {
                    result.note_original_file(&name);
                }
                has_head |= name == "HEAD" && meta.file_type().is_file();
                continue;
            }
            has_objects |= name == "objects";
            has_refs |= name == "refs";
            subdirs.push((entry.path(), name));
        }

        if has_head && has_objects && has_refs {
            // A bare repository.
            result.git_repos.push(dir.clone());
            continue;
        }

        for (child, name) in subdirs {
            let name_str = name.to_str().unwrap_or("");
            let dependencies = name_str == "node_modules";
            if skip_heavy && is_rebuildable_dir(name_str, &child) {
                result.node_modules_count += usize::from(dependencies);
                result.rebuildable_dirs.push(child.clone());
                result.peek(&child);
                let dot_git = child.join(".git");
                if let Ok(meta) = fs::symlink_metadata(&dot_git) {
                    result.note_dot_git(&child, &dot_git, &meta);
                }
                continue;
            }
            let child_ephemeral =
                in_ephemeral || (depth == 0 && EPHEMERAL_SESSION_DIRS.contains(&name_str));
            if depth >= INSPECT_MAX_DEPTH {
                result.incomplete = true;
                continue;
            }
            stack.push((child, depth + 1, child_ephemeral, dir_is_git));
        }
    }

    result.rebuildable_dirs.sort();
    result
}

fn is_cargo_output(dir: &Path) -> bool {
    dir.join("CACHEDIR.TAG").is_file() || dir.join(".rustc_info.json").is_file()
}

fn git_file_is_worktree(path: &Path) -> bool {
    let Ok(file) = fs::File::open(path) else {
        return false;
    };
    let mut buf = Vec::new();
    if file
        .take(GIT_FILE_READ_LIMIT)
        .read_to_end(&mut buf)
        .is_err()
    {
        return false;
    }
    let text = String::from_utf8_lossy(&buf);
    let trimmed = text.trim_start();
    trimmed.starts_with("gitdir:")
        && (trimmed.contains("/worktrees/") || trimmed.contains("\\worktrees\\"))
}

/// Unsaved or unshared work seen in the Git checkouts of a session.
#[derive(Default)]
pub(super) struct GitFindings {
    pub(super) uncommitted: bool,
    pub(super) unpushed: bool,
    pub(super) stashed: bool,
    pub(super) unverified: bool,
    pub(super) all_merged: bool,
    pub(super) branch: Option<String>,
    pub(super) merged_into: Option<String>,
    pub(super) any_upstream_gone: bool,
    pub(super) checked_count: usize,
}

pub(super) fn check_git_work(
    inspection: &Inspection,
    cancel: &(dyn Fn() -> bool + Sync),
) -> GitFindings {
    let repos: Vec<&PathBuf> = inspection
        .git_repos
        .iter()
        .chain(&inspection.git_worktrees)
        .collect();
    let mut findings = GitFindings {
        unverified: inspection.incomplete || repos.len() > MAX_GIT_STATUS_CHECKS,
        ..GitFindings::default()
    };
    let mut all_merged = !repos.is_empty() && !findings.unverified;
    let mut first_branch: Option<String> = None;
    let mut first_merged_branch: Option<String> = None;

    for repo in repos.into_iter().take(MAX_GIT_STATUS_CHECKS) {
        if cancel() {
            findings.unverified = true;
            all_merged = false;
            break;
        }
        let merge = inspect_git_merge_status(repo);
        findings.checked_count += 1;
        if first_branch.is_none() && merge.branch.is_some() {
            first_branch = merge.branch.clone();
        }
        if merge.upstream_gone {
            findings.any_upstream_gone = true;
        }
        if let Some(ref base) = merge.merged_into {
            if findings.merged_into.is_none() {
                findings.merged_into = Some(base.clone());
                first_merged_branch = merge.branch.clone();
            }
        } else {
            all_merged = false;
        }

        let mut checks: Vec<(&[&str], &mut bool)> = vec![
            (&["status", "--porcelain"], &mut findings.uncommitted),
            (&["stash", "list"], &mut findings.stashed),
        ];
        if merge.merged_into.is_none() {
            checks.push((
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
                &mut findings.unpushed,
            ));
        }
        for (args, found) in checks {
            match (!cancel()).then(|| git_has_output(repo, args)).flatten() {
                Some(has_output) => *found |= has_output,
                None => {
                    findings.unverified = true;
                    all_merged = false;
                }
            }
        }
    }

    findings.branch = if findings.merged_into.is_some() {
        first_merged_branch
    } else {
        first_branch
    };
    findings.all_merged = all_merged && findings.checked_count > 0;
    findings
}

/// Build user-facing summary fields for a standalone Git checkout (`.git` dir).
pub(super) fn summarize_standalone_git_repo(
    info: &super::projects::StandaloneGitInfo,
    is_temp_or_scratch: bool,
    modified: Option<u64>,
    now_secs: u64,
) -> (String, String, Option<String>, &'static str, Vec<String>) {
    let age = format_age(modified, now_secs);
    let mut reasons = Vec::new();
    let state = info
        .merge_status
        .merged_into
        .as_ref()
        .map(|_| "merged".to_string());

    if let Some(base) = info.merge_status.merged_into.as_deref() {
        let merged_msg = format_merged_label(info.merge_status.branch.as_deref(), base);
        reasons.push(merged_msg.clone());
        if info.uncommitted_count == 1 {
            reasons.push("1 uncommitted file".into());
        } else if info.uncommitted_count > 1 {
            reasons.push(format!("{} uncommitted files", info.uncommitted_count));
        }
        if info.has_stashes {
            reasons.push("stashed changes".into());
        }
        if !info.git_checked {
            reasons.push("Git status could not be fully verified".into());
        }
        let sub = format!("Merged into {base} · {age}");
        if is_temp_or_scratch && info.is_clean() {
            reasons.push("Clean checkout — suggested for removal".into());
            let explanation = match info.merge_status.branch.as_deref() {
                Some(b) => format!(
                    "Temporary Git checkout on branch '{b}' is already merged into {base} with no uncommitted changes — suggested for removal."
                ),
                None => format!(
                    "Temporary Git checkout at HEAD is already merged into {base} with no uncommitted changes — suggested for removal."
                ),
            };
            (sub, explanation, state, "delete", reasons)
        } else {
            let explanation = if is_temp_or_scratch {
                format!("{merged_msg}, but review uncommitted changes or stashes before removing.")
            } else {
                format!(
                    "{merged_msg}. This is a standalone Git repository; review before removing."
                )
            };
            (sub, explanation, state, "review", reasons)
        }
    } else {
        if info.uncommitted_count == 1 {
            reasons.push("1 uncommitted file".into());
        } else if info.uncommitted_count > 1 {
            reasons.push(format!("{} uncommitted files", info.uncommitted_count));
        }
        if info.unpushed_commits {
            reasons.push("Has unpushed Git commits".into());
        }
        if info.has_stashes {
            reasons.push("stashed changes".into());
        }
        if info.merge_status.upstream_gone {
            reasons
                .push("Remote tracking branch is gone (PR may be squash-merged or closed)".into());
        }
        if reasons.is_empty() {
            if is_temp_or_scratch {
                reasons.push("Temporary Git checkout; review before removing".into());
            } else {
                reasons.push("Standalone Git repository; review before removing".into());
            }
        }
        let sub = if is_temp_or_scratch {
            format!("Temp Git checkout · {age}")
        } else {
            "Git repository".into()
        };
        let explanation = if is_temp_or_scratch {
            "Temporary Git checkout found in a temp or scratch folder. Review before removing."
                .into()
        } else {
            "Standalone Git repository. Storage Saver never suggests deleting a main repository automatically."
                .into()
        };
        (sub, explanation, state, "review", reasons)
    }
}

/// Run a read-only Git command and report whether it printed anything; `None` if it failed.
pub(super) fn git_has_output(repo: &Path, args: &[&str]) -> Option<bool> {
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
    // Do not let a broken checkout fall through to a repository above it.
    if let Some(parent) = repo.parent() {
        cmd.env("GIT_CEILING_DIRECTORIES", parent);
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd.spawn().ok()?;
    let stdout = child.stdout.take()?;
    let (tx, rx) = mpsc::channel();

    let reader = thread::spawn(move || {
        let mut buf = [0u8; 4096];
        let mut has_output = false;
        let mut stdout = stdout;
        while let Ok(n) = stdout.read(&mut buf) {
            if n == 0 {
                break;
            }
            if !has_output && buf[..n].iter().any(|b| !b.is_ascii_whitespace()) {
                has_output = true;
            }
        }
        let _ = tx.send(has_output);
    });

    let deadline = Instant::now() + GIT_STATUS_TIMEOUT;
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

    let has_output = rx.recv_timeout(Duration::from_millis(200)).ok();
    let _ = reader.join();

    let status = status?;
    if !status.success() {
        return None;
    }
    has_output
}

pub(super) fn collect_transcript_ids(
    claude_config_dir: Option<&Path>,
    encoded_project: &str,
) -> HashSet<String> {
    let mut ids = HashSet::new();
    let Some(config_dir) = claude_config_dir else {
        return ids;
    };
    let project_transcripts = config_dir.join("projects").join(encoded_project);
    if !is_real_dir(&project_transcripts) {
        return ids;
    }
    let Ok(entries) = fs::read_dir(project_transcripts) else {
        return ids;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            continue;
        }
        if path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"))
            && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
        {
            ids.insert(stem.to_owned());
        }
    }
    ids
}

pub(super) fn decode_project_label(encoded: &str) -> String {
    for prefix in ["-Users-", "-home-"] {
        if let Some(head) = encoded.get(..prefix.len())
            && head.eq_ignore_ascii_case(prefix)
            && let Some((_, after_user)) = encoded[prefix.len()..].split_once('-')
        {
            let trimmed = match after_user.get(.."projects-".len()) {
                Some(p) if p.eq_ignore_ascii_case("projects-") => &after_user["projects-".len()..],
                _ => after_user,
            };
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
    }
    encoded.to_owned()
}

pub(super) fn format_original_files_reason(inspection: &Inspection) -> String {
    let mut exts: Vec<(&str, usize)> = inspection
        .original_ext_counts
        .iter()
        .map(|(ext, count)| (ext.as_str(), *count))
        .collect();
    exts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    let sample: Vec<String> = exts
        .into_iter()
        .take(3)
        .map(|(ext, count)| format!("{count} {ext}"))
        .collect();
    let label = count_label(
        inspection.original_file_count,
        "loose original file",
        "loose original files",
    );
    if sample.is_empty() {
        format!("Contains {label} outside rebuildable folders")
    } else {
        format!(
            "Contains {label} ({}) outside rebuildable folders",
            sample.join(", ")
        )
    }
}

fn build_session_subtitle(
    is_active: bool,
    is_recently_active: bool,
    latest_mtime: Option<u64>,
    now_secs: u64,
    inspection: &Inspection,
    findings: &GitFindings,
) -> String {
    if is_active {
        return "Running now".to_string();
    }
    if is_recently_active {
        return format!("{} · recently active", format_age(latest_mtime, now_secs));
    }
    let mut parts = vec![format_age(latest_mtime, now_secs)];
    if findings.all_merged
        && let Some(base) = findings.merged_into.as_deref()
    {
        parts.push(format!("merged into {base}"));
    } else {
        if !inspection.git_repos.is_empty() {
            parts.push(count_label(
                inspection.git_repos.len(),
                "Git checkout",
                "Git checkouts",
            ));
        }
        if !inspection.git_worktrees.is_empty() {
            parts.push(count_label(
                inspection.git_worktrees.len(),
                "Git worktree",
                "Git worktrees",
            ));
        }
    }
    if inspection.git_repos.is_empty() && inspection.git_worktrees.is_empty() {
        if inspection.original_file_count > 0 {
            parts.push(count_label(
                inspection.original_file_count,
                "original file",
                "original files",
            ));
        }
        if inspection.node_modules_count > 0 {
            parts.push(count_label(
                inspection.node_modules_count,
                "dependency copy",
                "dependency copies",
            ));
        } else if inspection.original_file_count == 0 && !inspection.incomplete {
            parts.push("no Git checkouts".to_string());
        }
    }
    if inspection.incomplete {
        parts.push("not fully inspected".to_string());
    }
    parts.join(" · ")
}

#[allow(clippy::too_many_arguments)]
fn build_session_explanation(
    is_active: bool,
    is_recently_active: bool,
    is_recent_day: bool,
    inspection: &Inspection,
    findings: &GitFindings,
    has_command: bool,
    clean_merged: bool,
    has_transcript: bool,
) -> String {
    let repos = inspection.git_repos.len();
    let worktrees = inspection.git_worktrees.len();
    let mut explanation = if is_active {
        "This Claude Code session is currently running and cannot be moved.".to_string()
    } else if is_recently_active {
        "This Claude Code session changed within the last hour and may still be in use.".to_string()
    } else if is_recent_day {
        "This Claude Code session changed within the last 24 hours; review before removing."
            .to_string()
    } else if clean_merged && let Some(base) = findings.merged_into.as_deref() {
        if repos == 0 && has_command {
            format!(
                "Contains a linked Git worktree. {} with no uncommitted changes. Remove it with `git worktree remove` (without --force).",
                format_merged_label(findings.branch.as_deref(), base)
            )
        } else if repos == 1 && worktrees == 0 {
            match findings.branch.as_deref() {
                Some(b) => format!(
                    "Git checkout on branch '{b}' is already merged into {base} with no uncommitted changes — suggested for removal."
                ),
                None => format!(
                    "Git checkout at HEAD is already merged into {base} with no uncommitted changes — suggested for removal."
                ),
            }
        } else {
            format!(
                "All Git checkouts are already merged into {base} with no uncommitted changes — suggested for removal."
            )
        }
    } else if repos > 0 || worktrees > 0 {
        let mut msg = if findings.all_merged
            && let Some(base) = findings.merged_into.as_deref()
        {
            format!("{}.", format_merged_label(findings.branch.as_deref(), base))
        } else if repos == 0 && has_command {
            "Contains a linked Git worktree. Remove it with `git worktree remove` so Git updates its metadata cleanly.".to_string()
        } else {
            let mut found = Vec::new();
            if repos > 0 {
                found.push(count_label(repos, "Git checkout", "Git checkouts"));
            }
            if worktrees > 0 {
                found.push(count_label(
                    worktrees,
                    "linked Git worktree",
                    "linked Git worktrees",
                ));
            }
            format!(
                "Contains {} inside a Claude session folder.",
                found.join(" and ")
            )
        };
        let mut work = Vec::new();
        if findings.uncommitted {
            work.push("uncommitted changes");
        }
        if findings.unpushed {
            work.push("commits that are not on any remote");
        }
        if findings.stashed {
            work.push("stashes");
        }
        if !findings.all_merged && findings.any_upstream_gone {
            work.push("a remote tracking branch that is gone");
        }
        if !work.is_empty() {
            msg.push_str(&format!(" Found {}.", work.join(", ")));
        }
        if inspection.original_file_count > 0 {
            msg.push_str(&format!(
                " Also contains {}.",
                count_label(
                    inspection.original_file_count,
                    "loose original file",
                    "loose original files"
                )
            ));
        }
        if findings.unverified {
            msg.push_str(
                " Not every checkout could be checked, so other unsaved work is unverified.",
            );
        } else if work.is_empty() && inspection.original_file_count == 0 {
            msg.push_str(" No uncommitted changes, unpushed commits or stashes were found.");
        }
        msg.push_str(" Review before removing.");
        msg
    } else if inspection.original_file_count > 0 {
        let mut msg = format!("{}.", format_original_files_reason(inspection));
        if !inspection.rebuildable_dirs.is_empty() {
            msg.push_str(" Rebuildable folders inside this session are listed separately as Safe.");
        }
        msg.push_str(" Review before removing.");
        msg
    } else {
        let mut msg = "Old Claude session scratch folder".to_string();
        if inspection.node_modules_count > 0 {
            msg.push_str(&format!(
                " with {}",
                count_label(
                    inspection.node_modules_count,
                    "dependency copy",
                    "dependency copies"
                )
            ));
        }
        if !inspection.incomplete {
            msg.push_str(if inspection.node_modules_count > 0 {
                " and no Git checkouts"
            } else {
                " with no Git checkouts"
            });
        }
        msg.push('.');
        msg
    };

    if inspection.incomplete && !is_active {
        explanation.push_str(" Storage Saver could not look through all of this folder (it is very large, deeply nested or partly unreadable), so it may hold Git checkouts or recent files that were not seen.");
    }
    if !has_transcript {
        explanation.push_str(" No matching transcript was found in ~/.claude/projects.");
    }
    explanation
}

fn count_label(count: usize, singular: &str, plural: &str) -> String {
    if count == 1 {
        format!("1 {singular}")
    } else {
        format!("{count} {plural}")
    }
}

fn format_age(modified: Option<u64>, now_secs: u64) -> String {
    let Some(modified) = modified else {
        return "Unknown age".to_string();
    };
    let age = now_secs.saturating_sub(modified);
    if age < 60 {
        "Just now".to_string()
    } else if age < 3600 {
        let mins = age / 60;
        count_label(mins as usize, "min ago", "mins ago")
    } else if age < DAY_SECS {
        let hours = age / 3600;
        count_label(hours as usize, "hour ago", "hours ago")
    } else {
        let days = age / DAY_SECS;
        count_label(days as usize, "day ago", "days ago")
    }
}

fn is_skipped_temp_name(lower: &str) -> bool {
    SKIP_EXACT.contains(&lower)
        || SKIP_PREFIXES.iter().any(|p| lower.starts_with(p))
        || SKIP_SUFFIXES.iter().any(|s| lower.ends_with(s))
}

/// Whether a temp folder is a known regenerable cache that holds no project.
pub(super) fn is_safe_temp_cache(path: &Path, name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let numbered = |prefix: &str| {
        lower
            .strip_prefix(prefix)
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
    };
    let known = lower == "node-compile-cache"
        || lower == "metro-cache"
        || numbered("v8-compile-cache-")
        || numbered("tsx-")
        || lower
            .strip_prefix("pytest-of-")
            .is_some_and(|user| !user.is_empty());
    known
        && ![".git", "package.json", "Cargo.toml"]
            .iter()
            .any(|marker| fs::symlink_metadata(path.join(marker)).is_ok())
}

fn normalized_key(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        platform::lowercase(path)
    }
    #[cfg(not(windows))]
    {
        path.to_path_buf()
    }
}

pub(super) fn canonical_key(path: &Path) -> PathBuf {
    let resolved = dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    normalized_key(&resolved)
}

#[cfg(unix)]
fn owned_by_current_user(meta: &Metadata, uid: Option<u32>) -> bool {
    use std::os::unix::fs::MetadataExt;
    uid.is_none_or(|expected| meta.uid() == expected)
}

#[cfg(not(unix))]
fn owned_by_current_user(_meta: &Metadata, _uid: Option<u32>) -> bool {
    true
}

fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.file_type().is_dir())
}

fn is_empty_dir(path: &Path) -> bool {
    fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_none())
}

fn modified_secs(meta: &Metadata) -> Option<u64> {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_env(now_secs: u64) -> DevEnv {
        DevEnv {
            home: None,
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
            now_secs,
        }
    }

    fn make_temp_root(label: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "storage-saver-temp-test-{label}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn decodes_claude_project_labels() {
        assert_eq!(
            decode_project_label("-Users-alice-projects-bull-run"),
            "bull-run"
        );
        assert_eq!(decode_project_label("-Users-alice-my-app"), "my-app");
        assert_eq!(decode_project_label("-home-bob-projects-api"), "api");
        assert_eq!(decode_project_label("-home-bob-notes"), "notes");
        assert_eq!(decode_project_label("custom-name"), "custom-name");
    }

    #[test]
    fn classifies_claude_sessions_by_activity_git_and_worktrees() {
        let root = make_temp_root("sessions");
        let claude_config = root.join("claude-config");
        let claude_tmp = root.join("claude-501");
        let proj_encoded = "-Users-alice-projects-demo";
        let proj_tmp = claude_tmp.join(proj_encoded);
        let proj_transcripts = claude_config.join("projects").join(proj_encoded);
        fs::create_dir_all(&proj_transcripts).unwrap();
        fs::create_dir_all(claude_config.join("sessions")).unwrap();

        let now = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let future = now + 5 * DAY_SECS;

        // Transcript only for 00000000-0000-0000-0000-00000000000b
        fs::write(
            proj_transcripts.join("00000000-0000-0000-0000-00000000000b.jsonl"),
            b"{}",
        )
        .unwrap();

        // Active session (our PID)
        let active_dir = proj_tmp.join("00000000-0000-0000-0000-00000000000a");
        fs::create_dir_all(&active_dir).unwrap();
        fs::write(active_dir.join("notes"), b"x").unwrap();
        fs::write(
            claude_config.join("sessions/active.json"),
            format!(
                r#"{{"sessionId":"00000000-0000-0000-0000-00000000000a","pid":{}}}"#,
                std::process::id()
            ),
        )
        .unwrap();

        // Clean session with node_modules
        let clean_dir = proj_tmp.join("00000000-0000-0000-0000-00000000000b");
        let modules = clean_dir
            .join("scratchpad")
            .join("app")
            .join("node_modules");
        fs::create_dir_all(modules.join("pkg")).unwrap();

        // Session with a single git worktree
        let wt_dir = proj_tmp.join("00000000-0000-0000-0000-00000000000c");
        let wt_checkout = wt_dir.join("worktree-a");
        fs::create_dir_all(&wt_checkout).unwrap();
        let main_repo = root.join("main-repo");
        let admin = main_repo.join(".git").join("worktrees").join("worktree-a");
        fs::create_dir_all(&admin).unwrap();
        fs::write(
            wt_checkout.join(".git"),
            format!("gitdir: {}\n", admin.display()),
        )
        .unwrap();

        // Session with a git repo directory
        let repo_dir = proj_tmp.join("00000000-0000-0000-0000-00000000000d");
        fs::create_dir_all(repo_dir.join("repo").join(".git")).unwrap();

        let mut env = test_env(future);
        env.claude_config_dir = Some(claude_config);
        env.claude_tmp_dir = Some(claude_tmp);

        let items = detect_temp(&env, &DevScanConfig::default(), &|| false);
        let find = |sid: &str| {
            items
                .iter()
                .find(|i| matches!(&i.kind, DevItemKind::ClaudeTempSession { session_id } if session_id == sid))
                .unwrap_or_else(|| panic!("missing session {sid} in {items:?}"))
        };

        let active = find("00000000-0000-0000-0000-00000000000a");
        assert_eq!(active.safety, DevSafety::InUse);
        assert_eq!(active.reclaimable, ReclaimableSize::NotApplicable);
        assert_eq!(active.subtitle, "Running now");

        let clean = find("00000000-0000-0000-0000-00000000000b");
        assert_eq!(clean.title, "Claude session: demo");
        assert_eq!(clean.safety, DevSafety::Safe);
        assert_eq!(clean.reclaimable, ReclaimableSize::Measuring);
        assert!(clean.subtitle.contains("1 dependency copy"));
        assert!(!clean.explanation.contains("No matching transcript"));

        let wt = find("00000000-0000-0000-0000-00000000000c");
        assert_eq!(wt.safety, DevSafety::Command);
        assert_eq!(wt.reclaimable, ReclaimableSize::NotApplicable);
        assert!(wt.command.as_deref().unwrap().starts_with("git -C "));
        assert!(wt.explanation.contains("No matching transcript"));

        let repo = find("00000000-0000-0000-0000-00000000000d");
        assert_eq!(repo.safety, DevSafety::Review);
        assert_eq!(repo.reclaimable, ReclaimableSize::Measuring);
        assert!(repo.subtitle.contains("1 Git checkout"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn filters_temp_roots_and_classifies_caches() {
        let root = make_temp_root("roots");
        let tmp = root.join("tmp");
        let claude_tmp = tmp.join("claude-501");
        fs::create_dir_all(&claude_tmp).unwrap();

        // Skipped entries
        fs::create_dir_all(tmp.join("storage-saver-self")).unwrap();
        fs::write(tmp.join("storage-saver-self/a"), b"1").unwrap();
        fs::create_dir_all(tmp.join("com.apple.foo")).unwrap();
        fs::write(tmp.join("com.apple.foo/a"), b"1").unwrap();
        fs::write(tmp.join("agent.sock"), b"123456").unwrap();
        fs::write(tmp.join("tiny.tmp"), b"small").unwrap();
        fs::create_dir_all(tmp.join("empty-dir")).unwrap();

        // Included entries
        fs::create_dir_all(tmp.join("node-compile-cache")).unwrap();
        fs::write(tmp.join("node-compile-cache/entry"), b"cached").unwrap();
        fs::create_dir_all(tmp.join("mystery-dir")).unwrap();
        fs::write(tmp.join("mystery-dir/data"), b"hello").unwrap();
        fs::write(tmp.join("big.tmp"), vec![0u8; 16 * 1024]).unwrap();

        let mut env = test_env(10_000_000);
        env.temp_dir = Some(tmp.clone());
        env.shared_tmp = Some(tmp);
        env.claude_tmp_dir = Some(claude_tmp);

        let config = DevScanConfig {
            temp_min_bytes: 8192,
            ..DevScanConfig::default()
        };
        let items = detect_temp(&env, &config, &|| false);
        let titles: HashSet<_> = items.iter().map(|i| i.title.as_str()).collect();

        assert!(!titles.contains("claude-501"));
        assert!(!titles.contains("storage-saver-self"));
        assert!(!titles.contains("com.apple.foo"));
        assert!(!titles.contains("agent.sock"));
        assert!(!titles.contains("tiny.tmp"));
        assert!(!titles.contains("empty-dir"));

        let cache = items
            .iter()
            .find(|i| i.title == "node-compile-cache")
            .unwrap();
        assert_eq!(cache.safety, DevSafety::Safe);
        assert_eq!(cache.explanation, "Rebuilt automatically when needed.");

        let mystery = items.iter().find(|i| i.title == "mystery-dir").unwrap();
        assert_eq!(mystery.safety, DevSafety::Review);
        assert!(mystery.subtitle.starts_with("Unknown owner"));

        let big = items.iter().find(|i| i.title == "big.tmp").unwrap();
        assert_eq!(big.safety, DevSafety::Review);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn downgrades_loose_original_files_and_splits_rebuildable_parts() {
        let root = make_temp_root("loose-files");
        let claude_tmp = root.join("claude-501");
        let proj_tmp = claude_tmp.join("-Users-alice-projects-demo");

        let now = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let future = now + 5 * DAY_SECS;

        // Session with loose original files AND a rebuildable node_modules folder.
        let mixed_dir = proj_tmp.join("10000000-0000-0000-0000-000000000001");
        let notes = mixed_dir.join("scratchpad").join("notes.md");
        let shot = mixed_dir.join("scratchpad").join("shot.png");
        let patch = mixed_dir.join("scratchpad").join("fix.patch");
        let nm = mixed_dir
            .join("scratchpad")
            .join("app")
            .join("node_modules");
        fs::create_dir_all(notes.parent().unwrap()).unwrap();
        fs::create_dir_all(nm.join("pkg")).unwrap();
        fs::write(&notes, b"# notes").unwrap();
        fs::write(&shot, b"png").unwrap();
        fs::write(&patch, b"diff").unwrap();
        fs::write(nm.join("pkg").join("index.js"), b"export {}").unwrap();

        // Session with ONLY rebuildable node_modules (no loose original files).
        let pure_dir = proj_tmp.join("10000000-0000-0000-0000-000000000002");
        let pure_nm = pure_dir.join("node_modules");
        fs::create_dir_all(pure_nm.join("pkg")).unwrap();
        fs::write(pure_nm.join("pkg").join("a.js"), b"1").unwrap();

        // Session with ONLY Claude ephemeral dirs (tasks/tool-results) and no loose files.
        let eph_dir = proj_tmp.join("10000000-0000-0000-0000-000000000003");
        fs::create_dir_all(eph_dir.join("tasks")).unwrap();
        fs::write(eph_dir.join("tasks").join("t1.json"), b"{}").unwrap();

        let mut env = test_env(future);
        env.claude_tmp_dir = Some(claude_tmp);

        let items = detect_temp(&env, &DevScanConfig::default(), &|| false);
        let find = |id: &str| {
            items
                .iter()
                .find(|i| i.id == id)
                .unwrap_or_else(|| panic!("missing item {id} in {items:?}"))
        };

        let mixed = find(&mixed_dir.to_string_lossy());
        assert_eq!(mixed.safety, DevSafety::Review);
        let mixed_ev = mixed.evidence.as_ref().expect("mixed session evidence");
        assert_eq!(mixed_ev.owner.as_deref(), Some("claude"));
        assert_eq!(mixed_ev.original_file_count, 3);
        assert!(
            mixed_ev
                .reasons
                .iter()
                .any(|r| r.contains("3 loose original files"))
        );
        assert_eq!(mixed_ev.safe_parts, vec![nm.to_string_lossy().into_owned()]);

        let split_nm = find(&nm.to_string_lossy());
        assert_eq!(split_nm.group, DevGroup::TempFiles);
        assert_eq!(split_nm.kind, DevItemKind::ProjectArtifact);
        assert_eq!(split_nm.safety, DevSafety::Safe);

        let pure = find(&pure_dir.to_string_lossy());
        assert_eq!(pure.safety, DevSafety::Safe);
        let pure_ev = pure.evidence.as_ref().expect("pure session evidence");
        assert_eq!(pure_ev.original_file_count, 0);
        assert!(!pure_ev.in_use);
        assert!(
            items
                .iter()
                .all(|i| i.id != pure_nm.to_string_lossy().as_ref()),
            "Safe session should not double-emit child rebuildable dir"
        );

        let eph = find(&eph_dir.to_string_lossy());
        assert_eq!(eph.safety, DevSafety::Safe);
        assert_eq!(eph.evidence.as_ref().unwrap().original_file_count, 0);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn distinguishes_five_minute_in_use_from_two_hour_review() {
        let root = make_temp_root("recency-tiers");
        let claude_tmp = root.join("claude-501");
        let proj_tmp = claude_tmp.join("-Users-alice-projects-demo");

        let sess_dir = proj_tmp.join("20000000-0000-0000-0000-000000000001");
        fs::create_dir_all(sess_dir.join("tasks")).unwrap();
        fs::write(sess_dir.join("tasks").join("a.json"), b"{}").unwrap();

        let now = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();

        // 5 minutes after creation -> InUse ("recently active").
        let mut env_5m = test_env(now + 300);
        env_5m.claude_tmp_dir = Some(claude_tmp.clone());
        let items_5m = detect_temp(&env_5m, &DevScanConfig::default(), &|| false);
        let s5 = items_5m
            .iter()
            .find(|i| i.id == sess_dir.to_string_lossy().as_ref())
            .unwrap();
        assert_eq!(s5.safety, DevSafety::InUse);
        assert!(s5.subtitle.contains("recently active"));
        assert!(s5.evidence.as_ref().unwrap().in_use);
        assert_eq!(
            s5.evidence.as_ref().unwrap().state.as_deref(),
            Some("recent")
        );

        // 2 hours after creation -> Review (1h-24h).
        let mut env_2h = test_env(now + 7_200);
        env_2h.claude_tmp_dir = Some(claude_tmp);
        let items_2h = detect_temp(&env_2h, &DevScanConfig::default(), &|| false);
        let s2 = items_2h
            .iter()
            .find(|i| i.id == sess_dir.to_string_lossy().as_ref())
            .unwrap();
        assert_eq!(s2.safety, DevSafety::Review);
        assert!(!s2.evidence.as_ref().unwrap().in_use);
        assert_eq!(
            s2.evidence.as_ref().unwrap().state.as_deref(),
            Some("recent")
        );
        assert!(
            s2.evidence
                .as_ref()
                .unwrap()
                .reasons
                .iter()
                .any(|r| r.contains("24 hours"))
        );

        let _ = fs::remove_dir_all(&root);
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
    fn detects_clean_merged_git_checkout_in_claude_session_and_temp_root() {
        let root = make_temp_root("merged-checkout");
        let claude_tmp = root.join("claude-501");
        let proj_tmp = claude_tmp.join("-Users-alice-projects-demo");
        let tmp_root = root.join("tmp");
        fs::create_dir_all(&tmp_root).unwrap();

        // Build a Claude session containing a clean merged standalone Git checkout.
        let sess_dir = proj_tmp.join("30000000-0000-0000-0000-000000000001");
        let sess_repo = sess_dir.join("checkout");
        fs::create_dir_all(&sess_repo).unwrap();
        run_git(&sess_repo, &["init", "-b", "main"]);
        fs::write(sess_repo.join("README.md"), "base\n").unwrap();
        run_git(&sess_repo, &["add", "."]);
        run_git(&sess_repo, &["commit", "-m", "initial"]);
        run_git(&sess_repo, &["checkout", "-b", "feat/done"]);
        fs::write(sess_repo.join("done.txt"), "done\n").unwrap();
        run_git(&sess_repo, &["add", "."]);
        run_git(&sess_repo, &["commit", "-m", "done commit"]);
        run_git(&sess_repo, &["checkout", "main"]);
        run_git(
            &sess_repo,
            &["merge", "--no-ff", "feat/done", "-m", "merge done"],
        );
        // Check out the already-merged feature branch in the checkout.
        run_git(&sess_repo, &["checkout", "feat/done"]);

        // Also build a direct temp folder that is a clean merged Git checkout.
        let direct_repo = tmp_root.join("pr-checkout");
        fs::create_dir_all(&direct_repo).unwrap();
        run_git(&direct_repo, &["init", "-b", "main"]);
        fs::write(direct_repo.join("app.txt"), "v1\n").unwrap();
        run_git(&direct_repo, &["add", "."]);
        run_git(&direct_repo, &["commit", "-m", "init"]);
        run_git(&direct_repo, &["checkout", "-b", "feat/temp-merged"]);
        fs::write(direct_repo.join("feature.txt"), "f\n").unwrap();
        run_git(&direct_repo, &["add", "."]);
        run_git(&direct_repo, &["commit", "-m", "feature"]);
        run_git(&direct_repo, &["checkout", "main"]);
        run_git(
            &direct_repo,
            &["merge", "--no-ff", "feat/temp-merged", "-m", "merge temp"],
        );
        run_git(&direct_repo, &["checkout", "feat/temp-merged"]);

        let now = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut env = test_env(now + 5 * DAY_SECS);
        env.claude_tmp_dir = Some(claude_tmp);
        env.temp_dir = Some(tmp_root);

        let items = detect_temp(&env, &DevScanConfig::default(), &|| false);

        let sess = items
            .iter()
            .find(|i| i.id == sess_dir.to_string_lossy().as_ref())
            .expect("claude session item");
        assert_eq!(sess.safety, DevSafety::Review);
        let sess_ev = sess.evidence.as_ref().expect("claude session evidence");
        assert_eq!(sess_ev.original_file_count, 0);
        assert_eq!(sess_ev.branch.as_deref(), Some("feat/done"));
        assert_eq!(sess_ev.merged_into.as_deref(), Some("main"));
        assert_eq!(sess_ev.state.as_deref(), Some("merged"));
        assert_eq!(sess_ev.suggested_action.as_deref(), Some("delete"));
        assert!(sess.explanation.contains("already merged into main"));

        let temp_checkout = items
            .iter()
            .find(|i| i.id == direct_repo.to_string_lossy().as_ref())
            .expect("direct temp git checkout item");
        assert_eq!(temp_checkout.safety, DevSafety::Review);
        let temp_ev = temp_checkout
            .evidence
            .as_ref()
            .expect("temp checkout evidence");
        assert_eq!(temp_ev.branch.as_deref(), Some("feat/temp-merged"));
        assert_eq!(temp_ev.merged_into.as_deref(), Some("main"));
        assert_eq!(temp_ev.state.as_deref(), Some("merged"));
        assert_eq!(temp_ev.suggested_action.as_deref(), Some("delete"));
        assert!(
            temp_checkout
                .explanation
                .contains("already merged into main")
        );

        let _ = fs::remove_dir_all(&root);
    }
}
