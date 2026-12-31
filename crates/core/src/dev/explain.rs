//! Fast single-path explanation without running a full disk scan.

use std::collections::HashSet;
use std::fs::{self, Metadata};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use super::caches::{CacheOverrides, classify_cache_path};
use super::projects::{
    evaluate_artifact_path, find_worktree_safe_parts, inspect_standalone_git_repo,
    inspect_worktree, is_linked_worktree, worktree_remove_command,
};
use super::sizing;
use super::temp::{
    canonical_key, check_git_work, claude_temp_roots, collect_transcript_ids, decode_project_label,
    format_original_files_reason, inspect_tree, is_rebuildable_dir, is_safe_temp_cache,
    is_session_uuid, summarize_standalone_git_repo,
};
use super::toolchains::classify_toolchain_path;
use super::trash::{CLAUDE_IN_USE_SECS, active_claude_sessions, check_path_not_in_use_with};
use super::types::{DevEnv, DevSafety, DevScanConfig, PathExplanation};

const DAY_SECS: u64 = 86_400;

const ELECTRON_SAFE_CACHES: &[&str] = &[
    "Cache",
    "Code Cache",
    "GPUCache",
    "DawnCache",
    "DawnGraphiteCache",
    "DawnWebGPUCache",
    "ShaderCache",
    "GrShaderCache",
];

const CLAUDE_PROTECTED_NAMES: &[&str] = &[
    "sessions",
    "settings.json",
    "settings.local.json",
    ".credentials.json",
    "CLAUDE.md",
    "skills",
    "plugins",
    "agents",
    "plans",
    "memories",
    "memory",
    "ide",
    "backups",
];

const CODEX_PROTECTED_NAMES: &[&str] = &[
    "memories",
    "skills",
    "sqlite",
    "config.toml",
    "auth.json",
    "shell_snapshots",
];

const T3_PROTECTED_NAMES: &[&str] = &[
    "secrets",
    "clerk",
    "providers",
    "opencode-servers",
    "relay-clients",
    "server-browser",
];

/// Explain a single path using the current environment and default scan configuration.
pub fn explain_path(path: &Path) -> PathExplanation {
    explain_path_with_overrides(
        path,
        &DevEnv::current(),
        &DevScanConfig::default(),
        &CacheOverrides::current(),
    )
}

/// Explain a single path directly without scanning the whole disk.
pub fn explain_path_with(path: &Path, env: &DevEnv, config: &DevScanConfig) -> PathExplanation {
    explain_path_with_overrides(path, env, config, &CacheOverrides::default())
}

pub(crate) fn explain_path_with_overrides(
    path: &Path,
    env: &DevEnv,
    _config: &DevScanConfig,
    cache_overrides: &CacheOverrides,
) -> PathExplanation {
    let path_str = path.to_string_lossy().into_owned();
    let Ok(meta) = fs::symlink_metadata(path) else {
        return PathExplanation {
            path: path_str,
            exists: false,
            verdict: DevSafety::Keep.verdict_slug().into(),
            kind: "unknown".into(),
            owner: None,
            project: None,
            project_exists: None,
            state: None,
            in_use: false,
            branch: None,
            merged_into: None,
            upstream_gone: None,
            suggested_action: Some("keep".into()),
            allocated_bytes: None,
            rebuildable_bytes: 0,
            original_file_count: 0,
            reasons: vec!["Path does not exist".into()],
            safe_parts: Vec::new(),
            command: None,
        };
    };

    let resolved = dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let is_symlink = meta.file_type().is_symlink();

    // 2. Protected system, credential, or tool state paths.
    if crate::scan::is_protected_path(path) || crate::scan::is_protected_path(&resolved) {
        let owner = infer_protected_owner(path, &resolved, env).map(str::to_owned);
        return PathExplanation {
            path: path_str,
            exists: true,
            verdict: DevSafety::Keep.verdict_slug().into(),
            kind: "protected".into(),
            owner,
            project: None,
            project_exists: None,
            state: None,
            in_use: false,
            branch: None,
            merged_into: None,
            upstream_gone: None,
            suggested_action: Some("keep".into()),
            allocated_bytes: None,
            rebuildable_bytes: 0,
            original_file_count: 0,
            reasons: vec!["Protected system, credential, or tool state path".into()],
            safe_parts: Vec::new(),
            command: None,
        };
    }

    // 3. Active / in-use guard (Claude sessions & transcripts).
    let guard_in_use_reason = check_path_not_in_use_with(path, &resolved, env).err();
    let guard_in_use = guard_in_use_reason.is_some();

    let mut explanation = if let Some(exp) =
        explain_claude_temp_session(path, &resolved, env, is_symlink, guard_in_use)
    {
        exp
    } else if !is_symlink
        && meta.file_type().is_dir()
        && is_linked_worktree(path)
        && let Some(exp) = explain_worktree(path, env, guard_in_use)
    {
        exp
    } else if !is_symlink
        && meta.file_type().is_dir()
        && let Some(exp) = explain_project_artifact(path, env, guard_in_use)
    {
        exp
    } else if let Some(exp) = explain_ai_tool_path(path, &resolved, &meta, env, is_symlink) {
        exp
    } else if let Some(exp) = explain_temp_entry(path, &resolved, &meta, env, is_symlink) {
        exp
    } else if let Some(exp) = explain_known_cache(path, &resolved, env, cache_overrides, is_symlink)
    {
        exp
    } else if !is_symlink
        && meta.file_type().is_dir()
        && let Some(exp) = explain_standalone_repo(path, env)
    {
        exp
    } else {
        let mut reasons =
            vec!["Unrecognized path; inspect contents manually before removing".into()];
        if is_symlink {
            reasons.push("Symbolic link; target is not followed for sizing".into());
        }
        PathExplanation {
            path: path_str,
            exists: true,
            verdict: DevSafety::Review.verdict_slug().into(),
            kind: "unknown".into(),
            owner: None,
            project: None,
            project_exists: None,
            state: None,
            in_use: false,
            branch: None,
            merged_into: None,
            upstream_gone: None,
            suggested_action: Some("review".into()),
            allocated_bytes: if is_symlink { Some(0) } else { None },
            rebuildable_bytes: 0,
            original_file_count: 0,
            reasons,
            safe_parts: Vec::new(),
            command: None,
        }
    };

    // Never allow a path blocked by the in-use guard to report `"safe"` (or anything below `in_use`).
    if let Some(reason) = guard_in_use_reason {
        explanation.in_use = true;
        if explanation.verdict != DevSafety::Keep.verdict_slug() {
            explanation.verdict = DevSafety::InUse.verdict_slug().into();
        }
        explanation.suggested_action = Some("keep".into());
        if !explanation.reasons.iter().any(|r| r == &reason) {
            explanation.reasons.insert(0, reason);
        }
        if explanation.verdict == DevSafety::InUse.verdict_slug() {
            explanation.rebuildable_bytes = 0;
        }
    }

    explanation
}

fn measure_allocated(path: &Path, is_symlink: bool) -> Option<u64> {
    if is_symlink {
        return Some(0);
    }
    sizing::measure_allocated(path, &|| false)
}

