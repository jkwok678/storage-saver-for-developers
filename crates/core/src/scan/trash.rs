//! Move an item to the Trash and drop it from the stored totals.

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use super::listing::is_real_dir;
use super::lock;
use super::tree::Tree;
use super::types::{LargestFile, TrashOutcome};
use super::walk::measure_tree;
use super::{STORED_LARGEST, stored_for};
use crate::platform::{self, allocated_bytes, lowercase};

/// Keys and sign-ins under the home folder on any system. Neither these nor anything inside them
/// (nor any folder containing them) may be trashed, and the advisor may not read them.
const CREDENTIAL_PATHS: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".aws",
    ".azure",
    ".kube",
    ".config/gcloud",
    ".config/gh",
    ".docker",
    ".password-store",
    ".netrc",
    ".git-credentials",
    ".npmrc",
    ".pypirc",
    // Claude Code
    ".claude.json",
    ".claude/settings.json",
    ".claude/settings.local.json",
    ".claude/.credentials.json",
    ".claude/CLAUDE.md",
    ".claude/skills",
    ".claude/plugins",
    ".claude/agents",
    // Claude Desktop
    "Library/Application Support/Claude/config.json",
    "Library/Application Support/Claude/claude_desktop_config.json",
    "Library/Application Support/Claude/Cookies",
    "Library/Application Support/Claude/Local Storage",
    "Library/Application Support/Claude/Session Storage",
    // Codex
    ".codex/auth.json",
    ".codex/config.toml",
    ".codex/memories",
    ".codex/skills",
    ".codex/sqlite",
    ".codex/AGENTS.md",
    // OpenCode
    ".config/opencode",
    ".local/share/opencode/mcp-auth.json",
    ".local/share/opencode/auth.json",
    ".local/share/opencode/opencode.db",
    // T3 Code
    ".t3/userdata/secrets",
    ".t3/userdata/clerk",
    ".t3/userdata/providers",
    ".t3/userdata/client-settings.json",
    ".t3/userdata/desktop-settings.json",
    ".t3/userdata/settings.json",
    ".t3/userdata/keybindings.json",
    ".t3/userdata/statev2.sqlite",
    ".t3/userdata/server-owner.sqlite",
    // Pi
    ".pi/agent/auth.json",
    ".pi/agent/settings.json",
    // Cursor
    ".cursor/mcp.json",
    ".cursor/cli-config.json",
    ".cursor/acp-config.json",
    ".cursor/argv.json",
    ".cursor/agents",
    ".cursor/plugins",
    ".cursor/skills-cursor",
    ".cursor/sandbox-policies",
    // Gemini / Antigravity
    ".gemini/GEMINI.md",
    ".gemini/jetski-standalone-oauth-token",
    ".gemini/antigravity-ide/mcp_config.json",
    ".gemini/oauth_creds.json",
    ".gemini/google_accounts.json",
    ".gemini/settings.json",
    ".gemini/config",
    ".gemini/antigravity/mcp_config.json",
    ".gemini/antigravity-backup/mcp_config.json",
    ".gemini/antigravity-cli/settings.json",
    ".gemini/antigravity-acp/settings.json",
    "Library/Application Support/Antigravity/User/globalStorage",
    "Library/Application Support/Antigravity/User/settings.json",
    // Android signing and ADB keys
    ".android/debug.keystore",
    ".android/adbkey",
    ".android/adbkey.pub",
    // Ollama's sign-in key
    ".ollama/id_ed25519",
    ".ollama/id_ed25519.pub",
    // Hugging Face sign-ins
    ".cache/huggingface/token",
    ".cache/huggingface/stored_tokens",
];

const DOCKER_DISK_IMAGES: &[&str] = &["docker.raw", "docker_data.vhdx"];

const CODEX_PROTECTED: &[&str] = &[
    "auth.json",
    "config.toml",
    "memories",
    "skills",
    "sqlite",
    "AGENTS.md",
];
const CLAUDE_PROTECTED: &[&str] = &[
    "settings.json",
    "settings.local.json",
    ".credentials.json",
    "CLAUDE.md",
    "skills",
    "plugins",
    "agents",
];
const PI_PROTECTED: &[&str] = &["auth.json", "settings.json"];
const ANDROID_PROTECTED: &[&str] = &["debug.keystore", "adbkey", "adbkey.pub"];
const HF_PROTECTED: &[&str] = &["token", "stored_tokens"];

