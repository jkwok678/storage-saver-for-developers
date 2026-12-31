//! AI coding tool cache, old history, and protected state detection.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, Metadata};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, UNIX_EPOCH};

use super::types::{
    DevEnv, DevEvidence, DevGroup, DevItem, DevItemKind, DevSafety, DevScanConfig, ReclaimableSize,
};
use super::versions::{VersionKey, parse_version_key};

const DAY_SECS: u64 = 86_400;

/// Limits for walking a history folder. Beyond them its age is treated as unknown.
const HISTORY_MAX_DEPTH: usize = 8;
const HISTORY_MAX_ENTRIES: usize = 20_000;

/// Upper bound on reading line 1 of a Codex session JSONL file for `session_meta`.
const CODEX_META_MAX_BYTES: u64 = 16 * 1024;

/// Upper bound on reading OpenCode project mappings from `opencode.db` via `sqlite3`.
const OPENCODE_SQLITE_TIMEOUT: Duration = Duration::from_secs(1);
const OPENCODE_SQLITE_MAX_BYTES: usize = 1024 * 1024;

/// Cap on backtracking steps when decoding hyphen-encoded project paths.
#[cfg(unix)]
const DECODE_MAX_STEPS: usize = 256;

const CLAUDE_KNOWN_NAMES: &[&str] = &[
    "cache",
    "debug",
    "paste-cache",
    "projects",
    "file-history",
    "sessions",
    "session-env",
    "settings.json",
    "settings.local.json",
    ".credentials.json",
    "CLAUDE.md",
    "skills",
    "plugins",
    "agents",
    "plans",
    "ide",
    "backups",
    "chrome",
    "shell-snapshots",
    "state",
    "rm-guard",
    "spares",
];

const CLAUDE_DESKTOP_CACHES: &[&str] = &[
    "Cache",
    "Code Cache",
    "GPUCache",
    "DawnGraphiteCache",
    "DawnWebGPUCache",
    "blob_storage",
];

const ELECTRON_IDE_CACHES: &[&str] = &[
    "Cache",
    "CachedData",
    "Code Cache",
    "GPUCache",
    "DawnGraphiteCache",
    "DawnWebGPUCache",
];

const CODEX_KNOWN_NAMES: &[&str] = &[
    ".tmp",
    "tmp",
    "cache",
    "sessions",
    "archived_sessions",
    "memories",
    "skills",
    "sqlite",
    "shell_snapshots",
];

const T3_USERDATA_KNOWN_NAMES: &[&str] = &[
    "logs",
    "attachments",
    "browser-artifacts",
    "antigravity-tmp",
    "secrets",
    "clerk",
    "providers",
    "opencode-servers",
    "relay-clients",
    "server-browser",
];

const OPENCODE_DATA_KNOWN_NAMES: &[&str] = &[
    "log",
    "snapshot",
    "tool-output",
    "storage",
    "repos",
    "shell",
];

const PI_KNOWN_NAMES: &[&str] = &["sessions"];

const ANTIGRAVITY_VARIANTS: &[(&str, &str)] = &[
    ("antigravity-ide", "Antigravity"),
    ("antigravity", "Antigravity app"),
    ("antigravity-cli", "Antigravity CLI"),
    ("antigravity-acp", "Antigravity ACP"),
    ("antigravity-backup", "Antigravity backup"),
];

pub(super) fn detect_ai_tools(env: &DevEnv, config: &DevScanConfig) -> Vec<DevItem> {
    let mut items = Vec::new();
    let mut detected_tools = Vec::new();

    let old_cutoff = env
        .now_secs
        .saturating_sub(config.old_session_days.saturating_mul(DAY_SECS));
    let log_cutoff = env.now_secs.saturating_sub(DAY_SECS);

    detect_claude(env, config, old_cutoff, &mut detected_tools, &mut items);
    detect_codex(env, config, old_cutoff, &mut detected_tools, &mut items);
    detect_t3(env, log_cutoff, &mut detected_tools, &mut items);
    detect_opencode(env, log_cutoff, &mut detected_tools, &mut items);
    detect_pi(env, config, old_cutoff, &mut detected_tools, &mut items);
    detect_cursor(env, &mut detected_tools, &mut items);
    detect_gemini(env, &mut detected_tools, &mut items);

    if !detected_tools.is_empty() {
        items.push(DevItem {
            id: "ai-tools:protected-credentials".into(),
            group: DevGroup::AiTools,
            kind: DevItemKind::AiToolKeep,
            title: "Sign-ins and settings".into(),
            subtitle: detected_tools.join(", "),
            explanation: "Protected sign-in tokens, settings, skills, and memories. Storage Saver never offers to remove these.".into(),
            path: None,
            safety: DevSafety::Keep,
            command: None,
            allocated_bytes: None,
            reclaimable: ReclaimableSize::NotApplicable,
            modified: None,
            evidence: Some(DevEvidence {
                state: Some("protected".into()),
                reasons: vec![
                    "Protected sign-in tokens, settings, skills, and memories.".into(),
                ],
                ..Default::default()
            }),
        });
    }

    items
}

fn detect_claude(
    env: &DevEnv,
    config: &DevScanConfig,
    old_cutoff: u64,
    detected_tools: &mut Vec<&'static str>,
    items: &mut Vec<DevItem>,
) {
    let default_dir = env.home.as_ref().map(|h| h.join(".claude"));
    let claude_dir = env
        .claude_config_dir
        .as_deref()
        .or(default_dir.as_deref())
        .filter(|p| is_real_dir(p));
    let versions_dir = env
        .xdg_data_home
        .as_ref()
        .map(|d| d.join("claude").join("versions"))
        .or_else(|| {
            env.home.as_ref().map(|h| {
                h.join(".local")
                    .join("share")
                    .join("claude")
                    .join("versions")
            })
        })
        .filter(|p| is_real_dir(p));
    let desktop_dir = claude_desktop_dir(env).filter(|p| is_real_dir(p));

    if claude_dir.is_none() && versions_dir.is_none() && desktop_dir.is_none() {
        return;
    }
    detected_tools.push("Claude");

    if let Some(claude_dir) = claude_dir {
        for (name, label, subtitle, explanation) in [
            (
                "cache",
                "Claude cache",
                "Cache",
                "Rebuilt automatically when needed.",
            ),
            (
                "debug",
                "Claude debug logs",
                "Logs",
                "Debug logs from Claude Code. New ones are written as needed.",
            ),
        ] {
            push_dir_item(
                items,
                claude_dir.join(name),
                DevItemKind::AiToolCache,
                DevSafety::Safe,
                label,
                subtitle,
                explanation,
                make_evidence("claude", "idle", vec![explanation.into()]),
            );
        }
        push_dir_item(
            items,
            claude_dir.join("paste-cache"),
            DevItemKind::AiToolHistory,
            DevSafety::Review,
            "Claude paste cache",
            "Saved history",
            "Text you pasted into Claude Code, which your prompt history refers to. It is not rebuilt.",
            make_evidence(
                "claude",
                "resumable",
                vec!["Referenced by Claude Code prompt history; not rebuilt.".into()],
            ),
        );

        let file_history_dir = claude_dir.join("file-history");
        let tmp_roots = claude_temp_roots(env);
        let mut linked_sessions: HashMap<String, (String, bool)> = HashMap::new();

        // Old per-project session transcripts and matching sibling directories (never memory or project dir).
        let projects_dir = claude_dir.join("projects");
        if is_real_dir(&projects_dir)
            && let Ok(projects) = fs::read_dir(&projects_dir)
        {
            for project in projects.flatten() {
                let proj_dir = project.path();
                if !is_real_dir(&proj_dir) {
                    continue;
                }
                let encoded_project = file_name_lossy(&proj_dir);
                let decoded_project = decode_dash_encoded_path(&encoded_project);
                let Ok(entries) = fs::read_dir(&proj_dir) else {
                    continue;
                };
                let mut old_stems = HashSet::new();
                let mut subdirs = Vec::new();
                let mut old_transcripts = Vec::new();

                for entry in entries.flatten() {
                    let path = entry.path();
                    let Ok(meta) = fs::symlink_metadata(&path) else {
                        continue;
                    };
                    let ft = meta.file_type();
                    if ft.is_symlink() {
                        continue;
                    }
                    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                        continue;
                    };
                    if is_claude_memory_name(name) {
                        continue;
                    }
                    if ft.is_file() {
                        if path
                            .extension()
                            .and_then(|ext| ext.to_str())
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"))
                            && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
                        {
                            let stem = stem.to_owned();
                            if let Some((ref proj_path, exists)) = decoded_project {
                                linked_sessions.insert(stem.clone(), (proj_path.clone(), exists));
                            }
                            if let Some(mtime) = modified_secs(&meta)
                                && mtime < old_cutoff
                            {
                                old_stems.insert(stem.clone());
                                old_transcripts.push((path, stem, mtime));
                            }
                        }
                    } else if ft.is_dir() {
                        let name = name.to_owned();
                        subdirs.push((path, name));
                    }
                }

                let age_reason = format!("Older than {} days", config.old_session_days);
                for (path, stem, mtime) in old_transcripts {
                    let has_file_history =
                        fs::symlink_metadata(file_history_dir.join(&stem)).is_ok();
                    let has_scratchpad = has_claude_scratchpad(&tmp_roots, &encoded_project, &stem);
                    let mut reasons = vec![age_reason.clone()];
                    let mut notes = Vec::new();
                    if let Some((ref proj_path, exists)) = decoded_project {
                        if exists {
                            reasons.push(format!("Project {proj_path} exists"));
                        } else {
                            reasons.push(format!("Project {proj_path} no longer exists"));
                            notes.push("Its project folder no longer exists.");
                        }
                    }
                    if has_file_history {
                        reasons.push("Linked file-history snapshot exists".into());
                        notes.push("Has a linked file-history snapshot.");
                    }
                    if has_scratchpad {
                        reasons.push("Matching temp scratchpad exists".into());
                        notes.push("Has a matching temp scratchpad.");
                    }
                    let state = match decoded_project {
                        Some((_, false)) => "orphaned",
                        _ if has_file_history || has_scratchpad => "resumable",
                        _ => "idle",
                    };
                    let mut explanation =
                        "Old session transcript. Review before removing if you may want to resume or search it."
                            .to_owned();
                    if !notes.is_empty() {
                        explanation.push(' ');
                        explanation.push_str(&notes.join(" "));
                    }
                    let subtitle = session_subtitle(
                        decoded_project.as_ref().map(|(p, e)| (p.as_str(), *e)),
                        config.old_session_days,
                    );
                    let evidence = DevEvidence {
                        owner: Some("claude".into()),
                        session_id: Some(stem.clone()),
                        project: decoded_project.as_ref().map(|(p, _)| p.clone()),
                        project_exists: decoded_project.as_ref().map(|(_, e)| *e),
                        state: Some(state.into()),
                        reasons,
                        ..Default::default()
                    };
                    push_guarded_item(
                        items,
                        path,
                        DevItemKind::AiToolHistory,
                        DevSafety::Review,
                        format!("Claude session: {stem}"),
                        subtitle,
                        &explanation,
                        Some(mtime),
                        Some(evidence),
                    );
                }
                for (path, name) in subdirs {
                    if old_stems.contains(&name)
                        && let Some(mtime) = newest_mtime(&path)
                        && mtime < old_cutoff
                    {
                        let mut reasons = vec![age_reason.clone()];
                        if let Some((ref proj_path, exists)) = decoded_project {
                            if exists {
                                reasons.push(format!("Project {proj_path} exists"));
                            } else {
                                reasons.push(format!("Project {proj_path} no longer exists"));
                            }
                        }
                        reasons.push("Sibling session data directory".into());
                        let evidence = DevEvidence {
                            owner: Some("claude".into()),
                            session_id: Some(name.clone()),
                            project: decoded_project.as_ref().map(|(p, _)| p.clone()),
                            project_exists: decoded_project.as_ref().map(|(_, e)| *e),
                            state: Some(
                                if decoded_project.as_ref().is_some_and(|(_, e)| !e) {
                                    "orphaned"
                                } else {
                                    "idle"
                                }
                                .into(),
                            ),
                            reasons,
                            ..Default::default()
                        };
                        push_guarded_item(
                            items,
                            path,
                            DevItemKind::AiToolHistory,
                            DevSafety::Review,
                            format!("Claude session data: {name}"),
                            session_subtitle(
                                decoded_project.as_ref().map(|(p, e)| (p.as_str(), *e)),
                                config.old_session_days,
                            ),
                            "Sibling data directory for an old Claude session transcript.",
                            Some(mtime),
                            Some(evidence),
                        );
                    }
                }
            }
        }

        push_claude_file_history(
            items,
            &file_history_dir,
            old_cutoff,
            config.old_session_days,
            &linked_sessions,
        );

        push_unknown_subdirs(items, claude_dir, "Claude", "claude", CLAUDE_KNOWN_NAMES);
    }

    if let Some(versions_dir) = versions_dir {
        push_old_versions(
            items,
            &versions_dir,
            "Claude Code",
            "claude",
            "Older Claude Code version; newest version is kept.",
        );
    }

    if let Some(desktop_dir) = desktop_dir {
        detect_claude_desktop_in(items, &desktop_dir);
    }
}

