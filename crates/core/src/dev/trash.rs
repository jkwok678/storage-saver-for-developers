//! Pre-trash validation and liveness checks for developer cleanup items.

use std::collections::HashSet;
use std::fs::{self, Metadata};
use std::path::{Component, Path};
use std::time::UNIX_EPOCH;

use super::caches::holds_deno_storage;
use super::projects::{artifact_proof_holds, evaluate_artifact_path};
use super::temp::{
    canonical_key, claude_temp_roots, inspect_tree, is_rebuildable_dir, is_safe_temp_cache,
    is_session_uuid,
};
use super::types::{DevEnv, DevItem, DevItemKind, DevSafety, DevTrashOutcome, DevTrashRequest};
use super::{jetbrains, local_models, toolchains};
use crate::scan::TrashOutcome;

pub(crate) const CLAUDE_IN_USE_SECS: u64 = 3_600;
const CLAUDE_RECENT_SECS: u64 = 86_400;
const TEMP_RECENT_SECS: u64 = 600;
const PID_REUSE_TOLERANCE_SECS: u64 = 60;
const IDE_IN_USE: &str = "This JetBrains IDE appears to be running.";
const AVD_IN_USE: &str = "This Android Virtual Device appears to be running (lockfile present).";

/// Guard any Trash operation (including AI Advisor cards) against active or recently active
/// Claude Code sessions and their transcripts.
pub(crate) fn check_path_not_in_use(target: &Path, resolved: &Path) -> Result<(), String> {
    check_path_not_in_use_with(target, resolved, &DevEnv::current())
}

pub(crate) fn check_path_not_in_use_with(
    target: &Path,
    resolved: &Path,
    env: &DevEnv,
) -> Result<(), String> {
    let default_claude_dir = env.home.as_ref().map(|h| h.join(".claude"));
    let claude_config_dir = env
        .claude_config_dir
        .as_deref()
        .or(default_claude_dir.as_deref());
    let active_sessions = active_claude_sessions(claude_config_dir);

    let mut targets = vec![canonical_key(target)];
    let resolved_key = canonical_key(resolved);
    if resolved_key != targets[0] {
        targets.push(resolved_key);
    }

    // Check Claude temp roots, project temp folders, and session folders (including children).
    for root in claude_temp_roots(env) {
        let root_key = canonical_key(&root);
        for tkey in &targets {
            if root_key.starts_with(tkey) {
                if dir_has_in_use_claude_session(&root, &active_sessions, env) {
                    return Err(
                        "Refusing to move a folder containing an active or recently used Claude session."
                            .into(),
                    );
                }
            } else if let Ok(rel) = tkey.strip_prefix(&root_key) {
                let components: Vec<_> = rel.components().map(|c| c.as_os_str()).collect();
                match components.as_slice() {
                    [project] => {
                        let project_dir = root.join(project);
                        if project_has_in_use_claude_session(&project_dir, &active_sessions, env) {
                            return Err(
                                "Refusing to move a folder containing an active or recently used Claude session."
                                    .into(),
                            );
                        }
                    }
                    [project, session, ..] => {
                        if let Some(session_id) = session.to_str()
                            && is_session_uuid(session_id)
                        {
                            let session_dir = root.join(project).join(session);
                            if session_is_in_use(&session_dir, session_id, &active_sessions, env) {
                                return Err(
                                    "This Claude session is currently active or changed recently."
                                        .into(),
                                );
                            }
                        }
                    }
                    [] => {}
                }
            }
        }
    }

    // Check active Claude transcripts under `<claude_config_dir>/projects/<proj>/<uuid>.jsonl`.
    if !active_sessions.is_empty()
        && let Some(config_dir) = claude_config_dir
    {
        let projects_dir = config_dir.join("projects");
        if projects_dir.exists() {
            let projects_key = canonical_key(&projects_dir);
            for tkey in &targets {
                if projects_key.starts_with(tkey) {
                    if projects_dir_has_active_transcript(&projects_dir, &active_sessions) {
                        return Err(
                            "Refusing to move a folder containing an active Claude session transcript."
                                .into(),
                        );
                    }
                } else if let Ok(rel) = tkey.strip_prefix(&projects_key) {
                    let components: Vec<_> = rel.components().map(|c| c.as_os_str()).collect();
                    match components.as_slice() {
                        [project] => {
                            let proj_dir = projects_dir.join(project);
                            if project_dir_has_active_transcript(&proj_dir, &active_sessions) {
                                return Err(
                                    "Refusing to move a folder containing an active Claude session transcript."
                                        .into(),
                                );
                            }
                        }
                        [_, entry, ..] => {
                            let name = entry.to_string_lossy();
                            let session_id = if components.len() == 2 {
                                Path::new(entry)
                                    .extension()
                                    .and_then(|e| e.to_str())
                                    .filter(|e| e.eq_ignore_ascii_case("jsonl"))
                                    .and_then(|_| Path::new(entry).file_stem())
                                    .and_then(|s| s.to_str())
                                    .unwrap_or(name.as_ref())
                            } else {
                                name.as_ref()
                            };
                            if active_sessions.contains(session_id) {
                                return Err(
                                    "Refusing to move the transcript of an active Claude session."
                                        .into(),
                                );
                            }
                        }
                        [] => {}
                    }
                }
            }
        }
    }

    if toolchains::avd_in_use(target) || toolchains::avd_in_use(resolved) {
        return Err(AVD_IN_USE.into());
    }
    if jetbrains::in_use(resolved, env) {
        return Err(IDE_IN_USE.into());
    }

    Ok(())
}