fn explain_claude_temp_session(
    path: &Path,
    resolved: &Path,
    env: &DevEnv,
    is_symlink: bool,
    guard_in_use: bool,
) -> Option<PathExplanation> {
    let target_key = canonical_key(resolved);
    let mut matched = None;
    for root in claude_temp_roots(env) {
        let root_key = canonical_key(&root);
        let Ok(rel) = target_key.strip_prefix(&root_key) else {
            continue;
        };
        let comps: Vec<_> = rel.components().map(|c| c.as_os_str()).collect();
        if comps.len() < 2 {
            continue;
        }
        let encoded_proj = comps[0].to_str()?.to_owned();
        let session_id = comps[1].to_str()?.to_owned();
        if !is_session_uuid(&session_id) {
            continue;
        }
        matched = Some((encoded_proj, session_id, comps.len() > 2));
        break;
    }

    let (encoded_proj, session_id, is_child) = matched?;
    let project_label = decode_project_label(&encoded_proj);
    let path_str = path.to_string_lossy().into_owned();

    if is_child {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let is_rebuildable = !is_symlink
            && path.is_dir()
            && (is_rebuildable_dir(name, path)
                || evaluate_artifact_path(path, env)
                    .is_some_and(|eval| eval.safety == DevSafety::Safe));
        let allocated_bytes = measure_allocated(path, is_symlink);
        if is_rebuildable {
            let kind = if matches!(name, "node_modules" | ".venv" | "venv" | "Pods") {
                "deps"
            } else {
                "build"
            };
            let verdict = if guard_in_use {
                DevSafety::InUse
            } else {
                DevSafety::Safe
            };
            let rebuildable_bytes = if guard_in_use {
                0
            } else {
                allocated_bytes.unwrap_or(0)
            };
            return Some(PathExplanation {
                path: path_str,
                exists: true,
                verdict: verdict.verdict_slug().into(),
                kind: kind.into(),
                owner: Some("claude".into()),
                project: Some(project_label),
                project_exists: None,
                state: None,
                in_use: guard_in_use,
                branch: None,
                merged_into: None,
                upstream_gone: None,
                suggested_action: Some(default_suggested_action(verdict).into()),
                allocated_bytes,
                rebuildable_bytes,
                original_file_count: 0,
                reasons: vec![format!(
                    "Rebuildable `{name}` folder inside a Claude session scratchpad"
                )],
                safe_parts: Vec::new(),
                command: None,
            });
        }

        let verdict = if guard_in_use {
            DevSafety::InUse
        } else {
            DevSafety::Review
        };
        return Some(PathExplanation {
            path: path_str,
            exists: true,
            verdict: verdict.verdict_slug().into(),
            kind: "scratch".into(),
            owner: Some("claude".into()),
            project: Some(project_label),
            project_exists: None,
            state: None,
            in_use: guard_in_use,
            branch: None,
            merged_into: None,
            upstream_gone: None,
            suggested_action: Some(default_suggested_action(verdict).into()),
            allocated_bytes,
            rebuildable_bytes: 0,
            original_file_count: 0,
            reasons: vec!["File or folder inside a Claude session scratchpad".into()],
            safe_parts: Vec::new(),
            command: None,
        });
    }

    // Session directory itself.
    let default_claude_dir = env.home.as_ref().map(|h| h.join(".claude"));
    let claude_config_dir = env
        .claude_config_dir
        .as_deref()
        .or(default_claude_dir.as_deref());
    let active_sessions = active_claude_sessions(claude_config_dir);
    let has_transcript =
        collect_transcript_ids(claude_config_dir, &encoded_proj).contains(&session_id);

    let inspection = inspect_tree(path, true, &|| false);
    let latest_mtime = inspection.newest_mtime;
    let is_active = active_sessions.contains(&session_id);
    let age_secs = latest_mtime.map(|m| env.now_secs.saturating_sub(m));
    let is_recently_active = !is_active && age_secs.is_some_and(|a| a < CLAUDE_IN_USE_SECS);
    let is_recent_day = !is_active && !is_recently_active && age_secs.is_some_and(|a| a < DAY_SECS);
    let in_use = guard_in_use || is_active || is_recently_active;
    let has_git = !inspection.git_repos.is_empty() || !inspection.git_worktrees.is_empty();
    let has_original_files = inspection.original_file_count > 0;

    let findings = if has_git && !in_use {
        check_git_work(&inspection, &|| false)
    } else {
        super::temp::GitFindings::default()
    };

    let only_one_worktree = inspection.git_repos.is_empty() && inspection.git_worktrees.len() == 1;
    let worktree_command = if only_one_worktree && !in_use && !inspection.incomplete {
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

    let verdict = if in_use {
        DevSafety::InUse
    } else if is_recent_day {
        DevSafety::Review
    } else if worktree_command.is_some() && !has_git_dirty && !has_original_files {
        DevSafety::Command
    } else if has_git || inspection.incomplete || has_original_files {
        DevSafety::Review
    } else {
        DevSafety::Safe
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

    let suggested_action = if in_use || verdict == DevSafety::Keep {
        "keep"
    } else if is_recent_day {
        "review"
    } else if clean_merged && worktree_command.is_some() {
        "remove_worktree"
    } else if clean_merged {
        "delete"
    } else if verdict == DevSafety::Command && worktree_command.is_some() {
        "remove_worktree"
    } else if verdict == DevSafety::Safe {
        "delete"
    } else {
        "review"
    };

    let mut reasons = Vec::new();
    if is_active {
        reasons.push("Session process is currently running".into());
    } else if is_recently_active {
        reasons.push("Session changed within the last hour".into());
    } else if is_recent_day {
        reasons.push("Session changed within the last 24 hours; review before removing".into());
    }
    if findings.all_merged
        && let Some(base) = findings.merged_into.as_deref()
    {
        reasons.push(super::projects::format_merged_label(
            findings.branch.as_deref(),
            base,
        ));
        if clean_merged && worktree_command.is_some() {
            reasons.push("Clean worktree — suggested for removal".into());
        } else if clean_merged {
            reasons.push("Clean checkout — suggested for removal".into());
        }
    }
    if !inspection.git_repos.is_empty() {
        reasons.push(format!(
            "Contains {} Git checkout{}",
            inspection.git_repos.len(),
            if inspection.git_repos.len() == 1 {
                ""
            } else {
                "s"
            }
        ));
    }
    if !inspection.git_worktrees.is_empty() {
        reasons.push(format!(
            "Contains {} linked Git worktree{}",
            inspection.git_worktrees.len(),
            if inspection.git_worktrees.len() == 1 {
                ""
            } else {
                "s"
            }
        ));
    }
    if findings.uncommitted {
        reasons.push("Has uncommitted Git changes".into());
    }
    if findings.unpushed {
        reasons.push("Has unpushed Git commits".into());
    }
    if findings.stashed {
        reasons.push("Has Git stashes".into());
    }
    if !findings.all_merged && findings.any_upstream_gone {
        reasons.push("Remote tracking branch is gone (PR may be squash-merged or closed)".into());
    }
    if has_original_files {
        reasons.push(format_original_files_reason(&inspection));
    }
    if inspection.incomplete {
        reasons.push("Folder could not be fully inspected".into());
    }
    if !has_transcript {
        reasons.push("No matching transcript found in ~/.claude/projects".into());
    }
    if reasons.is_empty() && verdict == DevSafety::Safe {
        reasons.push("Plain scratch session with no Git checkouts or loose original files".into());
    }

    let safe_parts: Vec<String> = inspection
        .rebuildable_dirs
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    let allocated_bytes = measure_allocated(path, is_symlink);
    let rebuildable_bytes = if in_use {
        0
    } else if verdict == DevSafety::Safe {
        allocated_bytes.unwrap_or(0)
    } else {
        sum_path_sizes(&inspection.rebuildable_dirs)
    };
    let upstream_gone = (findings.checked_count > 0
        && (findings.branch.is_some() || findings.any_upstream_gone))
        .then_some(findings.any_upstream_gone);

    Some(PathExplanation {
        path: path_str,
        exists: true,
        verdict: verdict.verdict_slug().into(),
        kind: "scratch".into(),
        owner: Some("claude".into()),
        project: Some(project_label),
        project_exists: None,
        state: Some(state.into()),
        in_use,
        branch: findings.branch,
        merged_into: findings.merged_into,
        upstream_gone,
        suggested_action: Some(suggested_action.into()),
        allocated_bytes,
        rebuildable_bytes,
        original_file_count: inspection.original_file_count,
        reasons,
        safe_parts,
        command: worktree_command,
    })
}

fn explain_worktree(path: &Path, env: &DevEnv, guard_in_use: bool) -> Option<PathExplanation> {
    let info = inspect_worktree(path, env)?;
    let in_use = guard_in_use || info.in_use;
    let verdict = if in_use {
        DevSafety::InUse
    } else if !info.main_exists || info.command.is_none() {
        DevSafety::Keep
    } else if info.needs_review() {
        DevSafety::Review
    } else {
        DevSafety::Command
    };

    let safe_part_paths = find_worktree_safe_parts(path, env);
    let safe_parts: Vec<String> = safe_part_paths
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    let allocated_bytes = measure_allocated(path, false);
    let rebuildable_bytes = if in_use {
        0
    } else {
        sum_path_sizes(&safe_part_paths)
    };

    let project = info.main_repo.as_ref().map(|p| {
        p.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| p.to_string_lossy().into_owned())
    });
    let upstream_gone = info
        .merge_status
        .branch
        .as_ref()
        .map(|_| info.merge_status.upstream_gone);

    Some(PathExplanation {
        path: path.to_string_lossy().into_owned(),
        exists: true,
        verdict: verdict.verdict_slug().into(),
        kind: "worktree".into(),
        owner: Some(info.owner.into()),
        project,
        project_exists: Some(info.main_exists),
        state: info.state.map(str::to_owned),
        in_use,
        branch: info.merge_status.branch,
        merged_into: info.merge_status.merged_into,
        upstream_gone,
        suggested_action: info.suggested_action.map(str::to_owned),
        allocated_bytes,
        rebuildable_bytes,
        original_file_count: 0,
        reasons: info.reasons,
        safe_parts,
        command: info.command,
    })
}

fn explain_project_artifact(
    path: &Path,
    env: &DevEnv,
    guard_in_use: bool,
) -> Option<PathExplanation> {
    let eval = evaluate_artifact_path(path, env)?;
    let in_use = guard_in_use || eval.in_use;
    let verdict = if in_use {
        DevSafety::InUse
    } else {
        eval.safety
    };
    let allocated_bytes = measure_allocated(path, false);
    let rebuildable_bytes = if verdict == DevSafety::Safe {
        allocated_bytes.unwrap_or(0)
    } else {
        0
    };
    let project = eval
        .project_dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty());

    Some(PathExplanation {
        path: path.to_string_lossy().into_owned(),
        exists: true,
        verdict: verdict.verdict_slug().into(),
        kind: eval.kind_slug.into(),
        owner: Some("project".into()),
        project,
        project_exists: Some(true),
        state: None,
        in_use,
        branch: None,
        merged_into: None,
        upstream_gone: None,
        suggested_action: Some(default_suggested_action(verdict).into()),
        allocated_bytes,
        rebuildable_bytes,
        original_file_count: 0,
        reasons: eval.reasons,
        safe_parts: Vec::new(),
        command: eval.command.filter(|_| !in_use).map(str::to_owned),
    })
}

