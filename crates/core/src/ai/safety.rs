//! What the advisor may call safe to delete, and what it may not read.

use std::fs;
use std::path::{Path, PathBuf};

use crate::platform::{self, PRIVATE_PATHS, lowercase};
use crate::scan::credential_paths;
use crate::scan::trash::with_canonical;

/// Developer caches under home on any system, safe as a whole.
const SAFE_FOLDERS: &[&str] = &[
    ".npm",
    ".cargo/registry",
    ".cargo/git",
    ".rustup/downloads",
    ".gradle/caches",
    ".bun/install/cache",
    ".yarn/berry/cache",
    ".nuget/packages",
    ".pub-cache/hosted",
    ".pub-cache/git",
    "go/pkg/mod",
];

/// Safe inside, but the folder itself should stay in place.
const SAFE_CONTENTS: &[&str] = &[".cache"];

/// Inside a safe folder, yet holding sign-ins, databases or downloads too big to call disposable.
const NOT_SAFE: &[&str] = &[
    ".cache/huggingface",
    ".cache/deno",
    "Library/Caches/deno",
    // Local History.
    "Library/Caches/JetBrains",
];

/// Shell histories often hold pasted passwords and tokens.
const HISTORIES: &[&str] = &[".zsh_history", ".bash_history"];

/// AI tool chat histories, transcripts, and live databases the advisor must not open.
const AI_PRIVATE_PATHS: &[&str] = &[
    ".claude/projects",
    ".claude/file-history",
    ".claude/history.jsonl",
    ".claude/paste-cache",
    ".claude/shell-snapshots",
    ".claude/backups",
    ".claude/sessions",
    ".claude/session-env",
    ".claude/plans",
    ".claude/debug",
    // Sessions, history and SQLite logs.
    ".codex",
    ".cursor/chats",
    ".cursor/projects",
    ".cursor/acp-sessions",
    ".cursor/ai-tracking",
    ".cursor/plans",
    // Every Antigravity variant and Gemini CLI keep conversations and browser profiles here.
    ".gemini",
    ".gemini/tmp",
    ".gemini/antigravity/conversations",
    ".gemini/antigravity/brain",
    ".gemini/antigravity/implicit",
    ".gemini/antigravity-ide/conversations",
    ".gemini/antigravity-ide/brain",
    ".gemini/antigravity-ide/implicit",
    ".gemini/antigravity-backup",
    ".gemini/antigravity-browser-profile",
    ".t3/userdata",
    ".config/opencode",
    ".local/share/opencode",
    ".pi/agent",
];

/// Files that may hold keys, sign-ins or transcripts wherever they are, the temp folders above
/// all.
const PRIVATE_PATTERNS: &[&str] = &[
    ".env",
    ".env.*",
    "ccd-ssh.*/**",
    "ssh-*/**",
    "cc-socks/**",
    "com.apple.launchd.*/**",
    "storage-saver-*",
    "storage-saver-*/**",
    "*.pem",
    "*.key",
    "*.keystore",
    "adbkey",
    "adbkey.pub",
    "id_rsa*",
    "id_ed25519*",
    "auth.json",
    "credentials.json",
    ".credentials.json",
    "oauth_creds.json",
    "Cookies",
    "*-chrome/**",
    // Task output holds transcripts.
    "claude-*/**/tasks/**",
];

/// Only denied inside the temp folders, where `claude` is Claude Code's own tree on Windows.
const TEMP_ONLY_PATTERNS: &[&str] = &["claude/**/tasks/**"];

/// Regenerable temp cache folder names that are direct children of the system temp folder.
const SAFE_TEMP_EXACT: &[&str] = &["node-compile-cache", "metro-cache"];
/// Followed by a number: a user id or process id.
const SAFE_TEMP_NUMBERED: &[&str] = &["v8-compile-cache-", "tsx-"];
/// Followed by a user name.
const SAFE_TEMP_NAMED: &[&str] = &["pytest-of-"];
/// Finding one of these at the top of a folder means it is somebody's project.
const PROJECT_MARKERS: &[&str] = &[".git", "package.json", "Cargo.toml"];

/// Whether `path` is a cache or log the app itself recognises as safe to delete.
pub(super) fn is_known_safe(path: &Path) -> bool {
    if let Some(home) = platform::home_dir() {
        // A linked parent can make a file elsewhere look like a cache, so check where it really sits.
        let resolved = path
            .parent()
            .and_then(|parent| fs::canonicalize(parent).ok())
            .zip(path.file_name())
            .map(|(parent, name)| parent.join(name));
        let real_home = fs::canonicalize(&home).unwrap_or_else(|_| home.clone());
        if matches_safe_rule(path, &home)
            && resolved.is_none_or(|resolved| matches_safe_rule(&resolved, &real_home))
        {
            return true;
        }
    }
    is_known_safe_temp(path)
}