fn claude_desktop_dir(env: &DevEnv) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        env.home
            .as_ref()
            .map(|h| h.join("Library").join("Application Support").join("Claude"))
    }
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("APPDATA")
            .filter(|v| !v.is_empty())
            .map(|d| PathBuf::from(d).join("Claude"))
            .or_else(|| env.local_app_data.as_ref().map(|d| d.join("Claude")))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = env;
        None
    }
}

fn detect_claude_desktop_in(items: &mut Vec<DevItem>, desktop_dir: &Path) {
    for name in CLAUDE_DESKTOP_CACHES {
        let explanation = "Claude Desktop Electron cache. Rebuilt automatically when needed.";
        push_dir_item(
            items,
            desktop_dir.join(name),
            DevItemKind::AiToolCache,
            DevSafety::Safe,
            &format!("Claude Desktop {name}"),
            "Cache",
            explanation,
            make_evidence("claude", "idle", vec![explanation.into()]),
        );
    }

    push_old_versions(
        items,
        &desktop_dir.join("claude-code"),
        "Claude Desktop CLI",
        "claude",
        "Older Claude Code version; newest version is kept.",
    );
    push_old_versions(
        items,
        &desktop_dir.join("claude-code-vm"),
        "Claude Desktop VM",
        "claude",
        "Older Claude Desktop VM version; newest version is kept.",
    );

    let vm_bundle = desktop_dir.join("vm_bundles").join("claudevm.bundle");
    let vm_bundles_dir = desktop_dir.join("vm_bundles");
    let vm_target = if let Ok(meta) = fs::symlink_metadata(&vm_bundle) {
        (!meta.file_type().is_symlink()).then_some((vm_bundle, modified_secs(&meta)))
    } else if is_real_dir(&vm_bundles_dir)
        && fs::read_dir(&vm_bundles_dir).is_ok_and(|mut it| it.next().is_some())
    {
        let mtime = fs::symlink_metadata(&vm_bundles_dir)
            .ok()
            .and_then(|m| modified_secs(&m));
        Some((vm_bundles_dir, mtime))
    } else {
        None
    };

    if let Some((path, mtime)) = vm_target {
        let explanation = "Claude Desktop's VM disk bundle. Removing it reclaims space, but Claude Desktop will recreate or re-download it when needed.";
        push_guarded_item(
            items,
            path,
            DevItemKind::AiToolHistory,
            DevSafety::Review,
            "Claude Desktop VM bundle".into(),
            "VM disk image".into(),
            explanation,
            mtime,
            make_evidence(
                "claude",
                "idle",
                vec![
                    "Claude Desktop VM disk bundle; recreated or re-downloaded if removed.".into(),
                ],
            ),
        );
    }
}

fn push_claude_file_history(
    items: &mut Vec<DevItem>,
    dir: &Path,
    old_cutoff: u64,
    old_session_days: u64,
    linked_sessions: &HashMap<String, (String, bool)>,
) {
    if !is_real_dir(dir) {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let subtitle = format!("Older than {old_session_days} days");
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        let ft = meta.file_type();
        let mtime = if ft.is_file() {
            modified_secs(&meta)
        } else if ft.is_dir() {
            newest_mtime(&path)
        } else {
            None
        };
        let Some(mtime) = mtime.filter(|mtime| *mtime < old_cutoff) else {
            continue;
        };
        let name = file_name_lossy(&path);
        let linked = linked_sessions.get(&name);
        let mut reasons = vec![subtitle.clone()];
        let explanation = if let Some((proj, exists)) = linked {
            reasons.push(format!("Linked to Claude session {name}"));
            if *exists {
                reasons.push(format!("Project {proj} exists"));
            } else {
                reasons.push(format!("Project {proj} no longer exists"));
            }
            "Old file edit history snapshot linked to a Claude Code session."
        } else {
            reasons.push("No matching session transcript found".into());
            "Old file edit history snapshot from Claude Code."
        };
        let state = match linked {
            Some((_, false)) => "orphaned",
            Some((_, true)) => "resumable",
            None => "orphaned",
        };
        let evidence = DevEvidence {
            owner: Some("claude".into()),
            session_id: Some(name.clone()),
            project: linked.map(|(p, _)| p.clone()),
            project_exists: linked.map(|(_, e)| *e),
            state: Some(state.into()),
            reasons,
            ..Default::default()
        };
        push_guarded_item(
            items,
            path,
            DevItemKind::AiToolHistory,
            DevSafety::Review,
            format!("Claude file history: {name}"),
            subtitle.clone(),
            explanation,
            Some(mtime),
            Some(evidence),
        );
    }
}

fn push_old_versions(
    items: &mut Vec<DevItem>,
    dir: &Path,
    label_prefix: &str,
    owner: &str,
    explanation: &str,
) {
    if !is_real_dir(dir) {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut versions: Vec<(PathBuf, String, VersionKey, u64)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        let ft = meta.file_type();
        if ft.is_symlink() {
            continue;
        }
        let name = file_name_lossy(&path);
        if name.is_empty() || name.starts_with('.') {
            continue;
        }
        let Some(key) = parse_version_key(&name) else {
            continue;
        };
        let mtime = if ft.is_file() {
            modified_secs(&meta)
        } else if ft.is_dir() {
            newest_mtime(&path)
        } else {
            None
        };
        let Some(mtime) = mtime else {
            continue;
        };
        versions.push((path, name, key, mtime));
    }
    if versions.len() < 2 {
        return;
    }
    let max_mtime = versions.iter().map(|(_, _, _, m)| *m).max().unwrap_or(0);
    let max_ver = versions.iter().map(|(_, _, k, _)| k).max().cloned();
    let Some(max_ver) = max_ver else {
        return;
    };

    versions.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.1.cmp(&b.1)));
    for (path, name, key, mtime) in versions {
        // Keep both the newest-by-mtime and highest-by-version entries so we never remove the active version.
        if mtime >= max_mtime || key >= max_ver {
            continue;
        }
        push_guarded_item(
            items,
            path,
            DevItemKind::AiToolCache,
            DevSafety::Safe,
            format!("{label_prefix} {name}"),
            "Old version".into(),
            explanation,
            Some(mtime),
            make_evidence(
                owner,
                "superseded",
                vec![
                    "Older version; both newest modified and highest version number are kept."
                        .into(),
                ],
            ),
        );
    }
}

fn claude_temp_roots(env: &DevEnv) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(dir) = env.claude_tmp_dir.as_deref() {
        roots.push(dir.to_path_buf());
    }
    if let Some(uid) = env.uid {
        let leaf = format!("claude-{uid}");
        for base in [env.shared_tmp.as_deref(), env.temp_dir.as_deref()]
            .into_iter()
            .flatten()
        {
            let candidate = base.join(&leaf);
            if !roots.contains(&candidate) {
                roots.push(candidate);
            }
        }
    }
    roots
}

fn has_claude_scratchpad(tmp_roots: &[PathBuf], encoded_project: &str, session_id: &str) -> bool {
    tmp_roots
        .iter()
        .any(|root| fs::symlink_metadata(root.join(encoded_project).join(session_id)).is_ok())
}