fn explain_ai_tool_path(
    path: &Path,
    resolved: &Path,
    meta: &Metadata,
    env: &DevEnv,
    is_symlink: bool,
) -> Option<PathExplanation> {
    let key = canonical_key(resolved);
    let path_str = path.to_string_lossy().into_owned();

    // Claude (~/.claude or CLAUDE_CONFIG_DIR)
    let default_claude = env.home.as_ref().map(|h| h.join(".claude"));
    if let Some(claude_dir) = env
        .claude_config_dir
        .as_deref()
        .or(default_claude.as_deref())
        && let Ok(rel) = key.strip_prefix(canonical_key(claude_dir))
    {
        let first = rel
            .components()
            .next()
            .and_then(|c| c.as_os_str().to_str())
            .unwrap_or("");
        let (verdict, kind, reason) = match first {
            "cache" => (
                DevSafety::Safe,
                "cache",
                "Claude Code cache; rebuilt automatically when needed",
            ),
            "debug" => (
                DevSafety::Safe,
                "cache",
                "Claude Code debug logs; new logs are written as needed",
            ),
            "paste-cache" => (
                DevSafety::Review,
                "history",
                "Saved paste history referenced by Claude Code prompts; not rebuilt",
            ),
            "projects" => (
                DevSafety::Review,
                "history",
                "Claude Code session transcript or history; review before removing",
            ),
            "file-history" => (
                DevSafety::Review,
                "history",
                "Claude Code file edit history snapshot; review before removing",
            ),
            n if CLAUDE_PROTECTED_NAMES.contains(&n) || first.is_empty() => (
                DevSafety::Keep,
                "protected",
                "Protected Claude Code state, settings, skills, or credentials",
            ),
            _ => (
                DevSafety::Keep,
                "protected",
                "Unrecognized Claude Code folder kept protected",
            ),
        };
        let allocated_bytes = if verdict == DevSafety::Keep {
            None
        } else {
            measure_allocated(path, is_symlink)
        };
        let rebuildable_bytes = if verdict == DevSafety::Safe {
            allocated_bytes.unwrap_or(0)
        } else {
            0
        };
        return Some(PathExplanation {
            path: path_str,
            exists: true,
            verdict: verdict.verdict_slug().into(),
            kind: kind.into(),
            owner: Some("claude".into()),
            project: None,
            project_exists: None,
            state: None,
            in_use: false,
            branch: None,
            merged_into: None,
            upstream_gone: None,
            suggested_action: Some(default_suggested_action(verdict).into()),
            allocated_bytes,
            rebuildable_bytes,
            original_file_count: 0,
            reasons: vec![reason.into()],
            safe_parts: Vec::new(),
            command: None,
        });
    }

    // Claude Desktop (~/Library/Application Support/Claude)
    if let Some(home) = env.home.as_deref() {
        let desktop_claude = home
            .join("Library")
            .join("Application Support")
            .join("Claude");
        if let Ok(rel) = key.strip_prefix(canonical_key(&desktop_claude)) {
            let first = rel
                .components()
                .next()
                .and_then(|c| c.as_os_str().to_str())
                .unwrap_or("");
            let (verdict, kind, reason) = if first == "vm_bundles" {
                (
                    DevSafety::Review,
                    "scratch",
                    "Claude Desktop VM bundle; review before removing (re-downloaded if needed)",
                )
            } else if ELECTRON_SAFE_CACHES.contains(&first) {
                (
                    DevSafety::Safe,
                    "cache",
                    "Electron cache for Claude Desktop; rebuilt automatically",
                )
            } else {
                (
                    DevSafety::Keep,
                    "protected",
                    "Protected Claude Desktop state or settings",
                )
            };
            let allocated_bytes = if verdict == DevSafety::Keep {
                None
            } else {
                measure_allocated(path, is_symlink)
            };
            let rebuildable_bytes = if verdict == DevSafety::Safe {
                allocated_bytes.unwrap_or(0)
            } else {
                0
            };
            return Some(PathExplanation {
                path: path_str,
                exists: true,
                verdict: verdict.verdict_slug().into(),
                kind: kind.into(),
                owner: Some("claude".into()),
                project: None,
                project_exists: None,
                state: None,
                in_use: false,
                branch: None,
                merged_into: None,
                upstream_gone: None,
                suggested_action: Some(default_suggested_action(verdict).into()),
                allocated_bytes,
                rebuildable_bytes,
                original_file_count: 0,
                reasons: vec![reason.into()],
                safe_parts: Vec::new(),
                command: None,
            });
        }
    }

    // Codex (~/.codex or CODEX_HOME)
    let default_codex = env.home.as_ref().map(|h| h.join(".codex"));
    if let Some(codex_dir) = env.codex_home.as_deref().or(default_codex.as_deref())
        && let Ok(rel) = key.strip_prefix(canonical_key(codex_dir))
    {
        let first = rel
            .components()
            .next()
            .and_then(|c| c.as_os_str().to_str())
            .unwrap_or("");
        let is_sqlite = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("sqlite"));
        let (verdict, kind, reason) = if matches!(first, ".tmp" | "tmp" | "cache") {
            (
                DevSafety::Safe,
                "cache",
                "Codex cache or temp folder; rebuilt automatically",
            )
        } else if matches!(first, "sessions" | "archived_sessions") {
            (
                DevSafety::Review,
                "history",
                "Codex session history; review before removing",
            )
        } else if first == "worktrees" {
            (
                DevSafety::Review,
                "scratch",
                "Codex worktree folder; inspect contents before removing",
            )
        } else if is_sqlite || CODEX_PROTECTED_NAMES.contains(&first) || first.is_empty() {
            (
                DevSafety::Keep,
                "protected",
                "Protected Codex state, database, memories, or credentials",
            )
        } else {
            (
                DevSafety::Keep,
                "protected",
                "Unrecognized Codex folder kept protected",
            )
        };
        let allocated_bytes = if verdict == DevSafety::Keep {
            None
        } else {
            measure_allocated(path, is_symlink)
        };
        let rebuildable_bytes = if verdict == DevSafety::Safe {
            allocated_bytes.unwrap_or(0)
        } else {
            0
        };
        return Some(PathExplanation {
            path: path_str,
            exists: true,
            verdict: verdict.verdict_slug().into(),
            kind: kind.into(),
            owner: Some("codex".into()),
            project: None,
            project_exists: None,
            state: None,
            in_use: false,
            branch: None,
            merged_into: None,
            upstream_gone: None,
            suggested_action: Some(default_suggested_action(verdict).into()),
            allocated_bytes,
            rebuildable_bytes,
            original_file_count: 0,
            reasons: vec![reason.into()],
            safe_parts: Vec::new(),
            command: None,
        });
    }

    // OpenCode cache & data dirs
    let opencode_cache = env
        .xdg_cache_home
        .as_ref()
        .map(|d| d.join("opencode"))
        .or_else(|| env.home.as_ref().map(|h| h.join(".cache").join("opencode")));
    if let Some(cache_dir) = opencode_cache
        && key.starts_with(canonical_key(&cache_dir))
    {
        let allocated_bytes = measure_allocated(path, is_symlink);
        return Some(PathExplanation {
            path: path_str,
            exists: true,
            verdict: DevSafety::Safe.verdict_slug().into(),
            kind: "cache".into(),
            owner: Some("opencode".into()),
            project: None,
            project_exists: None,
            state: None,
            in_use: false,
            branch: None,
            merged_into: None,
            upstream_gone: None,
            suggested_action: Some("delete".into()),
            allocated_bytes,
            rebuildable_bytes: allocated_bytes.unwrap_or(0),
            original_file_count: 0,
            reasons: vec!["OpenCode cache; rebuilt automatically when needed".into()],
            safe_parts: Vec::new(),
            command: None,
        });
    }

    let opencode_data = env
        .xdg_data_home
        .as_ref()
        .map(|d| d.join("opencode"))
        .or_else(|| {
            env.home
                .as_ref()
                .map(|h| h.join(".local").join("share").join("opencode"))
        });
    if let Some(data_dir) = opencode_data
        && let Ok(rel) = key.strip_prefix(canonical_key(&data_dir))
    {
        let first = rel
            .components()
            .next()
            .and_then(|c| c.as_os_str().to_str())
            .unwrap_or("");
        let (verdict, kind, reasons) = if first == "log" && meta.file_type().is_file() {
            let old =
                modified_secs(meta).is_some_and(|m| env.now_secs.saturating_sub(m) >= DAY_SECS);
            if old {
                (
                    DevSafety::Safe,
                    "cache",
                    vec!["Old OpenCode log file".into()],
                )
            } else {
                (
                    DevSafety::Review,
                    "cache",
                    vec!["Recent OpenCode log file; may still be in use".into()],
                )
            }
        } else if matches!(first, "snapshot" | "tool-output" | "storage") {
            (
                DevSafety::Review,
                "history",
                vec![
                    "OpenCode saved history or workspace snapshot; review before removing".into(),
                    "Manage sessions with `opencode session delete`".into(),
                ],
            )
        } else if first == "log" {
            (
                DevSafety::Review,
                "cache",
                vec!["OpenCode log directory; keep newest log while running".into()],
            )
        } else {
            (
                DevSafety::Keep,
                "protected",
                vec!["Protected OpenCode database or state".into()],
            )
        };
        let allocated_bytes = if verdict == DevSafety::Keep {
            None
        } else {
            measure_allocated(path, is_symlink)
        };
        let rebuildable_bytes = if verdict == DevSafety::Safe {
            allocated_bytes.unwrap_or(0)
        } else {
            0
        };
        return Some(PathExplanation {
            path: path_str,
            exists: true,
            verdict: verdict.verdict_slug().into(),
            kind: kind.into(),
            owner: Some("opencode".into()),
            project: None,
            project_exists: None,
            state: None,
            in_use: false,
            branch: None,
            merged_into: None,
            upstream_gone: None,
            suggested_action: Some(default_suggested_action(verdict).into()),
            allocated_bytes,
            rebuildable_bytes,
            original_file_count: 0,
            reasons,
            safe_parts: Vec::new(),
            command: None,
        });
    }

    // T3 Code (~/.t3)
    if let Some(home) = env.home.as_deref() {
        let t3_dir = home.join(".t3");
        if let Ok(rel) = key.strip_prefix(canonical_key(&t3_dir)) {
            let comps: Vec<_> = rel
                .components()
                .map(|c| c.as_os_str().to_str().unwrap_or(""))
                .collect();
            let first = comps.first().copied().unwrap_or("");
            let second = comps.get(1).copied().unwrap_or("");

            if first == "caches" {
                let allocated_bytes = measure_allocated(path, is_symlink);
                return Some(PathExplanation {
                    path: path_str,
                    exists: true,
                    verdict: DevSafety::Safe.verdict_slug().into(),
                    kind: "cache".into(),
                    owner: Some("t3".into()),
                    project: None,
                    project_exists: None,
                    state: None,
                    in_use: false,
                    branch: None,
                    merged_into: None,
                    upstream_gone: None,
                    suggested_action: Some("delete".into()),
                    allocated_bytes,
                    rebuildable_bytes: allocated_bytes.unwrap_or(0),
                    original_file_count: 0,
                    reasons: vec!["T3 Code cache; rebuilt automatically when needed".into()],
                    safe_parts: Vec::new(),
                    command: None,
                });
            }

            if first == "scratch" && !second.is_empty() {
                let allocated_bytes = measure_allocated(path, is_symlink);
                let safe_part_paths = if !is_symlink && meta.file_type().is_dir() {
                    find_worktree_safe_parts(path, env)
                } else {
                    Vec::new()
                };
                let rebuildable_bytes = sum_path_sizes(&safe_part_paths);
                let safe_parts: Vec<String> = safe_part_paths
                    .iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect();
                if !is_symlink
                    && meta.file_type().is_dir()
                    && let Some(info) = inspect_standalone_git_repo(path)
                {
                    let modified = modified_secs(meta);
                    let (_sub, _expl, state, suggested_action, reasons) =
                        summarize_standalone_git_repo(&info, true, modified, env.now_secs);
                    let upstream_gone = info
                        .merge_status
                        .branch
                        .as_ref()
                        .map(|_| info.merge_status.upstream_gone);
                    return Some(PathExplanation {
                        path: path_str,
                        exists: true,
                        verdict: DevSafety::Review.verdict_slug().into(),
                        kind: "scratch".into(),
                        owner: Some("t3".into()),
                        project: Some(second.into()),
                        project_exists: None,
                        state,
                        in_use: false,
                        branch: info.merge_status.branch,
                        merged_into: info.merge_status.merged_into,
                        upstream_gone,
                        suggested_action: Some(suggested_action.into()),
                        allocated_bytes,
                        rebuildable_bytes,
                        original_file_count: 0,
                        reasons,
                        safe_parts,
                        command: None,
                    });
                }
                return Some(PathExplanation {
                    path: path_str,
                    exists: true,
                    verdict: DevSafety::Review.verdict_slug().into(),
                    kind: "scratch".into(),
                    owner: Some("t3".into()),
                    project: Some(second.into()),
                    project_exists: None,
                    state: None,
                    in_use: false,
                    branch: None,
                    merged_into: None,
                    upstream_gone: None,
                    suggested_action: Some("review".into()),
                    allocated_bytes,
                    rebuildable_bytes,
                    original_file_count: 0,
                    reasons: vec!["T3 Code scratch workspace; review before removing".into()],
                    safe_parts,
                    command: None,
                });
            }

            if first == "userdata" {
                let is_sqlite = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("sqlite"));
                let (verdict, kind, reason) = if second == "logs" && meta.file_type().is_file() {
                    let old = modified_secs(meta)
                        .is_some_and(|m| env.now_secs.saturating_sub(m) >= DAY_SECS);
                    if old {
                        (DevSafety::Safe, "cache", "Old T3 Code rotated log file")
                    } else {
                        (
                            DevSafety::Review,
                            "cache",
                            "Recent T3 Code log file; keep newest log",
                        )
                    }
                } else if matches!(
                    second,
                    "attachments" | "browser-artifacts" | "antigravity-tmp"
                ) {
                    (
                        DevSafety::Review,
                        "history",
                        "Saved T3 Code artifacts; review before removing",
                    )
                } else if is_sqlite || T3_PROTECTED_NAMES.contains(&second) || second.is_empty() {
                    (
                        DevSafety::Keep,
                        "protected",
                        "Protected T3 Code database, secrets, or provider state",
                    )
                } else {
                    (
                        DevSafety::Keep,
                        "protected",
                        "Unrecognized T3 Code userdata folder kept protected",
                    )
                };
                let allocated_bytes = if verdict == DevSafety::Keep {
                    None
                } else {
                    measure_allocated(path, is_symlink)
                };
                let rebuildable_bytes = if verdict == DevSafety::Safe {
                    allocated_bytes.unwrap_or(0)
                } else {
                    0
                };
                return Some(PathExplanation {
                    path: path_str,
                    exists: true,
                    verdict: verdict.verdict_slug().into(),
                    kind: kind.into(),
                    owner: Some("t3".into()),
                    project: None,
                    project_exists: None,
                    state: None,
                    in_use: false,
                    branch: None,
                    merged_into: None,
                    upstream_gone: None,
                    suggested_action: Some(default_suggested_action(verdict).into()),
                    allocated_bytes,
                    rebuildable_bytes,
                    original_file_count: 0,
                    reasons: vec![reason.into()],
                    safe_parts: Vec::new(),
                    command: None,
                });
            }
        }
    }

    // Cursor (~/.cursor and ~/Library/Application Support/Cursor)
    if let Some(home) = env.home.as_deref() {
        let cursor_dir = home.join(".cursor");
        if let Ok(rel) = key.strip_prefix(canonical_key(&cursor_dir)) {
            let first = rel
                .components()
                .next()
                .and_then(|c| c.as_os_str().to_str())
                .unwrap_or("");
            let (verdict, kind, reason) = if first == "chats" {
                (
                    DevSafety::Review,
                    "history",
                    "Saved Cursor chat history; review before removing",
                )
            } else {
                (
                    DevSafety::Keep,
                    "protected",
                    "Protected Cursor configuration or state",
                )
            };
            let allocated_bytes = if verdict == DevSafety::Keep {
                None
            } else {
                measure_allocated(path, is_symlink)
            };
            return Some(PathExplanation {
                path: path_str,
                exists: true,
                verdict: verdict.verdict_slug().into(),
                kind: kind.into(),
                owner: Some("cursor".into()),
                project: None,
                project_exists: None,
                state: None,
                in_use: false,
                branch: None,
                merged_into: None,
                upstream_gone: None,
                suggested_action: Some(default_suggested_action(verdict).into()),
                allocated_bytes,
                rebuildable_bytes: 0,
                original_file_count: 0,
                reasons: vec![reason.into()],
                safe_parts: Vec::new(),
                command: None,
            });
        }

        for (app_name, owner) in [("Cursor", "cursor"), ("Antigravity", "antigravity")] {
            let app_support = home
                .join("Library")
                .join("Application Support")
                .join(app_name);
            if let Ok(rel) = key.strip_prefix(canonical_key(&app_support)) {
                let first = rel
                    .components()
                    .next()
                    .and_then(|c| c.as_os_str().to_str())
                    .unwrap_or("");
                let (verdict, kind, reason) = if ELECTRON_SAFE_CACHES.contains(&first) {
                    (
                        DevSafety::Safe,
                        "cache",
                        "Electron cache; rebuilt automatically",
                    )
                } else {
                    (
                        DevSafety::Keep,
                        "protected",
                        "Protected application state or settings",
                    )
                };
                let allocated_bytes = if verdict == DevSafety::Keep {
                    None
                } else {
                    measure_allocated(path, is_symlink)
                };
                let rebuildable_bytes = if verdict == DevSafety::Safe {
                    allocated_bytes.unwrap_or(0)
                } else {
                    0
                };
                return Some(PathExplanation {
                    path: path_str,
                    exists: true,
                    verdict: verdict.verdict_slug().into(),
                    kind: kind.into(),
                    owner: Some(owner.into()),
                    project: None,
                    project_exists: None,
                    state: None,
                    in_use: false,
                    branch: None,
                    merged_into: None,
                    upstream_gone: None,
                    suggested_action: Some(default_suggested_action(verdict).into()),
                    allocated_bytes,
                    rebuildable_bytes,
                    original_file_count: 0,
                    reasons: vec![reason.into()],
                    safe_parts: Vec::new(),
                    command: None,
                });
            }
        }
    }

    // Gemini / Antigravity (~/.gemini)
    if let Some(home) = env.home.as_deref() {
        let gemini_dir = home.join(".gemini");
        if let Ok(rel) = key.strip_prefix(canonical_key(&gemini_dir)) {
            let comps: Vec<_> = rel
                .components()
                .map(|c| c.as_os_str().to_str().unwrap_or(""))
                .collect();
            let first = comps.first().copied().unwrap_or("");
            let second = comps.get(1).copied().unwrap_or("");
            let owner = if first.starts_with("antigravity") {
                "antigravity"
            } else {
                "gemini"
            };
            let (verdict, kind, reason) = if first == "tmp" {
                (
                    DevSafety::Review,
                    "history",
                    "Gemini CLI history, checkpoints, and temp files; review before removing",
                )
            } else if first.starts_with("antigravity")
                && matches!(second, "conversations" | "browser_recordings" | "brain")
            {
                (
                    DevSafety::Review,
                    "history",
                    "Saved Antigravity history or artifacts; review before removing",
                )
            } else {
                (
                    DevSafety::Keep,
                    "protected",
                    "Protected Gemini or Antigravity config, credentials, or state",
                )
            };
            let allocated_bytes = if verdict == DevSafety::Keep {
                None
            } else {
                measure_allocated(path, is_symlink)
            };
            return Some(PathExplanation {
                path: path_str,
                exists: true,
                verdict: verdict.verdict_slug().into(),
                kind: kind.into(),
                owner: Some(owner.into()),
                project: None,
                project_exists: None,
                state: None,
                in_use: false,
                branch: None,
                merged_into: None,
                upstream_gone: None,
                suggested_action: Some(default_suggested_action(verdict).into()),
                allocated_bytes,
                rebuildable_bytes: 0,
                original_file_count: 0,
                reasons: vec![reason.into()],
                safe_parts: Vec::new(),
                command: None,
            });
        }
    }

    // Pi (~/.pi/agent or PI_CODING_AGENT_DIR)
    let default_pi = env.home.as_ref().map(|h| h.join(".pi").join("agent"));
    if let Some(pi_dir) = env.pi_dir.as_deref().or(default_pi.as_deref())
        && let Ok(rel) = key.strip_prefix(canonical_key(pi_dir))
    {
        let first = rel
            .components()
            .next()
            .and_then(|c| c.as_os_str().to_str())
            .unwrap_or("");
        let (verdict, kind, reason) = if first == "sessions" {
            (
                DevSafety::Review,
                "history",
                "Pi session history; review before removing",
            )
        } else {
            (
                DevSafety::Keep,
                "protected",
                "Protected Pi state or configuration",
            )
        };
        let allocated_bytes = if verdict == DevSafety::Keep {
            None
        } else {
            measure_allocated(path, is_symlink)
        };
        return Some(PathExplanation {
            path: path_str,
            exists: true,
            verdict: verdict.verdict_slug().into(),
            kind: kind.into(),
            owner: Some("pi".into()),
            project: None,
            project_exists: None,
            state: None,
            in_use: false,
            branch: None,
            merged_into: None,
            upstream_gone: None,
            suggested_action: Some(default_suggested_action(verdict).into()),
            allocated_bytes,
            rebuildable_bytes: 0,
            original_file_count: 0,
            reasons: vec![reason.into()],
            safe_parts: Vec::new(),
            command: None,
        });
    }

    None
}