fn dir_has_in_use_claude_session(
    root: &Path,
    active_sessions: &HashSet<String>,
    env: &DevEnv,
) -> bool {
    let Ok(projects) = fs::read_dir(root) else {
        return false;
    };
    for entry in projects.flatten() {
        let project_dir = entry.path();
        if fs::symlink_metadata(&project_dir)
            .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_dir())
            && project_has_in_use_claude_session(&project_dir, active_sessions, env)
        {
            return true;
        }
    }
    false
}

fn project_has_in_use_claude_session(
    project_dir: &Path,
    active_sessions: &HashSet<String>,
    env: &DevEnv,
) -> bool {
    let Ok(sessions) = fs::read_dir(project_dir) else {
        return false;
    };
    for entry in sessions.flatten() {
        let session_dir = entry.path();
        let Some(session_id) = session_dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !is_session_uuid(session_id) {
            continue;
        }
        if !fs::symlink_metadata(&session_dir)
            .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_dir())
        {
            continue;
        }
        if session_is_in_use(&session_dir, session_id, active_sessions, env) {
            return true;
        }
    }
    false
}

fn session_is_in_use(
    session_dir: &Path,
    session_id: &str,
    active_sessions: &HashSet<String>,
    env: &DevEnv,
) -> bool {
    if active_sessions.contains(session_id) {
        return true;
    }
    if fs::symlink_metadata(session_dir).is_err() {
        return false;
    }
    let inspection = inspect_tree(session_dir, true, &|| false);
    inspection
        .newest_mtime
        .is_none_or(|mtime| env.now_secs.saturating_sub(mtime) < CLAUDE_IN_USE_SECS)
}

fn projects_dir_has_active_transcript(
    projects_dir: &Path,
    active_sessions: &HashSet<String>,
) -> bool {
    let Ok(entries) = fs::read_dir(projects_dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let proj = entry.path();
        if fs::symlink_metadata(&proj)
            .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_dir())
            && project_dir_has_active_transcript(&proj, active_sessions)
        {
            return true;
        }
    }
    false
}

fn project_dir_has_active_transcript(proj_dir: &Path, active_sessions: &HashSet<String>) -> bool {
    let Ok(entries) = fs::read_dir(proj_dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("jsonl"))
            && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
            && active_sessions.contains(stem)
        {
            return true;
        }
    }
    false
}

fn is_claude_rebuildable_artifact(path: &Path, env: &DevEnv) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if !is_rebuildable_dir(name, path) {
        return false;
    }
    let key = canonical_key(path);
    claude_temp_roots(env).iter().any(|root| {
        let root_key = canonical_key(root);
        let Ok(rel) = key.strip_prefix(&root_key) else {
            return false;
        };
        let mut comps = rel.components();
        let Some(_proj) = comps.next() else {
            return false;
        };
        let Some(sess) = comps.next().and_then(|c| c.as_os_str().to_str()) else {
            return false;
        };
        is_session_uuid(sess) && comps.next().is_some()
    })
}

/// Revalidate each requested item right before moving it to the Trash, continuing past errors.
pub fn trash_dev_items(requests: &[DevTrashRequest]) -> Vec<DevTrashOutcome> {
    let outcomes = trash_dev_items_with(
        requests,
        &DevEnv::current(),
        &super::discovered_item,
        |path| crate::scan::move_to_trash(&path.to_string_lossy()),
    );
    super::prune_trashed_from_snapshot(&outcomes);
    outcomes
}