fn detect_codex(
    env: &DevEnv,
    config: &DevScanConfig,
    old_cutoff: u64,
    detected_tools: &mut Vec<&'static str>,
    items: &mut Vec<DevItem>,
) {
    let default_dir = env.home.as_ref().map(|h| h.join(".codex"));
    let Some(codex_dir) = env.codex_home.as_deref().or(default_dir.as_deref()) else {
        return;
    };
    if !is_real_dir(codex_dir) {
        return;
    }
    detected_tools.push("Codex");

    for name in [".tmp", "tmp", "cache"] {
        let explanation = "Rebuilt automatically when needed.";
        push_dir_item(
            items,
            codex_dir.join(name),
            DevItemKind::AiToolCache,
            DevSafety::Safe,
            &format!("Codex {name}"),
            "Cache",
            explanation,
            make_evidence("codex", "idle", vec![explanation.into()]),
        );
    }

    push_codex_sessions(
        items,
        &codex_dir.join("sessions"),
        old_cutoff,
        config.old_session_days,
        "Codex session",
        "Old Codex session history. Review or manage sessions via the `codex` CLI before removing.",
    );
    push_codex_sessions(
        items,
        &codex_dir.join("archived_sessions"),
        old_cutoff,
        config.old_session_days,
        "Codex archived session",
        "Old archived Codex session history. Review or manage sessions via the `codex` CLI before removing.",
    );

    push_sqlite_files(items, codex_dir, "Codex", "codex");
    push_unknown_subdirs(items, codex_dir, "Codex", "codex", CODEX_KNOWN_NAMES);
}

fn push_codex_sessions(
    items: &mut Vec<DevItem>,
    dir: &Path,
    old_cutoff: u64,
    old_session_days: u64,
    title_prefix: &str,
    base_explanation: &str,
) {
    if !is_real_dir(dir) {
        return;
    }
    let age_reason = format!("Older than {old_session_days} days");
    let mut old = Vec::new();
    walk_history(dir, &mut |path, meta| {
        if meta.file_type().is_file()
            && let Some(mtime) = modified_secs(meta)
            && mtime < old_cutoff
        {
            old.push((path.to_path_buf(), mtime));
        }
    });
    old.sort();

    for (path, mtime) in old {
        let name = file_name_lossy(&path);
        let is_jsonl = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"));
        let (session_id, project) = if is_jsonl {
            read_codex_session_meta(&path).unwrap_or((None, None))
        } else {
            (None, None)
        };
        let project_exists = project.as_deref().map(|p| Path::new(p).exists());
        let mut reasons = vec![age_reason.clone()];
        let mut explanation = base_explanation.to_owned();
        if let Some(ref cwd) = project {
            if project_exists == Some(true) {
                reasons.push(format!("Project {cwd} exists"));
                explanation.push_str(&format!(" Project {cwd} exists."));
            } else {
                reasons.push(format!("Project {cwd} no longer exists"));
                explanation.push_str(&format!(" Project {cwd} no longer exists."));
            }
        }
        let subtitle = session_subtitle(project.as_deref().zip(project_exists), old_session_days);
        let state = if project_exists == Some(false) {
            "orphaned"
        } else {
            "resumable"
        };
        let evidence = DevEvidence {
            owner: Some("codex".into()),
            session_id,
            project,
            project_exists,
            state: Some(state.into()),
            reasons,
            ..Default::default()
        };
        push_guarded_item(
            items,
            path,
            DevItemKind::AiToolHistory,
            DevSafety::Review,
            format!("{title_prefix}: {name}"),
            subtitle,
            &explanation,
            Some(mtime),
            Some(evidence),
        );
    }
}

/// Safely inspect ONLY the first line of a Codex session `.jsonl` file (up to 16 KiB)
/// and extract only `payload.id` and `payload.cwd` when `type == "session_meta"`.
fn read_codex_session_meta(path: &Path) -> Option<(Option<String>, Option<String>)> {
    let file = File::open(path).ok()?;
    let mut reader = BufReader::new(file.take(CODEX_META_MAX_BYTES));
    let mut buf = Vec::new();
    let n = reader.read_until(b'\n', &mut buf).ok()?;
    if n == 0 || (n as u64 == CODEX_META_MAX_BYTES && !buf.ends_with(b"\n")) {
        return None;
    }
    let value: serde_json::Value = serde_json::from_slice(&buf).ok()?;
    if value.get("type").and_then(|v| v.as_str()) != Some("session_meta") {
        return None;
    }
    let payload = value.get("payload")?;
    let id = payload
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let cwd = payload
        .get("cwd")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Some((id, cwd))
}

fn detect_t3(
    env: &DevEnv,
    log_cutoff: u64,
    detected_tools: &mut Vec<&'static str>,
    items: &mut Vec<DevItem>,
) {
    let Some(home) = env.home.as_deref() else {
        return;
    };
    let t3_dir = home.join(".t3");
    if !is_real_dir(&t3_dir) {
        return;
    }
    detected_tools.push("T3 Code");

    push_dir_item(
        items,
        t3_dir.join("caches"),
        DevItemKind::AiToolCache,
        DevSafety::Safe,
        "T3 Code caches",
        "Cache",
        "Rebuilt automatically when needed.",
        make_evidence(
            "t3",
            "idle",
            vec!["Rebuilt automatically when needed.".into()],
        ),
    );

    // Per-folder scratch items under ~/.t3/scratch
    for (path, name, mtime) in real_subdirs(&t3_dir.join("scratch")) {
        let explanation = "T3 Code scratch folder. Review before removing in case it holds temporary work you still need.";
        push_guarded_item(
            items,
            path,
            DevItemKind::AiToolHistory,
            DevSafety::Review,
            format!("T3 Code scratch: {name}"),
            "Scratch folder".into(),
            explanation,
            mtime,
            make_evidence("t3", "idle", vec!["T3 Code scratch folder.".into()]),
        );
    }

    // Per-tool downloaded runtimes under ~/.t3/tools
    for (path, name, mtime) in real_subdirs(&t3_dir.join("tools")) {
        let explanation = "Downloaded T3 Code tool or runtime. It can be re-downloaded if needed.";
        push_guarded_item(
            items,
            path,
            DevItemKind::AiToolCache,
            DevSafety::Review,
            format!("T3 Code tool: {name}"),
            "Downloaded tool".into(),
            explanation,
            mtime,
            make_evidence(
                "t3",
                "idle",
                vec!["Downloaded T3 Code tool/runtime; can be re-downloaded if needed.".into()],
            ),
        );
    }

    let userdata = t3_dir.join("userdata");
    if !is_real_dir(&userdata) {
        return;
    }

    for (path, mtime) in rotated_logs(&userdata.join("logs"), log_cutoff) {
        let name = file_name_lossy(&path);
        push_guarded_item(
            items,
            path,
            DevItemKind::AiToolCache,
            DevSafety::Safe,
            format!("T3 Code log: {name}"),
            "Rotated log".into(),
            "Old rotated log file. The newest log is always kept.",
            Some(mtime),
            make_evidence(
                "t3",
                "idle",
                vec!["Old rotated log file; newest log is kept.".into()],
            ),
        );
    }

    for (name, label, explanation) in [
        (
            "attachments",
            "T3 Code attachments",
            "Saved message attachments. Review before removing.",
        ),
        (
            "browser-artifacts",
            "T3 Code browser artifacts",
            "Saved browser recordings and screenshots. Review before removing.",
        ),
        (
            "antigravity-tmp",
            "T3 Code Antigravity temp",
            "Temporary Antigravity workspace files. Review before removing.",
        ),
    ] {
        push_dir_item(
            items,
            userdata.join(name),
            DevItemKind::AiToolHistory,
            DevSafety::Review,
            label,
            "Saved artifacts",
            explanation,
            make_evidence("t3", "idle", vec![explanation.into()]),
        );
    }

    push_sqlite_files(items, &userdata, "T3 Code", "t3");
    push_unknown_subdirs(items, &userdata, "T3 Code", "t3", T3_USERDATA_KNOWN_NAMES);
}

fn detect_opencode(
    env: &DevEnv,
    log_cutoff: u64,
    detected_tools: &mut Vec<&'static str>,
    items: &mut Vec<DevItem>,
) {
    let cache_dir = env
        .xdg_cache_home
        .as_ref()
        .map(|d| d.join("opencode"))
        .or_else(|| env.home.as_ref().map(|h| h.join(".cache").join("opencode")));
    let data_dir = env
        .xdg_data_home
        .as_ref()
        .map(|d| d.join("opencode"))
        .or_else(|| {
            env.home
                .as_ref()
                .map(|h| h.join(".local").join("share").join("opencode"))
        });

    let has_cache = cache_dir.as_deref().is_some_and(is_real_dir);
    let has_data = data_dir.as_deref().is_some_and(is_real_dir);
    if !has_cache && !has_data {
        return;
    }
    detected_tools.push("OpenCode");

    if let Some(cache_dir) = cache_dir.filter(|p| is_real_dir(p)) {
        let explanation = "Rebuilt automatically when needed.";
        push_dir_item(
            items,
            cache_dir,
            DevItemKind::AiToolCache,
            DevSafety::Safe,
            "OpenCode cache",
            "Cache",
            explanation,
            make_evidence("opencode", "idle", vec![explanation.into()]),
        );
    }

    if let Some(data_dir) = data_dir.filter(|p| is_real_dir(p)) {
        for (path, mtime) in rotated_logs(&data_dir.join("log"), log_cutoff) {
            let name = file_name_lossy(&path);
            push_guarded_item(
                items,
                path,
                DevItemKind::AiToolCache,
                DevSafety::Safe,
                format!("OpenCode log: {name}"),
                "Rotated log".into(),
                "Old rotated log file. The newest log is always kept.",
                Some(mtime),
                make_evidence(
                    "opencode",
                    "idle",
                    vec!["Old rotated log file; newest log is kept.".into()],
                ),
            );
        }

        let db_path = data_dir.join("opencode.db");
        let snapshot_dir = data_dir.join("snapshot");
        if is_real_dir(&snapshot_dir) {
            let subdirs = real_subdirs(&snapshot_dir);
            if subdirs.is_empty() {
                let explanation = "Saved workspace snapshots. Review or clean up with `opencode session delete` before removing.";
                push_dir_item(
                    items,
                    snapshot_dir,
                    DevItemKind::AiToolHistory,
                    DevSafety::Review,
                    "OpenCode snapshots",
                    "Saved history",
                    explanation,
                    make_evidence("opencode", "idle", vec![explanation.into()]),
                );
            } else {
                let projects = load_opencode_projects(&db_path);
                for (path, project_id, mtime) in subdirs {
                    let worktree = projects.get(&project_id).cloned();
                    let project_exists = worktree.as_deref().map(|w| Path::new(w).exists());
                    let display_name = worktree
                        .as_deref()
                        .and_then(|w| Path::new(w).file_name())
                        .map(|n| n.to_string_lossy().into_owned())
                        .filter(|n| !n.is_empty())
                        .unwrap_or_else(|| project_id.clone());
                    let mut reasons = vec![format!("OpenCode project snapshot ({project_id})")];
                    let (subtitle, explanation, state) = if let Some(ref wt) = worktree {
                        if project_exists == Some(true) {
                            reasons.push(format!("Project {wt} exists"));
                            (
                                "Saved snapshot".to_owned(),
                                format!(
                                    "Saved OpenCode snapshot for project {wt}. Review or clean up with `opencode session delete` before removing."
                                ),
                                "idle",
                            )
                        } else {
                            reasons.push(format!("Project {wt} no longer exists"));
                            (
                                "Missing project".to_owned(),
                                format!(
                                    "Saved OpenCode snapshot for project {wt}, which no longer exists. Review or clean up with `opencode session delete` before removing."
                                ),
                                "orphaned",
                            )
                        }
                    } else {
                        (
                            "Saved snapshot".to_owned(),
                            format!(
                                "Saved OpenCode snapshot for project ID {project_id}. Review or clean up with `opencode session delete` before removing."
                            ),
                            "idle",
                        )
                    };
                    let evidence = DevEvidence {
                        owner: Some("opencode".into()),
                        project: worktree,
                        project_exists,
                        state: Some(state.into()),
                        reasons,
                        ..Default::default()
                    };
                    push_guarded_item(
                        items,
                        path,
                        DevItemKind::AiToolHistory,
                        DevSafety::Review,
                        format!("OpenCode snapshot: {display_name}"),
                        subtitle,
                        &explanation,
                        mtime,
                        Some(evidence),
                    );
                }
            }
        }

        let tool_output_explanation = "Saved tool output logs. Review or clean up with `opencode session delete` before removing.";
        push_dir_item(
            items,
            data_dir.join("tool-output"),
            DevItemKind::AiToolHistory,
            DevSafety::Review,
            "OpenCode tool output",
            "Saved history",
            tool_output_explanation,
            make_evidence("opencode", "idle", vec![tool_output_explanation.into()]),
        );

        if is_real_file(&db_path) {
            push_keep_path_item(
                items,
                db_path,
                "OpenCode database".into(),
                "Protected database".into(),
                "Tool database kept protected so state and history are not lost.".into(),
                make_evidence(
                    "opencode",
                    "protected",
                    vec!["Protected OpenCode database.".into()],
                ),
            );
        }

        push_unknown_subdirs(
            items,
            &data_dir,
            "OpenCode",
            "opencode",
            OPENCODE_DATA_KNOWN_NAMES,
        );
    }
}