fn explain_temp_entry(
    path: &Path,
    resolved: &Path,
    meta: &Metadata,
    env: &DevEnv,
    is_symlink: bool,
) -> Option<PathExplanation> {
    let key = canonical_key(resolved);
    let in_temp = [env.temp_dir.as_deref(), env.shared_tmp.as_deref()]
        .into_iter()
        .flatten()
        .any(|root| {
            let root_key = canonical_key(root);
            key != root_key && key.starts_with(&root_key)
        });
    if !in_temp {
        return None;
    }

    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let is_cache = !is_symlink && meta.file_type().is_dir() && is_safe_temp_cache(path, name);
    let allocated_bytes = measure_allocated(path, is_symlink);
    if !is_symlink
        && meta.file_type().is_dir()
        && let Some(info) = inspect_standalone_git_repo(path)
    {
        let modified = modified_secs(meta);
        let (_sub, _expl, state, suggested_action, reasons) =
            summarize_standalone_git_repo(&info, true, modified, env.now_secs);
        let upstream_gone = info
            .merge_status
            .branch
            .as_ref()
            .map(|_| info.merge_status.upstream_gone);
        return Some(PathExplanation {
            path: path.to_string_lossy().into_owned(),
            exists: true,
            verdict: DevSafety::Review.verdict_slug().into(),
            kind: "scratch".into(),
            owner: None,
            project: None,
            project_exists: None,
            state,
            in_use: false,
            branch: info.merge_status.branch,
            merged_into: info.merge_status.merged_into,
            upstream_gone,
            suggested_action: Some(suggested_action.into()),
            allocated_bytes,
            rebuildable_bytes: 0,
            original_file_count: 0,
            reasons,
            safe_parts: Vec::new(),
            command: None,
        });
    }
    let (verdict, kind, reason) = if is_cache {
        (
            DevSafety::Safe,
            "cache",
            "Known regenerable cache in temporary directory",
        )
    } else {
        (
            DevSafety::Review,
            "scratch",
            "Temporary file or folder with unknown owner; review before removing",
        )
    };
    let rebuildable_bytes = if verdict == DevSafety::Safe {
        allocated_bytes.unwrap_or(0)
    } else {
        0
    };

    Some(PathExplanation {
        path: path.to_string_lossy().into_owned(),
        exists: true,
        verdict: verdict.verdict_slug().into(),
        kind: kind.into(),
        owner: None,
        project: None,
        project_exists: None,
        state: None,
        in_use: false,
        branch: None,
        merged_into: None,
        upstream_gone: None,
        suggested_action: Some(default_suggested_action(verdict).into()),
        allocated_bytes,
        rebuildable_bytes,
        original_file_count: 0,
        reasons: vec![reason.into()],
        safe_parts: Vec::new(),
        command: None,
    })
}