pub fn credential_paths() -> impl Iterator<Item = &'static str> {
    CREDENTIAL_PATHS
        .iter()
        .chain(platform::CREDENTIAL_PATHS)
        .copied()
}

fn env_dir(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn is_sqlite_file_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.ends_with(".sqlite")
        || lower.ends_with(".sqlite-wal")
        || lower.ends_with(".sqlite-shm")
        || lower.ends_with(".sqlite-journal")
}

pub(crate) fn is_protected_docker_image(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| DOCKER_DISK_IMAGES.contains(&name.to_lowercase().as_str()))
}

pub(crate) fn is_protected_ai_sqlite(
    path: &Path,
    home: Option<&Path>,
    codex_home: Option<&Path>,
) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    if !is_sqlite_file_name(name) {
        return false;
    }
    let Some(parent) = path.parent() else {
        return false;
    };
    let parent_lower = lowercase(parent);
    if let Some(codex) = codex_home
        && parent_lower == lowercase(codex)
    {
        return true;
    }
    let Some(home) = home else {
        return false;
    };
    let home_lower = lowercase(home);
    [".codex", ".t3/userdata", ".local/share/opencode"]
        .into_iter()
        .any(|rel| parent_lower == home_lower.join(rel))
}

pub(crate) fn extra_credential_paths(
    codex_home: Option<&Path>,
    claude_config_dir: Option<&Path>,
    pi_dir: Option<&Path>,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for (base, entries) in [
        (codex_home, CODEX_PROTECTED),
        (claude_config_dir, CLAUDE_PROTECTED),
        (pi_dir, PI_PROTECTED),
    ] {
        if let Some(base) = base {
            for rel in entries {
                out.push(base.join(rel));
            }
        }
    }
    out
}

pub(crate) fn android_credential_paths(base: &Path) -> impl Iterator<Item = PathBuf> {
    ANDROID_PROTECTED.iter().map(|rel| base.join(rel))
}

pub(crate) fn hf_credential_paths(base: &Path) -> impl Iterator<Item = PathBuf> {
    HF_PROTECTED.iter().map(|rel| base.join(rel))
}

/// Checks whether `path` is inside a protected credential path or is an ancestor containing one.
pub(crate) fn holds_credentials_under(
    path: &Path,
    home: Option<&Path>,
    extra_protected: &[PathBuf],
) -> bool {
    // macOS and Windows both ignore case by default.
    let path_lower = lowercase(path);
    if !path_lower.is_absolute() {
        return false;
    }
    let home_lower = home.map(lowercase);
    let under_home = home_lower
        .iter()
        .flat_map(|home| credential_paths().map(move |rel| home.join(rel.to_lowercase())));
    let extra = extra_protected.iter().map(|p| lowercase(p));
    under_home
        .chain(extra)
        .any(|cred| path_lower.starts_with(&cred) || cred.starts_with(&path_lower))
}

/// Claude Code keeps a project's memory in `<config dir>/projects/<project>/memory`. Whether
/// `path` is that, is inside it, or is a folder that would take it along. Transcripts beside it
/// are not covered.
pub(crate) fn holds_claude_memory(path: &Path, claude_dirs: &[PathBuf]) -> bool {
    let path_lower = lowercase(path);
    claude_dirs
        .iter()
        .flat_map(|dir| with_canonical(Some(dir.join("projects"))))
        .any(|projects| {
            let projects_lower = lowercase(&projects);
            if projects_lower.starts_with(&path_lower) {
                return any_project_has_memory(&projects);
            }
            let Ok(rel) = path_lower.strip_prefix(&projects_lower) else {
                return false;
            };
            let mut parts = rel.components().skip(1);
            match parts.next() {
                Some(part) => part
                    .as_os_str()
                    .to_str()
                    .is_some_and(|name| name == "memory" || name == "memory.md"),
                // A project folder itself.
                None => has_memory(path),
            }
        })
}

fn has_memory(project: &Path) -> bool {
    ["memory", "MEMORY.md"]
        .iter()
        .any(|name| fs::symlink_metadata(project.join(name)).is_ok())
}