/// Query OpenCode's `project` table read-only via `sqlite3` with a 1-second timeout.
/// Silently returns an empty map if `sqlite3` is unavailable or fails.
fn load_opencode_projects(db_path: &Path) -> HashMap<String, String> {
    if !is_real_file(db_path) {
        return HashMap::new();
    }
    let mut child = match Command::new("sqlite3")
        .args(["-readonly", "-json"])
        .arg(db_path)
        .arg("SELECT id, worktree FROM project;")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return HashMap::new(),
    };

    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return HashMap::new();
    };
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout
            .take(OPENCODE_SQLITE_MAX_BYTES as u64)
            .read_to_end(&mut buf);
        buf
    });

    let deadline = Instant::now() + OPENCODE_SQLITE_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };

    let output = reader.join().unwrap_or_default();
    if !status.is_some_and(|s| s.success()) || output.is_empty() {
        return HashMap::new();
    }
    let Ok(rows) = serde_json::from_slice::<Vec<serde_json::Value>>(&output) else {
        return HashMap::new();
    };
    let mut map = HashMap::new();
    for row in rows {
        if let (Some(id), Some(worktree)) = (
            row.get("id").and_then(|v| v.as_str()),
            row.get("worktree").and_then(|v| v.as_str()),
        ) && !id.is_empty()
            && !worktree.is_empty()
        {
            map.insert(id.to_owned(), worktree.to_owned());
        }
    }
    map
}

fn detect_pi(
    env: &DevEnv,
    config: &DevScanConfig,
    old_cutoff: u64,
    detected_tools: &mut Vec<&'static str>,
    items: &mut Vec<DevItem>,
) {
    let default_dir = env.home.as_ref().map(|h| h.join(".pi").join("agent"));
    let Some(pi_dir) = env.pi_dir.as_deref().or(default_dir.as_deref()) else {
        return;
    };
    if !is_real_dir(pi_dir) {
        return;
    }
    detected_tools.push("Pi");

    push_old_files(
        items,
        &pi_dir.join("sessions"),
        old_cutoff,
        config.old_session_days,
        "Pi session",
        "pi",
        "Old Pi session history. Review before removing.",
    );
    push_unknown_subdirs(items, pi_dir, "Pi", "pi", PI_KNOWN_NAMES);
}

fn detect_cursor(env: &DevEnv, detected_tools: &mut Vec<&'static str>, items: &mut Vec<DevItem>) {
    let Some(home) = env.home.as_deref() else {
        return;
    };
    let cursor_dir = home.join(".cursor");
    let app_support = cursor_desktop_dir(home);
    let has_cursor_dir = is_real_dir(&cursor_dir);
    let has_app_support = app_support.as_deref().is_some_and(is_real_dir);
    if !has_cursor_dir && !has_app_support {
        return;
    }
    detected_tools.push("Cursor");

    if has_cursor_dir {
        let chats_dir = cursor_dir.join("chats");
        if is_real_dir(&chats_dir) {
            let subdirs = real_subdirs(&chats_dir);
            if subdirs.is_empty() {
                let explanation = "Saved Cursor chat history. Review before removing.";
                push_dir_item(
                    items,
                    chats_dir,
                    DevItemKind::AiToolHistory,
                    DevSafety::Review,
                    "Cursor chats",
                    "Saved history",
                    explanation,
                    make_evidence("cursor", "resumable", vec![explanation.into()]),
                );
            } else {
                for (path, workspace, mtime) in subdirs {
                    let explanation =
                        "Saved Cursor chat history for this workspace. Review before removing.";
                    push_guarded_item(
                        items,
                        path,
                        DevItemKind::AiToolHistory,
                        DevSafety::Review,
                        format!("Cursor chats: {workspace}"),
                        "Saved history".into(),
                        explanation,
                        mtime,
                        make_evidence(
                            "cursor",
                            "resumable",
                            vec![format!("Cursor chat history for workspace {workspace}.")],
                        ),
                    );
                }
            }
        }

        for (path, encoded_name, mtime) in real_subdirs(&cursor_dir.join("projects")) {
            let decoded = decode_dash_encoded_path(&encoded_name);
            let has_sdk_store = fs::symlink_metadata(path.join("sdk-agent-store")).is_ok();
            let display_name = decoded
                .as_ref()
                .and_then(|(p, _)| Path::new(p).file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| encoded_name.clone());
            let mut reasons = Vec::new();
            let mut notes = Vec::new();
            if let Some((ref proj_path, exists)) = decoded {
                if exists {
                    reasons.push(format!("Project {proj_path} exists"));
                } else {
                    reasons.push(format!("Project {proj_path} no longer exists"));
                    notes.push("Its project folder no longer exists.");
                }
            }
            if has_sdk_store {
                reasons.push("Contains sdk-agent-store".into());
                notes.push("Contains sdk-agent-store.");
            }
            if reasons.is_empty() {
                reasons.push("Cursor project data.".into());
            }
            let subtitle = match decoded.as_ref().map(|(_, e)| *e) {
                Some(false) => "Missing project".to_owned(),
                _ => "Saved project data".to_owned(),
            };
            let mut explanation = "Saved Cursor project data. Review before removing.".to_owned();
            if !notes.is_empty() {
                explanation.push(' ');
                explanation.push_str(&notes.join(" "));
            }
            let evidence = DevEvidence {
                owner: Some("cursor".into()),
                project: decoded.as_ref().map(|(p, _)| p.clone()),
                project_exists: decoded.as_ref().map(|(_, e)| *e),
                state: Some(
                    if decoded.as_ref().is_some_and(|(_, e)| !e) {
                        "orphaned"
                    } else {
                        "idle"
                    }
                    .into(),
                ),
                reasons,
                ..Default::default()
            };
            push_guarded_item(
                items,
                path,
                DevItemKind::AiToolHistory,
                DevSafety::Review,
                format!("Cursor project: {display_name}"),
                subtitle,
                &explanation,
                mtime,
                Some(evidence),
            );
        }
    }

    if let Some(app_support) = app_support.filter(|p| is_real_dir(p)) {
        push_electron_caches(items, &app_support, "Cursor", "cursor", ELECTRON_IDE_CACHES);
    }
}

fn cursor_desktop_dir(home: &Path) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        Some(
            home.join("Library")
                .join("Application Support")
                .join("Cursor"),
        )
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = home;
        None
    }
}

fn antigravity_desktop_dir(home: &Path) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        Some(
            home.join("Library")
                .join("Application Support")
                .join("Antigravity"),
        )
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = home;
        None
    }
}

fn push_electron_caches(
    items: &mut Vec<DevItem>,
    app_support: &Path,
    label: &str,
    owner: &str,
    cache_names: &[&str],
) {
    for name in cache_names {
        let explanation = "Electron cache. Rebuilt automatically when needed.";
        push_dir_item(
            items,
            app_support.join(name),
            DevItemKind::AiToolCache,
            DevSafety::Safe,
            &format!("{label} {name}"),
            "Cache",
            explanation,
            make_evidence(owner, "idle", vec![explanation.into()]),
        );
    }
}