fn explain_standalone_repo(path: &Path, env: &DevEnv) -> Option<PathExplanation> {
    let info = inspect_standalone_git_repo(path)?;
    let modified = fs::symlink_metadata(path)
        .ok()
        .and_then(|m| modified_secs(&m));
    let (_sub, _expl, state, _suggested_action, reasons) =
        summarize_standalone_git_repo(&info, false, modified, env.now_secs);
    let upstream_gone = info
        .merge_status
        .branch
        .as_ref()
        .map(|_| info.merge_status.upstream_gone);
    let project = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty());

    Some(PathExplanation {
        path: path.to_string_lossy().into_owned(),
        exists: true,
        verdict: DevSafety::Review.verdict_slug().into(),
        kind: "repo".into(),
        owner: Some("project".into()),
        project,
        project_exists: Some(true),
        state,
        in_use: false,
        branch: info.merge_status.branch,
        merged_into: info.merge_status.merged_into,
        upstream_gone,
        // Never suggest deleting a normal main repository outside temp/scratch folders.
        suggested_action: Some("review".into()),
        allocated_bytes: None,
        rebuildable_bytes: 0,
        original_file_count: 0,
        reasons,
        safe_parts: Vec::new(),
        command: None,
    })
}

fn default_suggested_action(verdict: DevSafety) -> &'static str {
    match verdict {
        DevSafety::Safe => "delete",
        DevSafety::Review | DevSafety::Command => "review",
        DevSafety::InUse | DevSafety::Keep => "keep",
    }
}

fn explain_known_cache(
    path: &Path,
    resolved: &Path,
    env: &DevEnv,
    cache_overrides: &CacheOverrides,
    is_symlink: bool,
) -> Option<PathExplanation> {
    let classification = classify_toolchain_path(resolved, env, cache_overrides)
        .or_else(|| classify_cache_path(resolved, env, cache_overrides))?;
    let allocated_bytes = measure_allocated(path, is_symlink);
    let rebuildable_bytes = if classification.safety == DevSafety::Safe {
        allocated_bytes.unwrap_or(0)
    } else {
        0
    };

    Some(PathExplanation {
        path: path.to_string_lossy().into_owned(),
        exists: true,
        verdict: classification.safety.verdict_slug().into(),
        kind: "cache".into(),
        owner: classification.owner.map(str::to_owned),
        project: None,
        project_exists: None,
        state: None,
        in_use: classification.safety == DevSafety::InUse,
        branch: None,
        merged_into: None,
        upstream_gone: None,
        suggested_action: Some(default_suggested_action(classification.safety).into()),
        allocated_bytes,
        rebuildable_bytes,
        original_file_count: 0,
        reasons: vec![classification.reason],
        safe_parts: Vec::new(),
        command: classification.command,
    })
}