/// `discovered` looks up, by id, what the scan found.
pub(crate) fn trash_dev_items_with(
    requests: &[DevTrashRequest],
    env: &DevEnv,
    discovered: &dyn Fn(&str) -> Option<DevItem>,
    mut move_fn: impl FnMut(&Path) -> Result<TrashOutcome, String>,
) -> Vec<DevTrashOutcome> {
    requests
        .iter()
        .map(|request| DevTrashOutcome {
            id: request.id.clone(),
            path: request.path.clone(),
            result: validate_and_move(request, env, discovered, &mut move_fn),
        })
        .collect()
}

fn validate_and_move(
    request: &DevTrashRequest,
    env: &DevEnv,
    discovered: &dyn Fn(&str) -> Option<DevItem>,
    move_fn: &mut impl FnMut(&Path) -> Result<TrashOutcome, String>,
) -> Result<TrashOutcome, String> {
    let path = Path::new(&request.path);
    if !path.is_absolute() {
        return Err("Path must be absolute.".into());
    }
    if path.components().any(|c| c == Component::ParentDir) {
        return Err("Path must not contain `..`.".into());
    }
    let meta = fs::symlink_metadata(path).map_err(|err| err.to_string())?;
    if meta.file_type().is_symlink() {
        return Err("Refusing to trash a symbolic link from Developer cleanup.".into());
    }
    if crate::scan::is_protected_path(path) {
        return Err("Refusing to move protected path.".into());
    }
    if let Ok(resolved) = dunce::canonicalize(path)
        && crate::scan::is_protected_path(&resolved)
    {
        return Err("Refusing to move protected path.".into());
    }
    if matches!(
        request.kind,
        DevItemKind::AiToolKeep | DevItemKind::GitWorktree
    ) {
        return Err("Storage Saver never moves this kind of item.".into());
    }
    let item = discovered(&request.id)
        .filter(|item| {
            item.safety.selectable()
                && item.kind == request.kind
                && item.path.as_deref() == Some(request.path.as_str())
        })
        .ok_or("This item is not a selectable result of the last scan. Scan again.")?;

    check_still_safe(&item, path, &meta, env)?;
    move_fn(path)
}

/// Re-run the safety check for the item's kind against what is on disk now.
fn check_still_safe(
    item: &DevItem,
    path: &Path,
    meta: &Metadata,
    env: &DevEnv,
) -> Result<(), String> {
    let age_under = |mtime: Option<u64>, window: u64| {
        mtime.is_none_or(|mtime| env.now_secs.saturating_sub(mtime) < window)
    };
    let newest_mtime = || {
        if meta.file_type().is_dir() {
            inspect_tree(path, false, &|| false).newest_mtime
        } else {
            modified_secs(meta)
        }
    };

    match &item.kind {
        DevItemKind::ClaudeTempSession { session_id } => {
            const IN_USE: &str = "This Claude session is currently active or changed recently.";
            let default_claude_dir = env.home.as_ref().map(|h| h.join(".claude"));
            let claude_config_dir = env
                .claude_config_dir
                .as_deref()
                .or(default_claude_dir.as_deref());
            if active_claude_sessions(claude_config_dir).contains(session_id) {
                return Err(IN_USE.into());
            }
            let inspection = inspect_tree(path, true, &|| false);
            if age_under(inspection.newest_mtime, CLAUDE_IN_USE_SECS) {
                return Err(IN_USE.into());
            }
            if item.safety == DevSafety::Safe && !inspection.is_plain_scratch() {
                return Err(
                    "This session now holds Git data or original files, or cannot be fully inspected. Scan again."
                        .into(),
                );
            }
        }
        DevItemKind::TempEntry => {
            if age_under(newest_mtime(), TEMP_RECENT_SECS) {
                return Err("This temporary item changed just now and may still be in use.".into());
            }
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if item.safety == DevSafety::Safe && !is_safe_temp_cache(path, name) {
                return Err("This folder no longer looks like a cache. Scan again.".into());
            }
        }
        DevItemKind::ProjectArtifact => {
            if !is_claude_rebuildable_artifact(path, env) {
                if !artifact_proof_holds(path) {
                    return Err(
                        "The project files that identified this as build output are gone.".into(),
                    );
                }
                if let Some(eval) = evaluate_artifact_path(path, env) {
                    if eval.in_use {
                        return Err(
                            "This folder changed just now and may still be installing.".into()
                        );
                    }
                    if item.safety == DevSafety::Safe && eval.safety != DevSafety::Safe {
                        return Err(
                            "This folder may no longer be safe to remove. Scan again.".into()
                        );
                    }
                }
            }
            let resolved = dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
            check_path_not_in_use_with(path, &resolved, env)?;
        }
        DevItemKind::AiToolHistory => {
            let newest = newest_mtime();
            // A folder's scan-time date is its own, so only a file can be compared with it.
            let changed_since_scan = meta.file_type().is_file()
                && item
                    .modified
                    .is_some_and(|seen| newest.is_some_and(|now| now > seen));
            if changed_since_scan || age_under(newest, CLAUDE_RECENT_SECS) {
                return Err("This history changed recently and may still be in use.".into());
            }
        }
        DevItemKind::PackageCache => {
            if toolchains::derived_data_in_use(path, env) {
                return Err(
                    "This Xcode DerivedData folder changed recently and may still be in use."
                        .into(),
                );
            }
            if toolchains::avd_in_use(path) {
                return Err(AVD_IN_USE.into());
            }
            if jetbrains::in_use(path, env) {
                return Err(IDE_IN_USE.into());
            }
            if local_models::is_downloading(path, env.now_secs) {
                return Err("This download changed recently and may not be finished.".into());
            }
            if item.safety == DevSafety::Safe && holds_deno_storage(path) {
                return Err("This cache now holds Deno databases. Scan again.".into());
            }
        }
        DevItemKind::AiToolCache => {}
        DevItemKind::AiToolKeep | DevItemKind::GitWorktree => {
            return Err("Storage Saver never moves this kind of item.".into());
        }
    }
    Ok(())
}