fn detect_gemini(env: &DevEnv, detected_tools: &mut Vec<&'static str>, items: &mut Vec<DevItem>) {
    let Some(home) = env.home.as_deref() else {
        return;
    };
    let gemini_dir = home.join(".gemini");
    let app_support = antigravity_desktop_dir(home);
    let has_gemini_dir = is_real_dir(&gemini_dir);
    let has_app_support = app_support.as_deref().is_some_and(is_real_dir);
    if !has_gemini_dir && !has_app_support {
        return;
    }
    detected_tools.push("Gemini / Antigravity");

    if has_gemini_dir {
        let tmp_explanation = "Gemini CLI keeps chat history, checkpoints and shell history here as well as temporary files. Removing it deletes them for good once the Trash is emptied.";
        push_dir_item(
            items,
            gemini_dir.join("tmp"),
            DevItemKind::AiToolHistory,
            DevSafety::Review,
            "Gemini CLI history and temp files",
            "Saved history",
            tmp_explanation,
            make_evidence(
                "antigravity",
                "resumable",
                vec!["Gemini CLI chat history, checkpoints, shell history, and temp files.".into()],
            ),
        );

        for (variant, label) in ANTIGRAVITY_VARIANTS {
            let variant_dir = gemini_dir.join(variant);
            if !is_real_dir(&variant_dir) {
                continue;
            }
            if *variant == "antigravity-backup" && !crate::scan::is_protected_path(&variant_dir) {
                let explanation = "Antigravity backup folder. Review before removing in case you need old state or conversations.";
                push_dir_item(
                    items,
                    variant_dir,
                    DevItemKind::AiToolHistory,
                    DevSafety::Review,
                    label,
                    "Backup",
                    explanation,
                    make_evidence("antigravity", "idle", vec![explanation.into()]),
                );
                continue;
            }
            push_antigravity_variant(items, &variant_dir, label);
        }
    }

    if let Some(app_support) = app_support.filter(|p| is_real_dir(p)) {
        push_electron_caches(
            items,
            &app_support,
            "Antigravity",
            "antigravity",
            ELECTRON_IDE_CACHES,
        );
    }
}

fn push_antigravity_variant(items: &mut Vec<DevItem>, variant_dir: &Path, label: &str) {
    let conv_dir = variant_dir.join("conversations");
    let brain_dir = variant_dir.join("brain");
    let conv_ids = collect_pb_stems(&conv_dir);
    let brain_ids = collect_subdir_names(&brain_dir);

    if is_real_dir(&conv_dir) {
        let conv_total = conv_ids.len();
        let conv_matched = conv_ids.iter().filter(|id| brain_ids.contains(*id)).count();
        let (subtitle, explanation, reasons) = if conv_total > 0 {
            let sub = format!("{conv_total} conversations ({conv_matched} with brain)");
            let exp = format!(
                "{conv_total} saved {label} conversation files ({conv_matched} linked to brain folders by ID). Review before removing."
            );
            (sub, exp.clone(), vec![exp])
        } else {
            let exp = format!("Saved {label} conversation history. Review before removing.");
            ("Saved history".to_owned(), exp.clone(), vec![exp])
        };
        push_dir_item(
            items,
            conv_dir,
            DevItemKind::AiToolHistory,
            DevSafety::Review,
            &format!("{label} conversations"),
            &subtitle,
            &explanation,
            Some(DevEvidence {
                owner: Some("antigravity".into()),
                state: Some("resumable".into()),
                original_file_count: conv_total,
                reasons,
                ..Default::default()
            }),
        );
    }

    if is_real_dir(&brain_dir) {
        let brain_total = brain_ids.len();
        let brain_matched = brain_ids.iter().filter(|id| conv_ids.contains(*id)).count();
        let brain_unmatched = brain_total.saturating_sub(brain_matched);
        let (subtitle, explanation, state) = if brain_total > 0 {
            let sub = if brain_unmatched > 0 {
                format!(
                    "{brain_total} folders ({brain_matched} linked, {brain_unmatched} orphaned)"
                )
            } else {
                format!("{brain_total} folders ({brain_matched} linked)")
            };
            let exp = format!(
                "{brain_total} brain folders ({brain_matched} linked to conversations by ID, {brain_unmatched} without a matching conversation). Review before removing."
            );
            let st = if brain_matched == 0 && brain_unmatched > 0 {
                "orphaned"
            } else if brain_unmatched > 0 {
                "mixed"
            } else {
                "resumable"
            };
            (sub, exp, st)
        } else {
            (
                "Saved artifacts".to_owned(),
                format!("Saved {label} brain artifacts. Review before removing."),
                "idle",
            )
        };
        push_dir_item(
            items,
            brain_dir,
            DevItemKind::AiToolHistory,
            DevSafety::Review,
            &format!("{label} brain"),
            &subtitle,
            &explanation,
            Some(DevEvidence {
                owner: Some("antigravity".into()),
                state: Some(state.into()),
                original_file_count: brain_total,
                reasons: vec![explanation.clone()],
                ..Default::default()
            }),
        );
    }

    for (name, suffix, subtitle, explanation) in [
        (
            "browser_recordings",
            "browser recordings",
            "Saved artifacts",
            format!("Saved {label} browser recordings. Review before removing."),
        ),
        (
            "implicit",
            "implicit",
            "Saved state",
            format!("Saved {label} implicit context data. Review before removing."),
        ),
        (
            "antigravity-browser-profile",
            "browser profile",
            "Browser profile",
            format!("Saved {label} browser profile data. Review before removing."),
        ),
    ] {
        push_dir_item(
            items,
            variant_dir.join(name),
            DevItemKind::AiToolHistory,
            DevSafety::Review,
            &format!("{label} {suffix}"),
            subtitle,
            &explanation,
            make_evidence("antigravity", "idle", vec![explanation.clone()]),
        );
    }
}

fn collect_pb_stems(dir: &Path) -> HashSet<String> {
    let mut stems = HashSet::new();
    if !is_real_dir(dir) {
        return stems;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return stems;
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
            .is_some_and(|ext| ext.eq_ignore_ascii_case("pb"))
            && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
        {
            stems.insert(stem.to_owned());
        }
    }
    stems
}

fn collect_subdir_names(dir: &Path) -> HashSet<String> {
    let mut names = HashSet::new();
    if !is_real_dir(dir) {
        return names;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return names;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
            continue;
        }
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            names.insert(name.to_owned());
        }
    }
    names
}

fn real_subdirs(dir: &Path) -> Vec<(PathBuf, String, Option<u64>)> {
    if !is_real_dir(dir) {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
            continue;
        }
        let name = file_name_lossy(&path);
        if name.is_empty() {
            continue;
        }
        out.push((path, name, modified_secs(&meta)));
    }
    out.sort_by(|a, b| a.1.cmp(&b.1));
    out
}

/// Decode a hyphen-encoded absolute path (like `-Users-alice-my-project` or `Users-alice-my-project`).
/// Prefers matching real directories on disk (handling hyphens inside folder names), and falls back
/// to a naive `/` replacement marked as non-existent.
fn decode_dash_encoded_path(encoded: &str) -> Option<(String, bool)> {
    let trimmed = encoded.trim_start_matches('-');
    if trimmed.is_empty() {
        return None;
    }
    let parts: Vec<&str> = trimmed.split('-').collect();
    #[cfg(unix)]
    {
        let mut steps = 0usize;
        if let Some(found) = match_encoded_path(Path::new("/"), &parts, 0, &mut steps) {
            return Some((found.to_string_lossy().into_owned(), true));
        }
    }
    let naive = format!("/{}", parts.join("/"));
    let exists = Path::new(&naive).exists();
    Some((naive, exists))
}

#[cfg(unix)]
fn match_encoded_path(
    current: &Path,
    parts: &[&str],
    idx: usize,
    steps: &mut usize,
) -> Option<PathBuf> {
    if idx == parts.len() {
        return current.exists().then(|| current.to_path_buf());
    }
    if *steps >= DECODE_MAX_STEPS {
        return None;
    }
    // Try longest hyphenated segment first so real hyphenated folder names win.
    for end in (idx..parts.len()).rev() {
        *steps += 1;
        if *steps > DECODE_MAX_STEPS {
            return None;
        }
        let segment = parts[idx..=end].join("-");
        if segment.is_empty() || segment == "." || segment == ".." {
            continue;
        }
        let next = current.join(&segment);
        if next.exists()
            && let Some(found) = match_encoded_path(&next, parts, end + 1, steps)
        {
            return Some(found);
        }
    }
    None
}

fn session_subtitle(project: Option<(&str, bool)>, old_session_days: u64) -> String {
    let age = format!("Older than {old_session_days} days");
    match project {
        Some((proj, exists)) => {
            let folder = Path::new(proj)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| proj.to_owned());
            if exists {
                format!("{folder} · {age}")
            } else {
                format!("{folder} · missing · {age}")
            }
        }
        None => age,
    }
}

fn rotated_logs(dir: &Path, log_cutoff: u64) -> Vec<(PathBuf, u64)> {
    if !is_real_dir(dir) {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    let mut newest: Option<u64> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            continue;
        }
        let Some(mtime) = modified_secs(&meta) else {
            continue;
        };
        newest = Some(newest.map_or(mtime, |n| n.max(mtime)));
        files.push((path, mtime));
    }
    let Some(newest) = newest else {
        return Vec::new();
    };
    files
        .into_iter()
        .filter(|(_, mtime)| *mtime < log_cutoff && *mtime < newest)
        .collect()
}

/// Offer old files one by one, however deeply they are filed, so a folder holding recent
/// sessions is never offered as a whole. Links are not followed.
fn push_old_files(
    items: &mut Vec<DevItem>,
    dir: &Path,
    old_cutoff: u64,
    old_session_days: u64,
    title_prefix: &str,
    owner: &str,
    explanation: &str,
) {
    if !is_real_dir(dir) {
        return;
    }
    let subtitle = format!("Older than {old_session_days} days");
    let mut old = Vec::new();
    // Files missed by an incomplete walk are simply not offered.
    walk_history(dir, &mut |path, meta| {
        if meta.file_type().is_file()
            && let Some(mtime) = modified_secs(meta)
            && mtime < old_cutoff
        {
            old.push((path.to_path_buf(), mtime));
        }
    });
    old.sort();
    for (path, mtime) in old {
        let name = file_name_lossy(&path);
        push_guarded_item(
            items,
            path,
            DevItemKind::AiToolHistory,
            DevSafety::Review,
            format!("{title_prefix}: {name}"),
            subtitle.clone(),
            explanation,
            Some(mtime),
            make_evidence(owner, "resumable", vec![subtitle.clone()]),
        );
    }
}

/// The newest time on `dir` or anything inside it. `None` when it could not all be checked.
fn newest_mtime(dir: &Path) -> Option<u64> {
    let mut newest = modified_secs(&fs::symlink_metadata(dir).ok()?)?;
    let mut unknown = false;
    let complete = walk_history(dir, &mut |_, meta| match modified_secs(meta) {
        Some(mtime) => newest = newest.max(mtime),
        None => unknown = true,
    });
    (complete && !unknown).then_some(newest)
}