fn is_known_safe_temp(path: &Path) -> bool {
    if fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return false;
    }
    let temp_dir = std::env::temp_dir();
    let real_temp = dunce::canonicalize(&temp_dir).unwrap_or_else(|_| temp_dir.clone());
    let Some(real_parent) = path
        .parent()
        .and_then(|parent| dunce::canonicalize(parent).ok())
    else {
        return false;
    };
    let Some(name) = path.file_name() else {
        return false;
    };
    let resolved = real_parent.join(name);
    (matches_safe_temp_rule(path, &temp_dir) || matches_safe_temp_rule(path, &real_temp))
        && matches_safe_temp_rule(&resolved, &real_temp)
}

pub(super) fn matches_safe_temp_rule(path: &Path, temp_dir: &Path) -> bool {
    if looks_like_project(path) {
        return false;
    }
    let path = lowercase(path);
    let Ok(rel) = path.strip_prefix(lowercase(temp_dir)) else {
        return false;
    };
    let mut components = rel.components();
    let Some(first) = components.next() else {
        return false;
    };
    if components.next().is_some() {
        return false;
    }
    let Some(name) = first.as_os_str().to_str() else {
        return false;
    };
    is_cache_name(name)
}

/// Exact forms only: a prefix alone would take in folders like `turbo-project`.
fn is_cache_name(name: &str) -> bool {
    SAFE_TEMP_EXACT.contains(&name)
        || SAFE_TEMP_NUMBERED.iter().any(|prefix| {
            name.strip_prefix(prefix)
                .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
        })
        || SAFE_TEMP_NAMED.iter().any(|prefix| {
            name.strip_prefix(prefix)
                .is_some_and(|rest| !rest.is_empty())
        })
}

fn looks_like_project(path: &Path) -> bool {
    PROJECT_MARKERS
        .iter()
        .any(|marker| fs::symlink_metadata(path.join(marker)).is_ok())
}

pub(super) fn matches_safe_rule(path: &Path, home: &Path) -> bool {
    // macOS and Windows both ignore case by default.
    let path = lowercase(path);
    let Ok(rel) = path.strip_prefix(lowercase(home)) else {
        return false;
    };
    let under = |folder: &&str| rel.starts_with(folder.to_lowercase());
    if NOT_SAFE.iter().any(under) {
        return false;
    }
    SAFE_FOLDERS.iter().chain(platform::SAFE_FOLDERS).any(under)
        || SAFE_CONTENTS
            .iter()
            .chain(platform::SAFE_CONTENTS)
            .any(|folder| under(folder) && rel != Path::new(&folder.to_lowercase()))
        || is_container_cache(rel)
}

/// Sandboxed Mac apps keep their caches in `Library/Containers/<app>/Data/Library/Caches`.
fn is_container_cache(rel: &Path) -> bool {
    let Ok(rest) = rel.strip_prefix("library/containers") else {
        return false;
    };
    let mut parts = rest.components();
    parts.next().is_some() && parts.as_path().starts_with("data/library/caches")
}

/// Everything under home the advisor's file tools must stay out of.
fn unreadable_paths() -> impl Iterator<Item = &'static str> {
    credential_paths()
        .chain(PRIVATE_PATHS.iter().copied())
        .chain(HISTORIES.iter().copied())
        .chain(AI_PRIVATE_PATHS.iter().copied())
}

/// Folders that depend on the environment: tools moved away from home, and the temp folders.
#[derive(Default)]
pub(super) struct AdvisorDirs {
    pub(super) codex_home: Option<PathBuf>,
    pub(super) claude_config_dir: Option<PathBuf>,
    pub(super) pi_dir: Option<PathBuf>,
    pub(super) xdg_data_home: Option<PathBuf>,
    pub(super) temp_roots: Vec<PathBuf>,
}