fn any_project_has_memory(projects: &Path) -> bool {
    match fs::read_dir(projects) {
        Ok(entries) => entries.flatten().any(|entry| has_memory(&entry.path())),
        // When in doubt, keep it.
        Err(err) => !matches!(
            err.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
        ),
    }
}

pub(crate) fn with_canonical(path: Option<PathBuf>) -> Vec<PathBuf> {
    let Some(path) = path else {
        return Vec::new();
    };
    let mut out = vec![path.clone()];
    if let Ok(real) = dunce::canonicalize(&path)
        && real != path
    {
        out.push(real);
    }
    out
}

fn holds_credentials(path: &Path) -> bool {
    if is_protected_docker_image(path) {
        return true;
    }
    let homes = with_canonical(platform::home_dir());
    let codex_homes = with_canonical(env_dir("CODEX_HOME"));
    let claude_dirs = with_canonical(env_dir("CLAUDE_CONFIG_DIR"));
    let pi_dirs = with_canonical(env_dir("PI_CODING_AGENT_DIR"));
    let android_homes = with_canonical(env_dir("ANDROID_USER_HOME"));
    let hf_homes = with_canonical(env_dir("HF_HOME"));
    let memory_dirs: Vec<PathBuf> = homes
        .iter()
        .map(|home| home.join(".claude"))
        .chain(claude_dirs.iter().cloned())
        .collect();
    if holds_claude_memory(path, &memory_dirs) {
        return true;
    }
    if homes
        .iter()
        .any(|home| is_protected_ai_sqlite(path, Some(home), None))
        || codex_homes
            .iter()
            .any(|codex| is_protected_ai_sqlite(path, None, Some(codex)))
    {
        return true;
    }
    let mut extra = Vec::new();
    for codex in &codex_homes {
        extra.extend(extra_credential_paths(Some(codex), None, None));
    }
    for claude in &claude_dirs {
        extra.extend(extra_credential_paths(None, Some(claude), None));
    }
    for pi in &pi_dirs {
        extra.extend(extra_credential_paths(None, None, Some(pi)));
    }
    for android in &android_homes {
        extra.extend(android_credential_paths(android));
    }
    for hf in &hf_homes {
        extra.extend(hf_credential_paths(hf));
    }
    if homes.is_empty() {
        holds_credentials_under(path, None, &extra)
    } else {
        homes
            .iter()
            .any(|home| holds_credentials_under(path, Some(home), &extra))
    }
}

pub fn is_protected_path(path: &Path) -> bool {
    platform::is_protected_path(path) || holds_credentials(path)
}

pub(super) fn move_to_trash(path: &str) -> Result<TrashOutcome, String> {
    let path = platform::normalize_input(path)?;
    let target = Path::new(&path);
    let trash_dir = platform::trash_dir_for(target)?;
    trash_path_into(
        target,
        &trash_dir,
        stored_for(target),
        &STORED_LARGEST,
        platform::move_to_trash,
    )
}