/// Visit every file and folder below `dir` without following links, within fixed limits.
/// Returns whether everything was visited.
fn walk_history(dir: &Path, visit: &mut dyn FnMut(&Path, &Metadata)) -> bool {
    let mut complete = true;
    let mut seen = 0usize;
    let mut pending = vec![(dir.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = pending.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            complete = false;
            continue;
        };
        for entry in entries {
            seen += 1;
            if seen > HISTORY_MAX_ENTRIES {
                return false;
            }
            let Ok(entry) = entry else {
                complete = false;
                continue;
            };
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                complete = false;
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            visit(&path, &meta);
            if meta.file_type().is_dir() {
                if depth < HISTORY_MAX_DEPTH {
                    pending.push((path, depth + 1));
                } else {
                    complete = false;
                }
            }
        }
    }
    complete
}

fn push_sqlite_files(items: &mut Vec<DevItem>, dir: &Path, tool_label: &str, owner: &str) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            continue;
        }
        if !path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("sqlite"))
        {
            continue;
        }
        let name = file_name_lossy(&path);
        push_keep_path_item(
            items,
            path,
            format!("{tool_label}: {name}"),
            "Protected database".into(),
            "Tool database kept protected so state and history are not lost.".into(),
            make_evidence(
                owner,
                "protected",
                vec!["Tool database kept protected.".into()],
            ),
        );
    }
}

fn push_unknown_subdirs(
    items: &mut Vec<DevItem>,
    dir: &Path,
    tool_label: &str,
    owner: &str,
    known_names: &[&str],
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if known_names.contains(&name) {
            continue;
        }
        let title = format!("{tool_label}: {name}");
        push_keep_path_item(
            items,
            path,
            title,
            "Unrecognized folder".into(),
            "Unrecognized folder kept protected so unfamiliar tool data is never removed.".into(),
            make_evidence(
                owner,
                "protected",
                vec!["Unrecognized folder kept protected.".into()],
            ),
        );
    }
}

fn make_evidence(owner: &str, state: &str, reasons: Vec<String>) -> Option<DevEvidence> {
    Some(DevEvidence {
        owner: Some(owner.to_owned()),
        state: Some(state.to_owned()),
        reasons,
        ..Default::default()
    })
}

#[allow(clippy::too_many_arguments)]
fn push_dir_item(
    items: &mut Vec<DevItem>,
    path: PathBuf,
    kind: DevItemKind,
    safety: DevSafety,
    title: &str,
    subtitle: &str,
    explanation: &str,
    evidence: Option<DevEvidence>,
) {
    let Ok(meta) = fs::symlink_metadata(&path) else {
        return;
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return;
    }
    let modified = modified_secs(&meta);
    push_guarded_item(
        items,
        path,
        kind,
        safety,
        title.to_owned(),
        subtitle.to_owned(),
        explanation,
        modified,
        evidence,
    );
}

#[allow(clippy::too_many_arguments)]
fn push_guarded_item(
    items: &mut Vec<DevItem>,
    path: PathBuf,
    kind: DevItemKind,
    safety: DevSafety,
    title: String,
    subtitle: String,
    explanation: &str,
    modified: Option<u64>,
    evidence: Option<DevEvidence>,
) {
    if matches!(safety, DevSafety::Safe | DevSafety::Review)
        && crate::scan::is_protected_path(&path)
    {
        return;
    }
    let path_str = path.to_string_lossy().into_owned();
    items.push(DevItem {
        id: path_str.clone(),
        group: DevGroup::AiTools,
        kind,
        title,
        subtitle,
        explanation: explanation.to_owned(),
        path: Some(path_str),
        safety,
        command: None,
        allocated_bytes: None,
        reclaimable: ReclaimableSize::Measuring,
        modified,
        evidence,
    });
}

fn push_keep_path_item(
    items: &mut Vec<DevItem>,
    path: PathBuf,
    title: String,
    subtitle: String,
    explanation: String,
    evidence: Option<DevEvidence>,
) {
    let modified = fs::symlink_metadata(&path)
        .ok()
        .and_then(|m| modified_secs(&m));
    let path_str = path.to_string_lossy().into_owned();
    items.push(DevItem {
        id: path_str.clone(),
        group: DevGroup::AiTools,
        kind: DevItemKind::AiToolKeep,
        title,
        subtitle,
        explanation,
        path: Some(path_str),
        safety: DevSafety::Keep,
        command: None,
        allocated_bytes: None,
        reclaimable: ReclaimableSize::NotApplicable,
        modified,
        evidence,
    });
}

fn is_claude_memory_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("memory") || name.eq_ignore_ascii_case("MEMORY.md")
}

fn file_name_lossy(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.file_type().is_dir())
}