fn modified_secs(meta: &Metadata) -> Option<u64> {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
}

/// Session IDs currently recorded as active under `<claude_config_dir>/sessions/*.json`.
///
/// On Unix, entries whose `pid` is no longer alive (`ESRCH`) are skipped as stale.
pub(crate) fn active_claude_sessions(claude_config_dir: Option<&Path>) -> HashSet<String> {
    let mut active = HashSet::new();
    let Some(dir) = claude_config_dir else {
        return active;
    };
    let sessions_dir = dir.join("sessions");
    let Ok(entries) = fs::read_dir(sessions_dir) else {
        return active;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if !path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        {
            continue;
        }
        let stem = path.file_stem().and_then(|s| s.to_str()).map(str::to_owned);
        let Ok(contents) = fs::read_to_string(&path) else {
            continue;
        };
        let session_id = match serde_json::from_str::<serde_json::Value>(&contents) {
            Ok(serde_json::Value::Object(map)) => {
                if let Some(pid) = map.get("pid").and_then(|v| {
                    v.as_i64()
                        .or_else(|| v.as_u64().and_then(|u| i64::try_from(u).ok()))
                }) {
                    if !pid_is_alive(pid) {
                        continue;
                    }
                    if let Some(started_at_secs) = parse_started_at_secs(
                        map.get("startedAt").or_else(|| map.get("started_at")),
                    ) && let Some(proc_start_secs) = process_start_secs(pid)
                        && is_pid_reused(proc_start_secs, started_at_secs)
                    {
                        continue;
                    }
                }
                map.get("sessionId")
                    .or_else(|| map.get("session_id"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .or(stem)
            }
            _ => stem,
        };
        if let Some(id) = session_id
            && !id.is_empty()
        {
            active.insert(id);
        }
    }
    active
}

#[cfg(unix)]
pub(super) fn pid_is_alive(pid: i64) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    // SAFETY: `kill(pid, 0)` performs only an existence/permission check for a positive PID.
    unsafe {
        libc::kill(pid, 0) == 0
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
}

#[cfg(not(unix))]
pub(super) fn pid_is_alive(_pid: i64) -> bool {
    true
}

fn parse_started_at_secs(value: Option<&serde_json::Value>) -> Option<u64> {
    let raw = match value? {
        serde_json::Value::Number(n) => n.as_u64().or_else(|| {
            let f = n.as_f64()?;
            (f.is_finite() && f >= 0.0).then_some(f as u64)
        })?,
        _ => return None,
    };
    if raw == 0 {
        return None;
    }
    Some(if raw >= 100_000_000_000 {
        raw / 1_000
    } else {
        raw
    })
}

fn is_pid_reused(proc_start_secs: u64, started_at_secs: u64) -> bool {
    proc_start_secs > started_at_secs.saturating_add(PID_REUSE_TOLERANCE_SECS)
}

#[cfg(target_os = "macos")]
fn process_start_secs(pid: i64) -> Option<u64> {
    let pid = i32::try_from(pid).ok()?;
    if pid <= 0 {
        return None;
    }
    // SAFETY: `proc_bsdinfo` is a plain C struct; zero-initializing before `proc_pidinfo` is valid.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: `info` points to writable stack storage of exact length `size`.
    let ret = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    };
    if ret != size {
        return None;
    }
    Some(info.pbi_start_tvsec)
}

#[cfg(not(target_os = "macos"))]
fn process_start_secs(_pid: i64) -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dev::{DevGroup, ReclaimableSize};
    use std::path::PathBuf;

    fn test_env(claude_config_dir: Option<PathBuf>, now_secs: u64) -> DevEnv {
        DevEnv {
            home: None,
            temp_dir: None,
            shared_tmp: None,
            claude_config_dir,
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

    fn fake_ok(path: &Path) -> Result<TrashOutcome, String> {
        Ok(TrashOutcome {
            original_path: path.to_string_lossy().into_owned(),
            trash_path: "/trash/item".into(),
            freed_bytes: 42,
            put_back: true,
        })
    }

    /// A registry that vouches for every request, so later checks are what get exercised.
    fn found(requests: &[DevTrashRequest]) -> impl Fn(&str) -> Option<DevItem> {
        let requests = requests.to_vec();
        move |id| {
            let request = requests.iter().find(|r| r.id == id)?;
            Some(DevItem {
                id: request.id.clone(),
                group: DevGroup::TempFiles,
                kind: request.kind.clone(),
                title: String::new(),
                subtitle: String::new(),
                explanation: String::new(),
                path: Some(request.path.clone()),
                safety: DevSafety::Review,
                command: None,
                allocated_bytes: None,
                reclaimable: ReclaimableSize::Measuring,
                modified: None,
                evidence: None,
            })
        }
    }

    #[test]
    fn refuses_relative_parent_missing_and_symlink() {
        let dir =
            std::env::temp_dir().join(format!("storage-saver-trash-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let real = dir.join("node_modules");
        fs::create_dir_all(&real).unwrap();
        fs::write(dir.join("package.json"), "{}").unwrap();

        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut reqs = vec![
            DevTrashRequest {
                id: "rel".into(),
                path: "relative/path".into(),
                kind: DevItemKind::ProjectArtifact,
            },
            DevTrashRequest {
                id: "dotdot".into(),
                path: dir
                    .join("node_modules")
                    .join("..")
                    .join("node_modules")
                    .to_string_lossy()
                    .into_owned(),
                kind: DevItemKind::ProjectArtifact,
            },
            DevTrashRequest {
                id: "missing".into(),
                path: dir.join("missing").to_string_lossy().into_owned(),
                kind: DevItemKind::ProjectArtifact,
            },
            DevTrashRequest {
                id: "ok".into(),
                path: real.to_string_lossy().into_owned(),
                kind: DevItemKind::ProjectArtifact,
            },
        ];

        #[cfg(unix)]
        {
            let link = dir.join("sym");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            reqs.insert(
                3,
                DevTrashRequest {
                    id: "sym".into(),
                    path: link.to_string_lossy().into_owned(),
                    kind: DevItemKind::ProjectArtifact,
                },
            );
        }

        let outcomes =
            trash_dev_items_with(&reqs, &test_env(None, u64::MAX), &found(&reqs), fake_ok);
        for outcome in &outcomes {
            if outcome.id == "ok" {
                assert!(outcome.result.is_ok(), "expected ok item to succeed");
            } else {
                assert!(
                    outcome.result.is_err(),
                    "expected {} to fail, got {:?}",
                    outcome.id,
                    outcome.result
                );
            }
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn checks_project_folders_again_before_moving_them() {
        let root =
            std::env::temp_dir().join(format!("storage-saver-trash-again-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let modules = root.join("node_modules");
        let dist = root.join("dist");
        let pods = root.join("Pods");
        for dir in [&modules, &dist, &pods] {
            fs::create_dir_all(dir).unwrap();
        }
        for file in [
            "package.json",
            "package-lock.json",
            "Podfile",
            "Podfile.lock",
        ] {
            fs::write(root.join(file), "").unwrap();
        }
        let reqs: Vec<_> = [&modules, &dist, &pods]
            .into_iter()
            .map(|path| DevTrashRequest {
                id: path.to_string_lossy().into_owned(),
                path: path.to_string_lossy().into_owned(),
                kind: DevItemKind::ProjectArtifact,
            })
            .collect();
        let now = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let found = found(&reqs);
        let found_safe = |id: &str| {
            found(id).map(|item| DevItem {
                safety: DevSafety::Safe,
                ..item
            })
        };
        let results = |now| {
            trash_dev_items_with(&reqs, &test_env(None, now), &found_safe, fake_ok)
                .into_iter()
                .map(|outcome| outcome.result.map(|_| ()))
                .collect::<Vec<_>>()
        };

        let during_install = results(now);
        for index in [0, 2] {
            let error = during_install[index].as_ref().unwrap_err();
            assert!(error.contains("still be installing"), "{error}");
        }
        // Later, the lockfile still vouches for node_modules. Git ignores neither of the others,
        // so they are not the safe items the scan found.
        let later = results(now + 3600);
        assert!(later[0].is_ok(), "{later:?}");
        for index in [1, 2] {
            let error = later[index].as_ref().unwrap_err();
            assert!(error.contains("Scan again"), "{error}");
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn refuses_recent_temp_and_active_or_recent_claude_session() {
        let dir =
            std::env::temp_dir().join(format!("storage-saver-trash-live-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let config = dir.join("claude");
        let sessions = config.join("sessions");
        let session_dir = dir.join("sess-active");
        let temp_file = dir.join("recent.tmp");
        fs::create_dir_all(&sessions).unwrap();
        fs::create_dir_all(&session_dir).unwrap();
        fs::write(&temp_file, b"hello").unwrap();

        let now = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();

        // Active session with our own PID.
        let pid = std::process::id();
        fs::write(
            sessions.join("s1.json"),
            format!(r#"{{"sessionId":"sess-active","pid":{pid}}}"#),
        )
        .unwrap();

        // Stale session with dead PID (very high).
        #[cfg(unix)]
        fs::write(
            sessions.join("s2.json"),
            r#"{"sessionId":"sess-dead","pid":99999999}"#,
        )
        .unwrap();

        let active = active_claude_sessions(Some(&config));
        assert!(active.contains("sess-active"));
        #[cfg(unix)]
        assert!(!active.contains("sess-dead"));

        let reqs = vec![
            DevTrashRequest {
                id: "active-session".into(),
                path: session_dir.to_string_lossy().into_owned(),
                kind: DevItemKind::ClaudeTempSession {
                    session_id: "sess-active".into(),
                },
            },
            DevTrashRequest {
                id: "recent-temp".into(),
                path: temp_file.to_string_lossy().into_owned(),
                kind: DevItemKind::TempEntry,
            },
        ];

        let outcomes =
            trash_dev_items_with(&reqs, &test_env(Some(config), now), &found(&reqs), fake_ok);
        assert!(outcomes[0].result.is_err());
        assert!(outcomes[1].result.is_err());

        // Far-future clock lets the old non-active temp item pass.
        let stale_reqs = vec![DevTrashRequest {
            id: "stale-temp".into(),
            path: temp_file.to_string_lossy().into_owned(),
            kind: DevItemKind::TempEntry,
        }];
        let stale_outcomes = trash_dev_items_with(
            &stale_reqs,
            &test_env(None, now + 3600),
            &found(&stale_reqs),
            fake_ok,
        );
        assert!(stale_outcomes[0].result.is_ok());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn detects_reused_pid_from_started_at() {
        // Process started before or near session startedAt: same process.
        assert!(!is_pid_reused(1_000, 1_005));
        assert!(!is_pid_reused(1_000, 1_000));
        assert!(!is_pid_reused(1_060, 1_000));
        // Process started well after session startedAt: PID was reused.
        assert!(is_pid_reused(1_061, 1_000));
        assert!(is_pid_reused(5_000, 1_000));

        // Parses both epoch milliseconds and epoch seconds.
        assert_eq!(
            parse_started_at_secs(Some(&serde_json::json!(1_700_000_000_000u64))),
            Some(1_700_000_000)
        );
        assert_eq!(
            parse_started_at_secs(Some(&serde_json::json!(1_700_000_000u64))),
            Some(1_700_000_000)
        );
        assert_eq!(parse_started_at_secs(Some(&serde_json::json!(0))), None);
        assert_eq!(parse_started_at_secs(None), None);
    }

    #[test]
    fn check_path_not_in_use_blocks_active_session_child_parent_and_transcript() {
        let dir =
            std::env::temp_dir().join(format!("storage-saver-trash-guard-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let config = dir.join("claude");
        let sessions = config.join("sessions");
        let claude_tmp = dir.join("claude-tmp");
        let project_encoded = "-Users-alice-projects-demo";
        let active_uuid = "11111111-1111-1111-1111-11111111111a";
        let stale_uuid = "22222222-2222-2222-2222-22222222222b";
        let active_dir = claude_tmp.join(project_encoded).join(active_uuid);
        let active_child = active_dir.join("scratchpad").join("notes.md");
        let stale_dir = claude_tmp.join(project_encoded).join(stale_uuid);
        let transcript = config
            .join("projects")
            .join(project_encoded)
            .join(format!("{active_uuid}.jsonl"));
        let stale_transcript = config
            .join("projects")
            .join(project_encoded)
            .join(format!("{stale_uuid}.jsonl"));

        fs::create_dir_all(&sessions).unwrap();
        fs::create_dir_all(active_child.parent().unwrap()).unwrap();
        fs::create_dir_all(&stale_dir).unwrap();
        fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        fs::write(&active_child, b"hi").unwrap();
        fs::write(stale_dir.join("old.txt"), b"old").unwrap();
        fs::write(&transcript, b"{}").unwrap();
        fs::write(&stale_transcript, b"{}").unwrap();
        fs::write(
            sessions.join("active.json"),
            format!(
                r#"{{"sessionId":"{active_uuid}","pid":{}}}"#,
                std::process::id()
            ),
        )
        .unwrap();

        let now = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut env = test_env(Some(config), now + 5 * 86_400);
        env.claude_tmp_dir = Some(claude_tmp.clone());

        // Active session itself, a file inside it, its project folder, the claude root, and an ancestor.
        for blocked in [
            active_dir.as_path(),
            active_child.as_path(),
            claude_tmp.join(project_encoded).as_path(),
            claude_tmp.as_path(),
            dir.as_path(),
            transcript.as_path(),
            transcript.parent().unwrap(),
        ] {
            let resolved = dunce::canonicalize(blocked).unwrap_or_else(|_| blocked.to_path_buf());
            assert!(
                check_path_not_in_use_with(blocked, &resolved, &env).is_err(),
                "expected guard to block {}",
                blocked.display()
            );
        }

        // Old inactive session and its transcript are allowed.
        for allowed in [stale_dir.as_path(), stale_transcript.as_path()] {
            let resolved = dunce::canonicalize(allowed).unwrap_or_else(|_| allowed.to_path_buf());
            assert!(
                check_path_not_in_use_with(allowed, &resolved, &env).is_ok(),
                "expected guard to allow {}",
                allowed.display()
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn active_claude_sessions_skips_reused_pid() {
        let dir =
            std::env::temp_dir().join(format!("storage-saver-trash-reused-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let sessions = dir.join("sessions");
        fs::create_dir_all(&sessions).unwrap();

        let pid = std::process::id();
        let old_started_at_ms = 1_000_000_000_000u64; // year 2001, long before current process started
        fs::write(
            sessions.join("reused.json"),
            format!(r#"{{"sessionId":"sess-reused","pid":{pid},"startedAt":{old_started_at_ms}}}"#),
        )
        .unwrap();

        let active = active_claude_sessions(Some(&dir));
        #[cfg(target_os = "macos")]
        assert!(!active.contains("sess-reused"));
        #[cfg(not(target_os = "macos"))]
        assert!(active.contains("sess-reused"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn refuses_recent_xcode_derived_data_and_locked_android_avd() {
        let root = std::env::temp_dir().join(format!(
            "storage-saver-trash-toolchains-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let derived_proj = root.join("Library/Developer/Xcode/DerivedData/MyApp-abc");
        let avd_dir = root.join(".android/avd/Pixel_8.avd");
        let objects = derived_proj.join("Build/Intermediates.noindex/App.build/Objects");
        fs::create_dir_all(&objects).unwrap();
        fs::write(objects.join("main.o"), b"o").unwrap();
        fs::create_dir_all(&avd_dir).unwrap();
        fs::write(avd_dir.join("config.ini"), b"avd.ini.encoding=UTF-8\n").unwrap();
        fs::write(avd_dir.join("hardware-qemu.ini.lock"), b"42").unwrap();

        let now = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut live_env = test_env(None, now);
        live_env.home = Some(root.clone());

        let reqs = vec![
            DevTrashRequest {
                id: "derived".into(),
                path: derived_proj.to_string_lossy().into_owned(),
                kind: DevItemKind::PackageCache,
            },
            DevTrashRequest {
                id: "avd".into(),
                path: avd_dir.to_string_lossy().into_owned(),
                kind: DevItemKind::PackageCache,
            },
        ];

        // Fresh DerivedData and locked AVD must both be refused.
        let blocked = trash_dev_items_with(&reqs, &live_env, &found(&reqs), fake_ok);
        assert!(blocked[0].result.is_err(), "{:?}", blocked[0].result);
        assert!(blocked[1].result.is_err(), "{:?}", blocked[1].result);

        // Locked AVD is also blocked by the general in-use guard.
        let avd_resolved = dunce::canonicalize(&avd_dir).unwrap();
        assert!(check_path_not_in_use_with(&avd_dir, &avd_resolved, &live_env).is_err());

        fs::remove_file(avd_dir.join("hardware-qemu.ini.lock")).unwrap();
        let mut stale_env = test_env(None, now + 3_600);
        stale_env.home = Some(root.clone());

        // One object file, far below folders that have not changed, is enough to refuse.
        let object = fs::File::options()
            .write(true)
            .open(objects.join("main.o"))
            .unwrap();
        let set_modified = |secs| {
            object
                .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(secs))
                .unwrap();
        };
        set_modified(now + 3_590);
        let building = trash_dev_items_with(&reqs, &stale_env, &found(&reqs), fake_ok);
        assert!(building[0].result.is_err(), "{:?}", building[0].result);
        set_modified(now);

        // Once DerivedData ages past 10 minutes and the AVD lockfile is gone, both pass.
        let allowed = trash_dev_items_with(&reqs, &stale_env, &found(&reqs), fake_ok);
        assert!(allowed[0].result.is_ok(), "{:?}", allowed[0].result);
        assert!(allowed[1].result.is_ok(), "{:?}", allowed[1].result);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn refuses_a_cache_that_gained_deno_databases_since_the_scan() {
        let root =
            std::env::temp_dir().join(format!("storage-saver-trash-deno-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let reqs = vec![DevTrashRequest {
            id: "deno".into(),
            path: root.to_string_lossy().into_owned(),
            kind: DevItemKind::PackageCache,
        }];
        let env = test_env(None, 0);
        let safe = |id: &str| {
            found(&reqs)(id).map(|item| DevItem {
                safety: DevSafety::Safe,
                ..item
            })
        };
        let result = || {
            trash_dev_items_with(&reqs, &env, &safe, fake_ok)
                .remove(0)
                .result
        };
        assert!(result().is_ok());
        fs::create_dir_all(root.join("location_data").join("0a1b")).unwrap();
        assert!(result().is_err());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn refuses_a_running_ide_and_an_unfinished_download() {
        let root =
            std::env::temp_dir().join(format!("storage-saver-trash-phase3-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let ide = root.join("Library/Caches/JetBrains/RustRover2025.1");
        let model = root.join(".cache/huggingface/hub/models--org--name");
        fs::create_dir_all(&ide).unwrap();
        fs::create_dir_all(model.join("blobs")).unwrap();
        fs::write(ide.join(".port"), b"").unwrap();
        let reqs: Vec<_> = [&ide, &model]
            .into_iter()
            .map(|path| DevTrashRequest {
                id: path.to_string_lossy().into_owned(),
                path: path.to_string_lossy().into_owned(),
                kind: DevItemKind::PackageCache,
            })
            .collect();
        let now = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let env_at = |now| {
            let mut env = test_env(None, now);
            env.home = Some(root.clone());
            env
        };

        let env = env_at(now);
        for outcome in trash_dev_items_with(&reqs, &env, &found(&reqs), fake_ok) {
            assert!(outcome.result.is_err(), "{outcome:?}");
        }
        // Also when it was not found by a scan.
        assert!(check_path_not_in_use_with(&ide, &ide, &env).is_err());

        fs::remove_file(ide.join(".port")).unwrap();
        for outcome in trash_dev_items_with(&reqs, &env_at(now + 3_600), &found(&reqs), fake_ok) {
            assert!(outcome.result.is_ok(), "{outcome:?}");
        }

        let _ = fs::remove_dir_all(&root);
    }
}