/// Move `target` to the Trash with `move_item`, which returns where it landed and whether
/// "Put Back" can restore it, then drop it from the stored totals.
pub fn trash_path_into(
    target: &Path,
    trash_dir: &Path,
    stored: &Mutex<Option<Tree>>,
    stored_largest: &Mutex<Vec<LargestFile>>,
    move_item: impl FnOnce(&Path, &Path) -> Result<(PathBuf, bool), String>,
) -> Result<TrashOutcome, String> {
    if !target.is_absolute() {
        return Err("Path must be absolute".into());
    }
    // `..` would let a path that reads as harmless land on a protected folder.
    if target.components().any(|c| c == Component::ParentDir) {
        return Err("Path must not contain `..`".into());
    }
    let metadata = fs::symlink_metadata(target).map_err(|err| err.to_string())?;
    // Check the real location so a linked parent or Windows 8.3 short name cannot hide a
    // protected folder. A symlink itself is not followed: the link goes to the Trash, not its
    // target.
    let resolve_via_parent = || match (target.parent().map(dunce::canonicalize), target.file_name())
    {
        (Some(Ok(parent)), Some(name)) => parent.join(name),
        _ => target.to_path_buf(),
    };
    let resolved = if metadata.file_type().is_symlink() {
        resolve_via_parent()
    } else {
        dunce::canonicalize(target).unwrap_or_else(|_| resolve_via_parent())
    };
    if is_protected_path(target) || is_protected_path(&resolved) {
        return Err(format!(
            "Refusing to move protected folder {}",
            target.display()
        ));
    }
    crate::dev::check_path_not_in_use(target, &resolved)?;
    let trash_resolved = dunce::canonicalize(trash_dir).unwrap_or_else(|_| trash_dir.to_path_buf());
    let target_cmp = comparable_path(target);
    let trash_cmp = comparable_path(trash_dir);
    let resolved_cmp = comparable_path(&resolved);
    let trash_resolved_cmp = comparable_path(&trash_resolved);
    if platform::path_starts_with(&target_cmp, &trash_cmp)
        || platform::path_starts_with(&resolved_cmp, &trash_resolved_cmp)
    {
        return Err(format!("Item is already in the {}", platform::TRASH_NAME));
    }
    let is_dir = is_real_dir(&metadata);
    let freed_bytes = if is_dir {
        let from_stored = lock(stored)
            .as_ref()
            .and_then(|tree| tree.find(target).and_then(|id| tree.size_of(id).ok()));
        from_stored.unwrap_or_else(|| {
            measure_tree(target, None, &Arc::default())
                .ok()
                .and_then(|t| t.size_of(0).ok())
                .unwrap_or(0)
        })
    } else if metadata.is_file() {
        allocated_bytes(target, &metadata)
    } else {
        0
    };

    let (dest, put_back) = move_item(target, trash_dir)?;

    // Keep stored tree and largest files in sync with the deletion.
    {
        let mut guard = lock(stored);
        if guard
            .as_ref()
            .is_some_and(|tree| platform::path_starts_with(&tree.root, target))
        {
            // The stored root went with it, so nothing the tree holds is on disk any more.
            *guard = None;
        } else if let Some(tree) = guard.as_mut() {
            if is_dir {
                if let Some(id) = tree.find(target) {
                    tree.remove_node(id);
                }
            } else if let Some(parent) = target.parent()
                && let Some(parent_id) = tree.find(parent)
            {
                let node = &mut tree.nodes[parent_id as usize];
                node.own = node.own.saturating_sub(freed_bytes);
                tree.roll_up();
            }
        }
    }
    {
        let mut largest = lock(stored_largest);
        largest.retain(|file| !platform::path_starts_with(Path::new(&file.path), target));
    }

    Ok(TrashOutcome {
        original_path: target.to_string_lossy().into_owned(),
        trash_path: dest.to_string_lossy().into_owned(),
        freed_bytes,
        put_back,
    })
}

fn comparable_path(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    PathBuf::from(platform::normalize_input(&raw).unwrap_or_else(|_| raw.into_owned()))
}

/// Rename into `trash_dir`, numbering the name when the Trash already holds one like it.
/// Windows never falls back to a plain move: the Recycle Bin is not a folder to rename into.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn move_into_trash(target: &Path, trash_dir: &Path) -> Result<PathBuf, String> {
    fs::create_dir_all(trash_dir).map_err(|err| err.to_string())?;
    let file_name = target
        .file_name()
        .ok_or_else(|| "Invalid file name".to_string())?
        .to_string_lossy()
        .into_owned();
    let dest = unique_trash_destination(trash_dir, &file_name);
    fs::rename(target, &dest).map_err(|err| err.to_string())?;
    Ok(dest)
}

#[cfg(any(target_os = "macos", test))]
fn unique_trash_destination(trash_dir: &Path, name: &str) -> PathBuf {
    let initial = trash_dir.join(name);
    if fs::symlink_metadata(&initial).is_err() {
        return initial;
    }
    let (stem, ext) = match name.rfind('.') {
        Some(dot) if dot > 0 => (&name[..dot], &name[dot..]),
        _ => (name, ""),
    };
    for counter in 2..10_000 {
        let candidate = trash_dir.join(format!("{stem} {counter}{ext}"));
        if fs::symlink_metadata(&candidate).is_err() {
            return candidate;
        }
    }
    trash_dir.join(format!("{stem}-{}{ext}", std::process::id()))
}