fn is_real_file(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.file_type().is_file())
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

    fn make_temp_root(label: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "storage-saver-ai-tools-test-{label}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn now_secs() -> u64 {
        std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    fn set_mtime(file: &Path, secs: u64) {
        fs::File::options()
            .write(true)
            .open(file)
            .unwrap()
            .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(secs))
            .unwrap();
    }

    fn item_for<'a>(items: &'a [DevItem], path: &Path) -> Option<&'a DevItem> {
        items
            .iter()
            .find(|i| i.path.as_deref().is_some_and(|p| Path::new(p) == path))
    }

    #[test]
    fn claude_rules_protect_memory_and_emit_summary() {
        let root = make_temp_root("claude");
        let claude = root.join(".claude");
        let proj = claude.join("projects").join("-Users-alice-demo");
        fs::create_dir_all(claude.join("cache")).unwrap();
        fs::create_dir_all(claude.join("debug")).unwrap();
        fs::create_dir_all(claude.join("paste-cache")).unwrap();
        fs::create_dir_all(claude.join("custom-plugin-data")).unwrap();
        fs::create_dir_all(claude.join("file-history")).unwrap();
        fs::create_dir_all(proj.join("memory")).unwrap();
        fs::create_dir_all(proj.join("old-sess")).unwrap();
        fs::write(proj.join("old-sess.jsonl"), b"{}").unwrap();
        fs::write(proj.join("MEMORY.md"), b"mem").unwrap();
        fs::write(claude.join("file-history").join("fh1"), b"snap").unwrap();

        let now = now_secs();
        let env = test_env(root.clone(), now + 40 * DAY_SECS);
        let items = detect_ai_tools(&env, &DevScanConfig::default());

        let has_path = |p: &Path| item_for(&items, p).is_some();

        assert!(has_path(&claude.join("cache")));
        assert!(has_path(&claude.join("debug")));
        assert!(has_path(&claude.join("paste-cache")));
        assert!(has_path(&proj.join("old-sess.jsonl")));
        assert!(has_path(&proj.join("old-sess")));
        assert!(has_path(&claude.join("file-history").join("fh1")));

        // Verify evidence is populated with owner.
        let sess = item_for(&items, &proj.join("old-sess.jsonl")).unwrap();
        let ev = sess.evidence.as_ref().unwrap();
        assert_eq!(ev.owner.as_deref(), Some("claude"));
        assert_eq!(ev.session_id.as_deref(), Some("old-sess"));
        assert_eq!(ev.project.as_deref(), Some("/Users/alice/demo"));
        assert_eq!(ev.project_exists, Some(false));

        // Never offer memory, MEMORY.md, or the project directory itself.
        assert!(!has_path(&proj.join("memory")));
        assert!(!has_path(&proj.join("MEMORY.md")));
        assert!(!has_path(&proj));

        let unknown = item_for(&items, &claude.join("custom-plugin-data")).unwrap();
        assert_eq!(unknown.safety, DevSafety::Keep);
        assert_eq!(unknown.reclaimable, ReclaimableSize::NotApplicable);

        let summary = items
            .iter()
            .find(|i| i.id == "ai-tools:protected-credentials")
            .unwrap();
        assert_eq!(summary.safety, DevSafety::Keep);
        assert_eq!(summary.subtitle, "Claude");
        assert_eq!(summary.path, None);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn claude_links_file_history_and_scratchpad_and_old_versions() {
        let root = make_temp_root("claude-desktop");
        let claude = root.join(".claude");
        let tmp_root = root.join("claude-tmp");
        let encoded_proj = "-Users-alice-missing-repo";
        let proj = claude.join("projects").join(encoded_proj);
        fs::create_dir_all(&proj).unwrap();
        fs::create_dir_all(claude.join("file-history").join("sess-123")).unwrap();
        fs::create_dir_all(tmp_root.join(encoded_proj).join("sess-123")).unwrap();
        fs::write(proj.join("sess-123.jsonl"), b"{}").unwrap();

        let versions_dir = root.join(".local/share/claude/versions");
        fs::create_dir_all(&versions_dir).unwrap();
        let v_old = versions_dir.join("1.0.2");
        let v_mid = versions_dir.join("1.0.10");
        let v_new = versions_dir.join("2.0.0");
        fs::write(&v_old, b"old").unwrap();
        fs::write(&v_mid, b"mid").unwrap();
        fs::write(&v_new, b"new").unwrap();
        let now = now_secs();
        set_mtime(&v_old, now - 30 * DAY_SECS);
        set_mtime(&v_mid, now - 10 * DAY_SECS);
        set_mtime(&v_new, now - DAY_SECS);

        // If an older version has the newest mtime, keep both newest mtime and highest version.
        let desktop_cc = root.join("Library/Application Support/Claude/claude-code");
        fs::create_dir_all(&desktop_cc).unwrap();
        let cc_1 = desktop_cc.join("1.0.0");
        let cc_2 = desktop_cc.join("1.5.0");
        let cc_3 = desktop_cc.join("2.0.0");
        fs::write(&cc_1, b"1").unwrap();
        fs::write(&cc_2, b"2").unwrap();
        fs::write(&cc_3, b"3").unwrap();
        set_mtime(&cc_1, now - 30 * DAY_SECS);
        set_mtime(&cc_2, now - DAY_SECS);
        set_mtime(&cc_3, now - 5 * DAY_SECS);

        let desktop = root.join("Library/Application Support/Claude");
        for cache in CLAUDE_DESKTOP_CACHES {
            fs::create_dir_all(desktop.join(cache)).unwrap();
        }
        let vm_bundle = desktop.join("vm_bundles/claudevm.bundle");
        fs::create_dir_all(&vm_bundle).unwrap();
        fs::create_dir_all(desktop.join("Local Storage")).unwrap();
        fs::write(desktop.join("config.json"), b"{}").unwrap();
        fs::write(desktop.join("claude_desktop_config.json"), b"{}").unwrap();

        let mut env = test_env(root.clone(), now + 40 * DAY_SECS);
        env.claude_tmp_dir = Some(tmp_root);
        let items = detect_ai_tools(&env, &DevScanConfig::default());

        let sess = item_for(&items, &proj.join("sess-123.jsonl")).unwrap();
        assert!(sess.explanation.contains("file-history"));
        assert!(sess.explanation.contains("scratchpad"));
        let ev = sess.evidence.as_ref().unwrap();
        assert!(ev.reasons.iter().any(|r| r.contains("file-history")));
        assert!(ev.reasons.iter().any(|r| r.contains("scratchpad")));

        // CLI versions: keep 2.0.0, emit 1.0.2 and 1.0.10 as Safe.
        assert_eq!(item_for(&items, &v_old).unwrap().safety, DevSafety::Safe);
        assert_eq!(item_for(&items, &v_mid).unwrap().safety, DevSafety::Safe);
        assert!(item_for(&items, &v_new).is_none());

        #[cfg(target_os = "macos")]
        {
            for cache in CLAUDE_DESKTOP_CACHES {
                let item = item_for(&items, &desktop.join(cache)).unwrap();
                assert_eq!(item.safety, DevSafety::Safe);
                assert_eq!(item.kind, DevItemKind::AiToolCache);
                assert_eq!(
                    item.evidence.as_ref().unwrap().owner.as_deref(),
                    Some("claude")
                );
            }
            // Desktop claude-code: 1.0.0 offered, both 1.5.0 (newest mtime) and 2.0.0 (highest ver) kept.
            assert_eq!(item_for(&items, &cc_1).unwrap().safety, DevSafety::Safe);
            assert!(item_for(&items, &cc_2).is_none());
            assert!(item_for(&items, &cc_3).is_none());

            // VM bundle must be Review, never Safe.
            let vm = item_for(&items, &vm_bundle).unwrap();
            assert_eq!(vm.safety, DevSafety::Review);
            assert_eq!(vm.kind, DevItemKind::AiToolHistory);

            // Sensitive Desktop files must be protected by scan/trash.rs.
            assert!(crate::scan::trash::holds_credentials_under(
                &desktop.join("config.json"),
                Some(&root),
                &[],
            ));
            assert!(crate::scan::trash::holds_credentials_under(
                &desktop.join("claude_desktop_config.json"),
                Some(&root),
                &[],
            ));
            assert!(crate::scan::trash::holds_credentials_under(
                &desktop.join("Local Storage"),
                Some(&root),
                &[],
            ));
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn codex_reads_only_first_line_session_meta_cwd() {
        let root = make_temp_root("codex-meta");
        let existing_proj = root.join("my-existing-repo");
        fs::create_dir_all(&existing_proj).unwrap();
        let missing_proj = root.join("deleted-repo");

        let sessions = root.join(".codex/sessions/2026/01/01");
        fs::create_dir_all(&sessions).unwrap();
        let f_exists = sessions.join("exists.jsonl");
        let f_missing = sessions.join("missing.jsonl");

        let line1_exists = serde_json::json!({
            "type": "session_meta",
            "payload": { "id": "codex-1", "cwd": existing_proj.to_string_lossy() }
        });
        let secret_line2 = r#"{"type":"user_message","text":"SECRET_PROMPT_DO_NOT_READ"}"#;
        fs::write(&f_exists, format!("{line1_exists}\n{secret_line2}\n")).unwrap();

        let line1_missing = serde_json::json!({
            "type": "session_meta",
            "payload": { "id": "codex-2", "cwd": missing_proj.to_string_lossy() }
        });
        fs::write(&f_missing, format!("{line1_missing}\n{secret_line2}\n")).unwrap();

        let today = now_secs() + 40 * DAY_SECS;
        let items = detect_ai_tools(&test_env(root.clone(), today), &DevScanConfig::default());

        let item_exists = item_for(&items, &f_exists).unwrap();
        assert_eq!(item_exists.safety, DevSafety::Review);
        assert!(item_exists.explanation.contains("codex"));
        assert!(
            !item_exists
                .explanation
                .contains("SECRET_PROMPT_DO_NOT_READ")
        );
        let ev1 = item_exists.evidence.as_ref().unwrap();
        assert_eq!(ev1.owner.as_deref(), Some("codex"));
        assert_eq!(ev1.session_id.as_deref(), Some("codex-1"));
        assert_eq!(
            ev1.project.as_deref(),
            Some(existing_proj.to_string_lossy().as_ref())
        );
        assert_eq!(ev1.project_exists, Some(true));
        assert_eq!(ev1.state.as_deref(), Some("resumable"));
        assert!(!format!("{ev1:?}").contains("SECRET_PROMPT_DO_NOT_READ"));

        let item_missing = item_for(&items, &f_missing).unwrap();
        assert!(item_missing.explanation.contains("no longer exists"));
        assert!(item_missing.subtitle.contains("missing"));
        let ev2 = item_missing.evidence.as_ref().unwrap();
        assert_eq!(ev2.session_id.as_deref(), Some("codex-2"));
        assert_eq!(ev2.project_exists, Some(false));
        assert_eq!(ev2.state.as_deref(), Some("orphaned"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rotated_logs_never_offer_newest_file() {
        let root = make_temp_root("logs");
        let logs = root.join(".t3").join("userdata").join("logs");
        fs::create_dir_all(&logs).unwrap();
        let old_log = logs.join("old.log");
        let new_log = logs.join("current.log");
        fs::write(&old_log, b"old").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1100));
        fs::write(&new_log, b"new").unwrap();

        let now = now_secs();
        let old_mtime = modified_secs(&fs::symlink_metadata(&old_log).unwrap()).unwrap();
        let new_mtime = modified_secs(&fs::symlink_metadata(&new_log).unwrap()).unwrap();
        assert!(old_mtime < new_mtime);

        let env = test_env(root.clone(), now + 2 * DAY_SECS);
        let items = detect_ai_tools(&env, &DevScanConfig::default());

        assert!(item_for(&items, &old_log).is_some());
        assert!(item_for(&items, &new_log).is_none());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn codex_sqlite_keeps_db_and_skips_wal_shm_duplicates() {
        let root = make_temp_root("codex");
        let codex = root.join(".codex");
        fs::create_dir_all(codex.join("cache")).unwrap();
        fs::create_dir_all(codex.join("mystery")).unwrap();
        fs::write(codex.join("state.sqlite"), b"db").unwrap();
        fs::write(codex.join("state.sqlite-wal"), b"wal").unwrap();
        fs::write(codex.join("state.sqlite-shm"), b"shm").unwrap();

        let env = test_env(root.clone(), now_secs());
        let items = detect_ai_tools(&env, &DevScanConfig::default());

        assert!(
            items
                .iter()
                .any(|i| i.title == "Codex: state.sqlite" && i.safety == DevSafety::Keep)
        );
        assert!(!items.iter().any(|i| i.title.contains("state.sqlite-wal")));
        assert!(!items.iter().any(|i| i.title.contains("state.sqlite-shm")));
        assert!(
            items
                .iter()
                .any(|i| i.title == "Codex: mystery" && i.safety == DevSafety::Keep)
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn opencode_pi_cursor_and_gemini_detection() {
        let root = make_temp_root("multi");
        let xdg_cache = root.join("xdg-cache");
        let xdg_data = root.join("xdg-data");
        fs::create_dir_all(xdg_cache.join("opencode")).unwrap();
        fs::create_dir_all(xdg_data.join("opencode/snapshot")).unwrap();
        fs::create_dir_all(xdg_data.join("opencode/tool-output")).unwrap();
        fs::create_dir_all(xdg_data.join("opencode/weird")).unwrap();
        fs::write(xdg_data.join("opencode/opencode.db"), b"db").unwrap();

        let pi_sessions = root.join(".pi").join("agent").join("sessions");
        fs::create_dir_all(pi_sessions.join("proj")).unwrap();
        fs::write(pi_sessions.join("proj").join("s1.jsonl"), b"{}").unwrap();
        fs::create_dir_all(root.join(".pi/agent/extra")).unwrap();
        fs::create_dir_all(root.join(".cursor/chats")).unwrap();
        fs::create_dir_all(root.join(".gemini/tmp")).unwrap();
        fs::create_dir_all(root.join(".gemini/antigravity-ide/conversations")).unwrap();
        fs::create_dir_all(root.join(".gemini/antigravity-ide/browser_recordings")).unwrap();

        let now = now_secs();
        let mut env = test_env(root.clone(), now + 45 * DAY_SECS);
        env.xdg_cache_home = Some(xdg_cache);
        env.xdg_data_home = Some(xdg_data);

        let items = detect_ai_tools(&env, &DevScanConfig::default());

        assert!(
            items
                .iter()
                .any(|i| i.title == "OpenCode cache" && i.safety == DevSafety::Safe)
        );
        assert!(
            items
                .iter()
                .any(|i| i.title == "OpenCode snapshots" && i.safety == DevSafety::Review)
        );
        assert!(
            items
                .iter()
                .any(|i| i.title == "OpenCode tool output" && i.safety == DevSafety::Review)
        );
        assert!(
            items
                .iter()
                .any(|i| i.title == "OpenCode database" && i.safety == DevSafety::Keep)
        );
        assert!(
            items
                .iter()
                .any(|i| i.title == "OpenCode: weird" && i.safety == DevSafety::Keep)
        );
        assert!(
            items
                .iter()
                .any(|i| i.title == "Pi session: s1.jsonl" && i.safety == DevSafety::Review)
        );
        assert!(
            items
                .iter()
                .any(|i| i.title == "Pi: extra" && i.safety == DevSafety::Keep)
        );
        assert!(
            items
                .iter()
                .any(|i| i.title == "Cursor chats" && i.safety == DevSafety::Review)
        );
        assert!(
            items
                .iter()
                .any(|i| i.title == "Gemini CLI history and temp files"
                    && i.kind == DevItemKind::AiToolHistory
                    && i.safety == DevSafety::Review)
        );
        assert!(
            items
                .iter()
                .any(|i| i.title == "Antigravity conversations" && i.safety == DevSafety::Review)
        );
        assert!(
            items
                .iter()
                .any(|i| i.title == "Antigravity browser recordings"
                    && i.safety == DevSafety::Review)
        );

        let summary = items
            .iter()
            .find(|i| i.id == "ai-tools:protected-credentials")
            .unwrap();
        assert_eq!(
            summary.subtitle,
            "OpenCode, Pi, Cursor, Gemini / Antigravity"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn antigravity_variants_brain_matching_and_app_support_caches() {
        let root = make_temp_root("antigravity-variants");
        let gemini = root.join(".gemini");
        for variant in [
            "antigravity",
            "antigravity-ide",
            "antigravity-cli",
            "antigravity-acp",
        ] {
            let dir = gemini.join(variant);
            fs::create_dir_all(dir.join("conversations")).unwrap();
            fs::create_dir_all(dir.join("brain/id-linked")).unwrap();
            fs::create_dir_all(dir.join("brain/id-orphan")).unwrap();
            fs::write(dir.join("conversations/id-linked.pb"), b"pb").unwrap();
            fs::create_dir_all(dir.join("implicit")).unwrap();
            fs::create_dir_all(dir.join("antigravity-browser-profile")).unwrap();
        }
        fs::create_dir_all(gemini.join("antigravity-backup")).unwrap();

        let app_support = root.join("Library/Application Support/Antigravity");
        for cache in ELECTRON_IDE_CACHES {
            fs::create_dir_all(app_support.join(cache)).unwrap();
        }

        let items = detect_ai_tools(
            &test_env(root.clone(), now_secs()),
            &DevScanConfig::default(),
        );

        for variant in [
            "antigravity",
            "antigravity-ide",
            "antigravity-cli",
            "antigravity-acp",
        ] {
            let dir = gemini.join(variant);
            let brain = item_for(&items, &dir.join("brain")).unwrap();
            assert_eq!(brain.safety, DevSafety::Review);
            assert!(brain.explanation.contains("2 brain folders"));
            assert!(brain.explanation.contains("1 linked"));
            assert!(
                brain
                    .explanation
                    .contains("1 without a matching conversation")
            );
            let ev = brain.evidence.as_ref().unwrap();
            assert_eq!(ev.owner.as_deref(), Some("antigravity"));
            assert_eq!(ev.original_file_count, 2);

            let conv = item_for(&items, &dir.join("conversations")).unwrap();
            assert_eq!(conv.safety, DevSafety::Review);
            assert!(item_for(&items, &dir.join("implicit")).is_some());
            assert!(item_for(&items, &dir.join("antigravity-browser-profile")).is_some());
        }
        assert_eq!(
            item_for(&items, &gemini.join("antigravity-backup"))
                .unwrap()
                .safety,
            DevSafety::Review
        );

        #[cfg(target_os = "macos")]
        {
            for cache in ELECTRON_IDE_CACHES {
                let item = item_for(&items, &app_support.join(cache)).unwrap();
                assert_eq!(item.safety, DevSafety::Safe);
                assert_eq!(item.kind, DevItemKind::AiToolCache);
            }
            assert!(crate::scan::trash::holds_credentials_under(
                &app_support.join("User/globalStorage"),
                Some(&root),
                &[],
            ));
            assert!(crate::scan::trash::holds_credentials_under(
                &app_support.join("User/settings.json"),
                Some(&root),
                &[],
            ));
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn opencode_per_project_snapshots_and_cursor_and_t3_folders() {
        let root = make_temp_root("opencode-cursor-t3");
        let xdg_data = root.join("xdg-data");
        let snap_root = xdg_data.join("opencode/snapshot");
        fs::create_dir_all(snap_root.join("proj-abc")).unwrap();
        fs::create_dir_all(snap_root.join("proj-xyz")).unwrap();

        let cursor_proj = root.join(".cursor/projects/-Users-alice-old-app");
        fs::create_dir_all(cursor_proj.join("sdk-agent-store")).unwrap();
        fs::create_dir_all(root.join(".cursor/chats/ws-1")).unwrap();
        let cursor_app = root.join("Library/Application Support/Cursor");
        for cache in ELECTRON_IDE_CACHES {
            fs::create_dir_all(cursor_app.join(cache)).unwrap();
        }

        fs::create_dir_all(root.join(".t3/scratch/exp-1")).unwrap();
        fs::create_dir_all(root.join(".t3/tools/chrome-headless-shell")).unwrap();

        let mut env = test_env(root.clone(), now_secs());
        env.xdg_data_home = Some(xdg_data);
        let items = detect_ai_tools(&env, &DevScanConfig::default());

        let s1 = item_for(&items, &snap_root.join("proj-abc")).unwrap();
        assert_eq!(s1.safety, DevSafety::Review);
        assert!(s1.explanation.contains("opencode session delete"));
        assert_eq!(
            s1.evidence.as_ref().unwrap().owner.as_deref(),
            Some("opencode")
        );
        assert!(item_for(&items, &snap_root.join("proj-xyz")).is_some());
        assert!(item_for(&items, &snap_root).is_none());

        let cp = item_for(&items, &cursor_proj).unwrap();
        assert_eq!(cp.safety, DevSafety::Review);
        assert!(cp.explanation.contains("sdk-agent-store"));
        let cp_ev = cp.evidence.as_ref().unwrap();
        assert_eq!(cp_ev.owner.as_deref(), Some("cursor"));
        assert_eq!(cp_ev.project.as_deref(), Some("/Users/alice/old/app"));
        assert_eq!(cp_ev.project_exists, Some(false));

        assert!(item_for(&items, &root.join(".cursor/chats/ws-1")).is_some());

        #[cfg(target_os = "macos")]
        {
            for cache in ELECTRON_IDE_CACHES {
                let item = item_for(&items, &cursor_app.join(cache)).unwrap();
                assert_eq!(item.safety, DevSafety::Safe);
            }
            assert!(crate::scan::trash::holds_credentials_under(
                &cursor_app.join("User/globalStorage"),
                Some(&root),
                &[],
            ));
        }

        let t3_scratch = item_for(&items, &root.join(".t3/scratch/exp-1")).unwrap();
        assert_eq!(t3_scratch.safety, DevSafety::Review);
        assert_eq!(t3_scratch.kind, DevItemKind::AiToolHistory);
        assert_eq!(
            t3_scratch.evidence.as_ref().unwrap().owner.as_deref(),
            Some("t3")
        );

        let t3_tool = item_for(&items, &root.join(".t3/tools/chrome-headless-shell")).unwrap();
        assert_eq!(t3_tool.safety, DevSafety::Review);
        assert_eq!(t3_tool.kind, DevItemKind::AiToolCache);
        assert_eq!(
            t3_tool.evidence.as_ref().unwrap().owner.as_deref(),
            Some("t3")
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn session_history_is_offered_file_by_file() {
        let root = make_temp_root("sessions-by-file");
        let codex = root.join(".codex");
        let day = codex.join("sessions").join("2026").join("01").join("02");
        let archived = codex.join("archived_sessions");
        let pi = root.join(".pi").join("agent").join("sessions").join("proj");
        for dir in [&day, &archived, &pi] {
            fs::create_dir_all(dir).unwrap();
        }
        let now = now_secs();
        // "Today" is 40 days on, so files written now are old.
        let today = now + 40 * DAY_SECS;
        for dir in [&day, &archived, &pi] {
            fs::write(dir.join("old.jsonl"), b"{}").unwrap();
            fs::write(dir.join("new.jsonl"), b"{}").unwrap();
            set_mtime(&dir.join("new.jsonl"), today);
        }

        let items = detect_ai_tools(&test_env(root.clone(), today), &DevScanConfig::default());

        for dir in [&day, &archived, &pi] {
            let old = item_for(&items, &dir.join("old.jsonl")).unwrap();
            assert_eq!(old.safety, DevSafety::Review);
            assert!(old.modified.unwrap() < today - 30 * DAY_SECS);
            assert!(item_for(&items, &dir.join("new.jsonl")).is_none());
            assert!(item_for(&items, dir).is_none());
        }
        assert!(item_for(&items, &codex.join("sessions").join("2026")).is_none());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn claude_history_folders_are_aged_by_their_newest_file() {
        let root = make_temp_root("newest-nested");
        let claude = root.join(".claude");
        let history = claude.join("file-history");
        let project = claude.join("projects").join("-Users-alice-demo");
        for dir in [
            history.join("idle").join("deep"),
            history.join("busy").join("deep"),
            project.join("idle"),
            project.join("busy"),
        ] {
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("snap"), b"x").unwrap();
        }
        fs::write(project.join("idle.jsonl"), b"{}").unwrap();
        fs::write(project.join("busy.jsonl"), b"{}").unwrap();
        let today = now_secs() + 40 * DAY_SECS;
        set_mtime(&history.join("busy").join("deep").join("snap"), today);
        set_mtime(&project.join("busy").join("snap"), today);
        set_mtime(&history.join("idle").join("deep").join("snap"), 1_000);

        let items = detect_ai_tools(&test_env(root.clone(), today), &DevScanConfig::default());

        let idle = item_for(&items, &history.join("idle")).unwrap();
        // The folders themselves are newer than the backdated file.
        assert!(idle.modified.unwrap() > 1_000);
        assert!(item_for(&items, &project.join("idle")).is_some());
        assert!(item_for(&items, &history.join("busy")).is_none());
        assert!(item_for(&items, &project.join("busy")).is_none());
        // The transcript itself has not been written to.
        assert!(item_for(&items, &project.join("busy.jsonl")).is_some());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_folder_too_deep_to_check_has_no_known_age() {
        let root = make_temp_root("too-deep");
        let mut deep = root.join("a");
        fs::create_dir_all(&deep).unwrap();
        assert!(newest_mtime(&root).is_some());
        for _ in 0..=HISTORY_MAX_DEPTH {
            deep = deep.join("d");
        }
        fs::create_dir_all(&deep).unwrap();
        assert_eq!(newest_mtime(&root), None);
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn history_walk_does_not_follow_links() {
        let root = make_temp_root("history-links");
        let outside = make_temp_root("history-links-outside");
        fs::write(outside.join("elsewhere.jsonl"), b"{}").unwrap();
        let sessions = root.join(".codex").join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        std::os::unix::fs::symlink(&outside, sessions.join("link")).unwrap();

        let env = test_env(root.clone(), now_secs() + 40 * DAY_SECS);
        let items = detect_ai_tools(&env, &DevScanConfig::default());
        assert!(!items.iter().any(|i| i.title.contains("elsewhere")));

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn pasted_content_is_not_called_safe() {
        let root = make_temp_root("paste");
        let paste = root.join(".claude").join("paste-cache");
        fs::create_dir_all(&paste).unwrap();
        let items = detect_ai_tools(
            &test_env(root.clone(), now_secs()),
            &DevScanConfig::default(),
        );
        assert_eq!(item_for(&items, &paste).unwrap().safety, DevSafety::Review);
        let _ = fs::remove_dir_all(&root);
    }
}