impl AdvisorDirs {
    fn current() -> Self {
        let var = |name: &str| {
            std::env::var_os(name)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        let mut temp_roots = vec![std::env::temp_dir()];
        temp_roots.extend(platform::claude_temp_dirs(
            platform::claude_tmpdir_var().as_deref(),
        ));
        #[cfg(target_os = "macos")]
        temp_roots.push(PathBuf::from("/private/tmp"));
        Self {
            codex_home: var("CODEX_HOME"),
            claude_config_dir: var("CLAUDE_CONFIG_DIR"),
            pi_dir: var("PI_CODING_AGENT_DIR"),
            xdg_data_home: var("XDG_DATA_HOME"),
            temp_roots,
        }
    }

    /// Absolute locations to deny because a variable moved them, with `/` separators.
    fn moved_paths(&self) -> Vec<String> {
        let mut paths = Vec::new();
        paths.extend(with_canonical(self.codex_home.clone()));
        paths.extend(with_canonical(self.pi_dir.clone()));
        for data in with_canonical(self.xdg_data_home.clone()) {
            paths.push(data.join("opencode"));
        }
        for config in with_canonical(self.claude_config_dir.clone()) {
            // The same files that are private under `~/.claude`.
            paths.extend(
                unreadable_paths()
                    .filter_map(|rel| rel.strip_prefix(".claude/"))
                    .map(|rest| config.join(rest)),
            );
            paths.push(config.join(".claude.json"));
        }
        paths.iter().map(|path| slashed(path)).collect()
    }

    /// Every spelling of the temp folders. macOS links `/tmp` and `/var` into `/private`, and a
    /// rule only matches the spelling it is written in.
    fn temp_spellings(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for root in &self.temp_roots {
            for path in with_canonical(Some(root.clone())) {
                let text = slashed(&path);
                let text = text.trim_end_matches('/');
                let other = match text.strip_prefix("/private") {
                    Some(short) => Some(short.to_owned()),
                    None => ["/tmp", "/var"]
                        .iter()
                        .any(|top| Path::new(text).starts_with(top))
                        .then(|| format!("/private{text}")),
                };
                for spelling in std::iter::once(text.to_owned()).chain(other) {
                    if !spelling.is_empty() && !out.contains(&spelling) {
                        out.push(spelling);
                    }
                }
            }
        }
        out
    }
}

fn slashed(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// An absolute path as Claude's rules write it: `//Users/me`, or `//c/Users/me` for a drive.
fn claude_absolute(path: &str) -> String {
    match path.split_once(':') {
        Some((drive, rest)) if drive.len() == 1 => {
            format!("//{}{rest}", drive.to_ascii_lowercase())
        }
        _ => format!("//{}", path.trim_start_matches('/')),
    }
}

/// `Read` rules for both CLIs. `anywhere` prefixes a pattern that applies in every folder, and
/// `absolute` turns a full path into the CLI's way of writing one.
fn read_rules(
    dirs: &AdvisorDirs,
    under_home: impl Fn(&str) -> String,
    anywhere: &str,
    absolute: impl Fn(&str) -> String,
) -> Vec<String> {
    let mut deny: Vec<String> = unreadable_paths()
        .map(under_home)
        .chain(dirs.moved_paths().iter().map(|path| absolute(path)))
        .flat_map(|path| [format!("Read({path})"), format!("Read({path}/**)")])
        .collect();
    deny.extend(
        PRIVATE_PATTERNS
            .iter()
            .map(|pattern| format!("Read({anywhere}{pattern})")),
    );
    for root in dirs.temp_spellings() {
        let root = absolute(&root);
        deny.extend(
            PRIVATE_PATTERNS
                .iter()
                .chain(TEMP_ONLY_PATTERNS)
                .map(|pattern| format!("Read({root}/**/{pattern})")),
        );
    }
    deny
}

/// Config for the Cursor CLI with the same limits. It has no switch to leave out MCP servers, so
/// their tools are refused instead, along with anything that writes, runs, or goes online.
pub(super) fn cursor_config(home: &str) -> String {
    cursor_config_with(home, &AdvisorDirs::current())
}

pub(super) fn cursor_config_with(home: &str, dirs: &AdvisorDirs) -> String {
    let home = home.replace('\\', "/");
    let mut deny = read_rules(dirs, |rel| format!("{home}/{rel}"), "**/", str::to_owned);
    deny.extend(["Mcp(*:*)", "Shell(*)", "Write(**)", "WebFetch(*)"].map(String::from));
    serde_json::json!({
        "version": 1,
        "editor": { "vimMode": false },
        "permissions": { "allow": [], "deny": deny },
    })
    .to_string()
}

/// Settings for the Claude CLI that keep its file tools away from keys and personal data.
pub(super) fn claude_settings() -> String {
    claude_settings_with(&AdvisorDirs::current())
}

pub(super) fn claude_settings_with(dirs: &AdvisorDirs) -> String {
    // `~/` is the home folder on every system.
    let deny = read_rules(dirs, |rel| format!("~/{rel}"), "//**/", claude_absolute);
    serde_json::json!({ "permissions": { "deny": deny } }).to_string()
}