fn infer_protected_owner(path: &Path, resolved: &Path, env: &DevEnv) -> Option<&'static str> {
    let check_strs = [
        path.to_string_lossy().replace('\\', "/"),
        resolved.to_string_lossy().replace('\\', "/"),
    ];
    if let Some(cfg) = env.claude_config_dir.as_deref() {
        let cfg_key = canonical_key(cfg);
        if canonical_key(resolved).starts_with(&cfg_key) {
            return Some("claude");
        }
    }
    if let Some(codex) = env.codex_home.as_deref() {
        let codex_key = canonical_key(codex);
        if canonical_key(resolved).starts_with(&codex_key) {
            return Some("codex");
        }
    }
    for s in &check_strs {
        if s.contains("/.claude/") || s.ends_with("/.claude") {
            return Some("claude");
        }
        if s.contains("/.codex/") || s.ends_with("/.codex") {
            return Some("codex");
        }
        if s.contains("/antigravity") {
            return Some("antigravity");
        }
        if s.contains("/.cursor/") || s.ends_with("/.cursor") {
            return Some("cursor");
        }
        if s.contains("/.t3/") || s.ends_with("/.t3") {
            return Some("t3");
        }
        if s.contains("/opencode/") || s.ends_with("/opencode") {
            return Some("opencode");
        }
        if s.contains("/.pi/") || s.ends_with("/.pi") {
            return Some("pi");
        }
        if s.contains("/.android/") || s.ends_with("/.android") {
            return Some("android");
        }
        if s.contains("/.ollama/") || s.ends_with("/.ollama") {
            return Some("ollama");
        }
        if s.contains("/huggingface/") || s.ends_with("/huggingface") {
            return Some("huggingface");
        }
    }
    Some("system")
}

/// Sum `allocated_bytes` of non-overlapping paths.
fn sum_path_sizes(paths: &[PathBuf]) -> u64 {
    let mut keyed: Vec<(PathBuf, &Path)> = paths
        .iter()
        .map(|p| (canonical_key(p), p.as_path()))
        .collect();
    keyed.sort_by_key(|(k, _)| k.components().count());
    let mut kept: Vec<(PathBuf, &Path)> = Vec::new();
    let mut seen = HashSet::new();
    for (key, p) in keyed {
        if !seen.insert(key.clone()) {
            continue;
        }
        if kept.iter().any(|(parent, _)| key.starts_with(parent)) {
            continue;
        }
        kept.push((key, p));
    }
    kept.into_iter()
        .filter_map(|(_, p)| sizing::measure_allocated(p, &|| false))
        .fold(0u64, u64::saturating_add)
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
    use std::process::Command;
    use std::time::SystemTime;

    fn make_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "storage-saver-explain-test-{}-{}-{}",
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

    fn test_env(home: PathBuf, now_secs: u64) -> DevEnv {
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
            now_secs,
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
            .expect("git must be installed");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn explains_missing_protected_and_unknown_paths() {
        let root = make_temp_dir("basic");
        let env = test_env(root.clone(), current_secs() + 86_400);
        let cfg = DevScanConfig::default();

        let missing = explain_path_with(&root.join("does-not-exist"), &env, &cfg);
        assert!(!missing.exists);
        assert_eq!(missing.verdict, "keep");
        assert_eq!(missing.kind, "unknown");

        // Protected via `scan::is_protected_path` (Docker disk image name matches on any home).
        let docker_img = root.join("docker.raw");
        fs::write(&docker_img, b"img").unwrap();
        let protected = explain_path_with(&docker_img, &env, &cfg);
        assert!(protected.exists);
        assert_eq!(protected.verdict, "keep");
        assert_eq!(protected.kind, "protected");

        // Protected AI tool state under `env.home`.
        let claude_settings = root.join(".claude").join("settings.json");
        fs::create_dir_all(claude_settings.parent().unwrap()).unwrap();
        fs::write(&claude_settings, b"{}").unwrap();
        let protected_claude = explain_path_with(&claude_settings, &env, &cfg);
        assert!(protected_claude.exists);
        assert_eq!(protected_claude.verdict, "keep");
        assert_eq!(protected_claude.kind, "protected");
        assert_eq!(protected_claude.owner.as_deref(), Some("claude"));

        let mystery = root.join("random-folder");
        fs::create_dir_all(&mystery).unwrap();
        let unknown = explain_path_with(&mystery, &env, &cfg);
        assert!(unknown.exists);
        assert_eq!(unknown.verdict, "review");
        assert_eq!(unknown.kind, "unknown");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn explains_claude_sessions_clean_loose_active_and_child_node_modules() {
        let root = make_temp_dir("claude-sess");
        let claude_cfg = root.join(".claude");
        let claude_tmp = root.join("claude-tmp");
        let proj = claude_tmp.join("-Users-alice-projects-demo");
        fs::create_dir_all(claude_cfg.join("sessions")).unwrap();

        let clean_id = "00000000-0000-0000-0000-000000000001";
        let loose_id = "00000000-0000-0000-0000-000000000002";
        let active_id = "00000000-0000-0000-0000-000000000003";

        let clean_dir = proj.join(clean_id);
        fs::create_dir_all(clean_dir.join("node_modules").join("pkg")).unwrap();
        fs::write(
            clean_dir.join("node_modules").join("pkg").join("a.js"),
            vec![1u8; 8192],
        )
        .unwrap();

        let loose_dir = proj.join(loose_id);
        let loose_nm = loose_dir
            .join("scratchpad")
            .join("app")
            .join("node_modules");
        fs::create_dir_all(&loose_nm).unwrap();
        fs::write(loose_nm.join("dep.js"), vec![2u8; 8192]).unwrap();
        fs::write(
            loose_dir.join("scratchpad").join("notes.md"),
            b"important notes",
        )
        .unwrap();

        let active_dir = proj.join(active_id);
        fs::create_dir_all(&active_dir).unwrap();
        fs::write(active_dir.join("work.txt"), b"busy").unwrap();
        fs::write(
            claude_cfg.join("sessions").join("live.json"),
            format!(
                r#"{{"sessionId":"{active_id}","pid":{}}}"#,
                std::process::id()
            ),
        )
        .unwrap();

        let mut env = test_env(root.clone(), current_secs() + 5 * DAY_SECS);
        env.claude_config_dir = Some(claude_cfg);
        env.claude_tmp_dir = Some(claude_tmp);
        let cfg = DevScanConfig::default();

        let clean = explain_path_with(&clean_dir, &env, &cfg);
        assert_eq!(clean.verdict, "safe");
        assert_eq!(clean.kind, "scratch");
        assert_eq!(clean.owner.as_deref(), Some("claude"));
        assert_eq!(clean.project.as_deref(), Some("demo"));
        assert_eq!(clean.original_file_count, 0);
        assert!(clean.rebuildable_bytes > 0);

        let loose = explain_path_with(&loose_dir, &env, &cfg);
        assert_eq!(loose.verdict, "review");
        assert_eq!(loose.original_file_count, 1);
        assert_eq!(
            loose.safe_parts,
            vec![loose_nm.to_string_lossy().into_owned()]
        );
        assert!(loose.rebuildable_bytes > 0);

        let child_nm = explain_path_with(&loose_nm, &env, &cfg);
        assert_eq!(child_nm.verdict, "safe");
        assert_eq!(child_nm.kind, "deps");
        assert_eq!(child_nm.owner.as_deref(), Some("claude"));

        // Build output that needs a look elsewhere is not safe just for being in a session.
        let app = loose_nm.parent().unwrap();
        fs::write(app.join("package.json"), "{}").unwrap();
        fs::create_dir_all(app.join("dist")).unwrap();
        let child_dist = explain_path_with(&app.join("dist"), &env, &cfg);
        assert_eq!(child_dist.verdict, "review");

        let active = explain_path_with(&active_dir, &env, &cfg);
        assert_eq!(active.verdict, "in_use");
        assert!(active.in_use);
        assert_eq!(active.state.as_deref(), Some("running"));

        // Child inside an active session MUST also be in_use, never safe.
        let active_nm = active_dir.join("node_modules");
        fs::create_dir_all(&active_nm).unwrap();
        let active_child = explain_path_with(&active_nm, &env, &cfg);
        assert_eq!(active_child.verdict, "in_use");
        assert!(active_child.in_use);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn explains_dirty_worktree_with_node_modules() {
        let root = make_temp_dir("dirty-wt");
        let main = root.join("repo");
        fs::create_dir_all(&main).unwrap();
        run_git(&main, &["init", "-b", "main"]);
        fs::write(main.join("README.md"), "hi\n").unwrap();
        run_git(&main, &["add", "."]);
        run_git(&main, &["commit", "-m", "init"]);

        let wt = main.join(".claude").join("worktrees").join("feat");
        fs::create_dir_all(wt.parent().unwrap()).unwrap();
        run_git(
            &main,
            &["worktree", "add", "-b", "feat", wt.to_str().unwrap()],
        );
        fs::write(wt.join("dirty.txt"), "uncommitted").unwrap();
        fs::create_dir_all(wt.join("node_modules").join("pkg")).unwrap();
        fs::write(
            wt.join("node_modules").join("pkg").join("index.js"),
            vec![3u8; 8192],
        )
        .unwrap();
        fs::write(wt.join("package.json"), "{}").unwrap();
        fs::write(wt.join("package-lock.json"), "{}").unwrap();

        let env = test_env(root.clone(), current_secs() + 86_400);
        let exp = explain_path_with(&wt, &env, &DevScanConfig::default());
        assert_eq!(exp.verdict, "review");
        assert_eq!(exp.kind, "worktree");
        assert_eq!(exp.owner.as_deref(), Some("claude"));
        assert!(!exp.in_use);
        assert!(exp.rebuildable_bytes > 0);
        assert!(exp.reasons.iter().any(|r| r.contains("uncommitted")));
        assert!(exp.safe_parts.iter().any(|p| p.ends_with("node_modules")));
        assert!(
            exp.command
                .as_deref()
                .is_some_and(|c| c.starts_with("git -C ") && !c.contains("--force"))
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn explains_node_modules_and_dist_variants() {
        let root = make_temp_dir("artifacts");
        let env = test_env(root.clone(), current_secs() + 86_400);
        let cfg = DevScanConfig::default();

        // node_modules with lockfile -> safe
        let with_lock = root.join("with-lock");
        fs::create_dir_all(with_lock.join("node_modules")).unwrap();
        fs::write(with_lock.join("package.json"), "{}").unwrap();
        fs::write(with_lock.join("pnpm-lock.yaml"), "").unwrap();
        let exp_safe_nm = explain_path_with(&with_lock.join("node_modules"), &env, &cfg);
        assert_eq!(exp_safe_nm.verdict, "safe");
        assert_eq!(exp_safe_nm.kind, "deps");

        // node_modules without lockfile -> review
        let no_lock = root.join("no-lock");
        fs::create_dir_all(no_lock.join("node_modules")).unwrap();
        fs::write(no_lock.join("package.json"), "{}").unwrap();
        let exp_review_nm = explain_path_with(&no_lock.join("node_modules"), &env, &cfg);
        assert_eq!(exp_review_nm.verdict, "review");
        assert_eq!(exp_review_nm.kind, "deps");

        // dist gitignored + build script -> safe
        let dist_safe = root.join("dist-safe");
        fs::create_dir_all(dist_safe.join("dist")).unwrap();
        fs::write(
            dist_safe.join("package.json"),
            r#"{"scripts":{"build":"vite build"}}"#,
        )
        .unwrap();
        fs::write(dist_safe.join(".gitignore"), "dist/\n").unwrap();
        run_git(&dist_safe, &["init", "-b", "main"]);
        let exp_dist_safe = explain_path_with(&dist_safe.join("dist"), &env, &cfg);
        assert_eq!(exp_dist_safe.verdict, "safe");
        assert_eq!(exp_dist_safe.kind, "build");

        // dist not gitignored -> review
        let dist_tracked = root.join("dist-tracked");
        fs::create_dir_all(dist_tracked.join("dist")).unwrap();
        fs::write(
            dist_tracked.join("package.json"),
            r#"{"scripts":{"build":"vite build"}}"#,
        )
        .unwrap();
        run_git(&dist_tracked, &["init", "-b", "main"]);
        let exp_dist_tracked = explain_path_with(&dist_tracked.join("dist"), &env, &cfg);
        assert_eq!(exp_dist_tracked.verdict, "review");
        assert_eq!(exp_dist_tracked.kind, "build");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn explains_ai_tool_caches_and_histories() {
        let root = make_temp_dir("ai-tools");
        let env = test_env(root.clone(), current_secs() + 86_400);
        let cfg = DevScanConfig::default();

        let claude_cache = root.join(".claude").join("cache");
        let claude_paste = root.join(".claude").join("paste-cache");
        let codex_tmp = root.join(".codex").join(".tmp");
        let codex_sessions = root.join(".codex").join("sessions");
        let t3_caches = root.join(".t3").join("caches");
        let t3_scratch = root.join(".t3").join("scratch").join("demo");
        let t3_nm = t3_scratch.join("node_modules");
        let vm_bundles = root
            .join("Library")
            .join("Application Support")
            .join("Claude")
            .join("vm_bundles");
        let opencode_cache = root.join(".cache").join("opencode");
        let opencode_storage = root
            .join(".local")
            .join("share")
            .join("opencode")
            .join("storage");
        let pnpm_store = root.join("Library").join("pnpm").join("store");
        let cargo_reg = root.join(".cargo").join("registry");

        for d in [
            &claude_cache,
            &claude_paste,
            &codex_tmp,
            &codex_sessions,
            &t3_caches,
            &t3_nm,
            &vm_bundles,
            &opencode_cache,
            &opencode_storage,
            &pnpm_store,
            &cargo_reg,
        ] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(t3_scratch.join("package.json"), "{}").unwrap();
        fs::write(t3_scratch.join("package-lock.json"), "{}").unwrap();

        let c_cache = explain_path_with(&claude_cache, &env, &cfg);
        assert_eq!(c_cache.verdict, "safe");
        assert_eq!(c_cache.kind, "cache");
        assert_eq!(c_cache.owner.as_deref(), Some("claude"));

        let c_paste = explain_path_with(&claude_paste, &env, &cfg);
        assert_eq!(c_paste.verdict, "review");
        assert_eq!(c_paste.kind, "history");

        let x_tmp = explain_path_with(&codex_tmp, &env, &cfg);
        assert_eq!(x_tmp.verdict, "safe");
        assert_eq!(x_tmp.owner.as_deref(), Some("codex"));

        let x_sess = explain_path_with(&codex_sessions, &env, &cfg);
        assert_eq!(x_sess.verdict, "review");
        assert_eq!(x_sess.kind, "history");

        let t3_c = explain_path_with(&t3_caches, &env, &cfg);
        assert_eq!(t3_c.verdict, "safe");
        assert_eq!(t3_c.owner.as_deref(), Some("t3"));

        let t3_s = explain_path_with(&t3_scratch, &env, &cfg);
        assert_eq!(t3_s.verdict, "review");
        assert_eq!(t3_s.kind, "scratch");
        assert!(t3_s.safe_parts.iter().any(|p| p.ends_with("node_modules")));

        let vm = explain_path_with(&vm_bundles, &env, &cfg);
        assert_eq!(vm.verdict, "review");
        assert_eq!(vm.owner.as_deref(), Some("claude"));

        let oc_c = explain_path_with(&opencode_cache, &env, &cfg);
        assert_eq!(oc_c.verdict, "safe");
        assert_eq!(oc_c.owner.as_deref(), Some("opencode"));

        let oc_s = explain_path_with(&opencode_storage, &env, &cfg);
        assert_eq!(oc_s.verdict, "review");
        assert_eq!(oc_s.kind, "history");
        assert!(
            oc_s.reasons
                .iter()
                .any(|r| r.contains("opencode session delete"))
        );

        let pnpm = explain_path_with(&pnpm_store, &env, &cfg);
        assert_eq!(pnpm.verdict, "command");
        assert_eq!(pnpm.command.as_deref(), Some("pnpm store prune"));

        let cargo = explain_path_with(&cargo_reg, &env, &cfg);
        assert_eq!(cargo.verdict, "safe");
        assert_eq!(cargo.kind, "cache");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn explains_clean_merged_and_dirty_merged_worktrees_and_standalone_repos() {
        let root = make_temp_dir("merged-explain");
        let main = root.join("main");
        let tmp_dir = root.join("tmp");
        fs::create_dir_all(&main).unwrap();
        fs::create_dir_all(&tmp_dir).unwrap();
        run_git(&main, &["init", "-b", "main"]);
        fs::write(main.join("README.md"), "base\n").unwrap();
        run_git(&main, &["add", "."]);
        run_git(&main, &["commit", "-m", "initial"]);

        // Clean merged worktree
        let wt_clean = root.join("wt-clean-merged");
        run_git(
            &main,
            &[
                "worktree",
                "add",
                "-b",
                "feat/clean",
                wt_clean.to_str().unwrap(),
            ],
        );
        fs::write(wt_clean.join("clean.txt"), "c\n").unwrap();
        run_git(&wt_clean, &["add", "."]);
        run_git(&wt_clean, &["commit", "-m", "clean feat"]);
        run_git(
            &main,
            &["merge", "--no-ff", "feat/clean", "-m", "merge clean"],
        );

        // Dirty merged worktree
        let wt_dirty = root.join("wt-dirty-merged");
        run_git(
            &main,
            &[
                "worktree",
                "add",
                "-b",
                "feat/dirty",
                wt_dirty.to_str().unwrap(),
            ],
        );
        fs::write(wt_dirty.join("dirty.txt"), "d\n").unwrap();
        run_git(&wt_dirty, &["add", "."]);
        run_git(&wt_dirty, &["commit", "-m", "dirty feat"]);
        run_git(
            &main,
            &["merge", "--no-ff", "feat/dirty", "-m", "merge dirty"],
        );
        fs::write(wt_dirty.join("wip.txt"), "uncommitted").unwrap();

        // Standalone merged repo inside temp dir -> suggested_action = delete
        let tmp_repo = tmp_dir.join("merged-tmp-repo");
        fs::create_dir_all(&tmp_repo).unwrap();
        run_git(&tmp_repo, &["init", "-b", "main"]);
        fs::write(tmp_repo.join("a.txt"), "a\n").unwrap();
        run_git(&tmp_repo, &["add", "."]);
        run_git(&tmp_repo, &["commit", "-m", "init"]);
        run_git(&tmp_repo, &["checkout", "-b", "feat/tmp"]);
        fs::write(tmp_repo.join("b.txt"), "b\n").unwrap();
        run_git(&tmp_repo, &["add", "."]);
        run_git(&tmp_repo, &["commit", "-m", "feat"]);
        run_git(&tmp_repo, &["checkout", "main"]);
        run_git(&tmp_repo, &["merge", "--no-ff", "feat/tmp", "-m", "merge"]);
        run_git(&tmp_repo, &["checkout", "feat/tmp"]);

        let mut env = test_env(root.clone(), current_secs() + 86_400);
        env.temp_dir = Some(tmp_dir);
        let cfg = DevScanConfig::default();

        let clean_exp = explain_path_with(&wt_clean, &env, &cfg);
        assert_eq!(clean_exp.verdict, "command");
        assert_eq!(clean_exp.kind, "worktree");
        assert_eq!(clean_exp.branch.as_deref(), Some("feat/clean"));
        assert_eq!(clean_exp.merged_into.as_deref(), Some("main"));
        assert_eq!(clean_exp.state.as_deref(), Some("merged"));
        assert_eq!(
            clean_exp.suggested_action.as_deref(),
            Some("remove_worktree")
        );

        let dirty_exp = explain_path_with(&wt_dirty, &env, &cfg);
        assert_eq!(dirty_exp.verdict, "review");
        assert_eq!(dirty_exp.kind, "worktree");
        assert_eq!(dirty_exp.branch.as_deref(), Some("feat/dirty"));
        assert_eq!(dirty_exp.merged_into.as_deref(), Some("main"));
        assert_eq!(dirty_exp.state.as_deref(), Some("merged"));
        assert_eq!(dirty_exp.suggested_action.as_deref(), Some("review"));
        assert!(dirty_exp.reasons.iter().any(|r| r.contains("uncommitted")));

        let tmp_exp = explain_path_with(&tmp_repo, &env, &cfg);
        assert_eq!(tmp_exp.verdict, "review");
        assert_eq!(tmp_exp.branch.as_deref(), Some("feat/tmp"));
        assert_eq!(tmp_exp.merged_into.as_deref(), Some("main"));
        assert_eq!(tmp_exp.state.as_deref(), Some("merged"));
        assert_eq!(tmp_exp.suggested_action.as_deref(), Some("delete"));

        // Normal main repo outside temp/scratch -> NEVER suggest deleting.
        let main_exp = explain_path_with(&main, &env, &cfg);
        assert_eq!(main_exp.verdict, "review");
        assert_eq!(main_exp.kind, "repo");
        assert_eq!(main_exp.branch.as_deref(), Some("main"));
        assert_eq!(main_exp.merged_into, None);
        assert_eq!(main_exp.suggested_action.as_deref(), Some("review"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn explains_phase_1_caches_cypress_versions_local_app_data_and_overrides() {
        let root = make_temp_dir("phase13-caches");
        let local_app = root.join("AppData").join("Local");

        let conda = root.join("miniconda3").join("pkgs");
        let go_build = root.join("Library").join("Caches").join("go-build");
        let yarn_berry = root.join(".yarn").join("berry").join("cache");
        let cargo_git = root.join(".cargo").join("git");
        let rustup_dl = root.join(".rustup").join("downloads");
        let rustup_tc = root.join(".rustup").join("toolchains").join("stable");
        let maven = root.join(".m2").join("repository");
        let nuget = root.join(".nuget").join("packages");
        let pre_commit = root.join(".cache").join("pre-commit");
        let playwright = root.join("Library").join("Caches").join("ms-playwright");
        let win_pnpm = local_app.join("pnpm").join("store");
        let win_poetry = local_app.join("pypoetry").join("Cache");
        let cy_root = root.join("Library").join("Caches").join("Cypress");
        let cy_old = cy_root.join("12.17.4");
        let cy_new = cy_root.join("13.15.0");
        let cy_new_app = cy_new.join("Cypress.app");
        let cy_old_app = cy_old.join("Cypress.app");

        for dir in [
            &conda,
            &go_build,
            &yarn_berry,
            &cargo_git,
            &rustup_dl,
            &rustup_tc,
            &maven,
            &nuget,
            &pre_commit,
            &playwright,
            &win_pnpm,
            &win_poetry,
            &cy_old_app,
            &cy_new_app,
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(cy_old.join("binary_state.json"), b"{}").unwrap();
        fs::write(cy_new.join("binary_state.json"), b"{}").unwrap();
        let now = current_secs();
        fs::File::options()
            .write(true)
            .open(cy_old.join("binary_state.json"))
            .unwrap()
            .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(now + 60))
            .unwrap();
        fs::File::options()
            .write(true)
            .open(cy_new.join("binary_state.json"))
            .unwrap()
            .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(now + 300))
            .unwrap();

        let mut env = test_env(root.clone(), now + 86_400);
        env.local_app_data = Some(local_app);
        let cfg = DevScanConfig::default();

        // Conda and Windows pnpm store return Command.
        let conda_exp = explain_path_with(&conda, &env, &cfg);
        assert_eq!(conda_exp.verdict, "command");
        assert_eq!(conda_exp.kind, "cache");
        assert_eq!(conda_exp.command.as_deref(), Some("conda clean --all"));
        assert_eq!(conda_exp.rebuildable_bytes, 0);

        let win_pnpm_exp = explain_path_with(&win_pnpm, &env, &cfg);
        assert_eq!(win_pnpm_exp.verdict, "command");
        assert_eq!(win_pnpm_exp.command.as_deref(), Some("pnpm store prune"));

        // Safe caches across macOS home and Windows LOCALAPPDATA.
        for path in [
            &go_build,
            &yarn_berry,
            &cargo_git,
            &rustup_dl,
            &nuget,
            &pre_commit,
            &playwright,
            &win_poetry,
        ] {
            let exp = explain_path_with(path, &env, &cfg);
            assert_eq!(exp.verdict, "safe", "{}", path.display());
            assert_eq!(exp.kind, "cache", "{}", path.display());
        }

        // `mvn install` puts builds here that cannot be downloaded again.
        let maven_exp = explain_path_with(&maven, &env, &cfg);
        assert_eq!(maven_exp.verdict, "review");
        assert_eq!(maven_exp.kind, "cache");

        // Rustup toolchains must NEVER be classified as a safe cache.
        let tc_exp = explain_path_with(&rustup_tc, &env, &cfg);
        assert_eq!(tc_exp.verdict, "review");
        assert_eq!(tc_exp.kind, "unknown");

        // Cypress root and active version remain `review` (not overridden by `Library/Caches`);
        // strictly superseded older version and its children are `safe`.
        let cy_root_exp = explain_path_with(&cy_root, &env, &cfg);
        assert_eq!(cy_root_exp.verdict, "review");
        assert_eq!(cy_root_exp.kind, "cache");

        let cy_new_exp = explain_path_with(&cy_new, &env, &cfg);
        assert_eq!(cy_new_exp.verdict, "review");
        assert_eq!(cy_new_exp.kind, "cache");
        assert_eq!(explain_path_with(&cy_new_app, &env, &cfg).verdict, "review");

        let cy_old_exp = explain_path_with(&cy_old, &env, &cfg);
        assert_eq!(cy_old_exp.verdict, "safe");
        assert_eq!(cy_old_exp.kind, "cache");
        assert_eq!(explain_path_with(&cy_old_app, &env, &cfg).verdict, "safe");

        // Custom env overrides work only when validated.
        let custom_go = root.join("custom-gocache");
        fs::create_dir_all(&custom_go).unwrap();
        let overrides = CacheOverrides {
            gocache: Some(custom_go.clone()),
            ..CacheOverrides::default()
        };
        let unvalidated = explain_path_with_overrides(&custom_go, &env, &cfg, &overrides);
        assert_eq!(unvalidated.verdict, "review");
        assert_eq!(unvalidated.kind, "unknown");

        fs::write(
            custom_go.join("README"),
            b"This directory holds cached build artifacts from the Go build system.\n",
        )
        .unwrap();
        let validated = explain_path_with_overrides(&custom_go, &env, &cfg, &overrides);
        assert_eq!(validated.verdict, "safe");
        assert_eq!(validated.kind, "cache");

        let _ = fs::remove_dir_all(&root);
    }
}
