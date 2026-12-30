//! Package manager and developer tool cache discovery.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

#[cfg(windows)]
use crate::platform;
use crate::scan;

use super::types::{DevEnv, DevGroup, DevItem, DevItemKind, DevSafety, ReclaimableSize};
use super::versions;

const VALIDATOR_SCAN_LIMIT: usize = 256;
const MARKER_READ_LIMIT: u64 = 512;
const PLAYWRIGHT_BROWSER_PREFIXES: &[&str] = &[
    "chromium-",
    "chromium_headless_shell-",
    "firefox-",
    "webkit-",
    "ffmpeg-",
    "winldd-",
];

/// Optional environment variable overrides for cache locations.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CacheOverrides {
    pub(crate) pnpm_home: Option<PathBuf>,
    pub(crate) npm_config_cache: Option<PathBuf>,
    pub(crate) cargo_home: Option<PathBuf>,
    pub(crate) uv_cache_dir: Option<PathBuf>,
    pub(crate) bun_install: Option<PathBuf>,
    pub(crate) gradle_user_home: Option<PathBuf>,
    pub(crate) gomodcache: Option<PathBuf>,
    pub(crate) gopath: Option<PathBuf>,
    // Consumed by `detect_caches_with` in Phase 1.2.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) gocache: Option<PathBuf>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) yarn_cache_folder: Option<PathBuf>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) rustup_home: Option<PathBuf>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) sccache_dir: Option<PathBuf>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) nuget_packages: Option<PathBuf>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) pre_commit_home: Option<PathBuf>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) deno_dir: Option<PathBuf>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) playwright_browsers_path: Option<PathBuf>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) cypress_cache_folder: Option<PathBuf>,
}

impl CacheOverrides {
    pub(crate) fn current() -> Self {
        Self {
            pnpm_home: env_path("PNPM_HOME"),
            npm_config_cache: env_path("NPM_CONFIG_CACHE"),
            cargo_home: env_path("CARGO_HOME"),
            uv_cache_dir: env_path("UV_CACHE_DIR"),
            bun_install: env_path("BUN_INSTALL"),
            gradle_user_home: env_path("GRADLE_USER_HOME"),
            gomodcache: env_path("GOMODCACHE"),
            gopath: env_path("GOPATH"),
            gocache: env_path("GOCACHE"),
            yarn_cache_folder: env_path("YARN_CACHE_FOLDER"),
            rustup_home: env_path("RUSTUP_HOME"),
            sccache_dir: env_path("SCCACHE_DIR"),
            nuget_packages: env_path("NUGET_PACKAGES"),
            pre_commit_home: env_path("PRE_COMMIT_HOME"),
            deno_dir: env_path("DENO_DIR"),
            playwright_browsers_path: env_path("PLAYWRIGHT_BROWSERS_PATH"),
            cypress_cache_folder: env_path("CYPRESS_CACHE_FOLDER"),
        }
    }
}

pub(crate) fn detect_caches_with(env: &DevEnv, overrides: &CacheOverrides) -> Vec<DevItem> {
    let mut seen = HashSet::new();
    let mut items = Vec::new();

    // Command caches (cleanup delegated to the owning tool).
    let mut pnpm_candidates = Vec::new();
    if let Some(pnpm_home) = &overrides.pnpm_home {
        pnpm_candidates.push(pnpm_home.join("store"));
    }
    if let Some(home) = &env.home {
        pnpm_candidates.push(home.join("Library").join("pnpm").join("store"));
    }
    if let Some(xdg_data) = &env.xdg_data_home {
        pnpm_candidates.push(xdg_data.join("pnpm").join("store"));
    }
    if let Some(local_app_data) = &env.local_app_data {
        pnpm_candidates.push(local_app_data.join("pnpm").join("store"));
    }
    emit_candidates(
        &pnpm_candidates,
        CacheMeta {
            title: "pnpm store",
            subtitle: "Shared by your projects",
            explanation: "Let pnpm remove only the packages no project uses.",
            command: Some("pnpm store prune"),
        },
        &mut seen,
        &mut items,
    );

    if let Some(home) = &env.home {
        let homebrew_cache = home.join("Library").join("Caches").join("Homebrew");
        emit_candidates(
            &[homebrew_cache],
            CacheMeta {
                title: "Homebrew downloads",
                subtitle: "Old installers",
                explanation: "Let Homebrew decide which downloaded bottles and casks are out of date.",
                command: Some("brew cleanup"),
            },
            &mut seen,
            &mut items,
        );
    }

    // Safe caches (re-downloaded or rebuilt automatically when needed).
    let mut npm_candidates = Vec::new();
    // An override can name any folder, so only what is clearly a cache inside it is offered.
    if let Some(npm_cache) = &overrides.npm_config_cache
        && is_real_dir(npm_cache)
    {
        npm_candidates.push(npm_cache.join("_cacache"));
    }
    if let Some(home) = &env.home {
        npm_candidates.push(home.join(".npm").join("_cacache"));
    }
    if let Some(local_app_data) = &env.local_app_data {
        npm_candidates.push(local_app_data.join("npm-cache"));
    }
    emit_candidates(
        &npm_candidates,
        CacheMeta {
            title: "npm cache",
            subtitle: "Downloaded again when needed",
            explanation: "Cached tarballs from npm installs. npm downloads packages again when needed.",
            command: None,
        },
        &mut seen,
        &mut items,
    );

    if let Some(home) = &env.home {
        emit_candidates(
            &[home.join(".npm").join("_npx")],
            CacheMeta {
                title: "npx cache",
                subtitle: "Temporary CLI packages",
                explanation: "Cached packages downloaded for one-off npx commands. They are downloaded again when run.",
                command: None,
            },
            &mut seen,
            &mut items,
        );
    }

    let mut cargo_candidates = Vec::new();
    if let Some(cargo_home) = &overrides.cargo_home {
        cargo_candidates.push(cargo_home.join("registry"));
    }
    if let Some(home) = &env.home {
        cargo_candidates.push(home.join(".cargo").join("registry"));
    }
    emit_candidates(
        &cargo_candidates,
        CacheMeta {
            title: "Cargo registry",
            subtitle: "Downloaded again when needed",
            explanation: "Downloaded crate sources and archives. Cargo fetches them again when needed.",
            command: None,
        },
        &mut seen,
        &mut items,
    );

    let mut uv_candidates = Vec::new();
    if let Some(uv_cache) = &overrides.uv_cache_dir
        && looks_like_uv_cache(uv_cache)
    {
        uv_candidates.push(uv_cache.clone());
    }
    if let Some(home) = &env.home {
        uv_candidates.push(home.join("Library").join("Caches").join("uv"));
    }
    if let Some(xdg_cache) = &env.xdg_cache_home {
        uv_candidates.push(xdg_cache.join("uv"));
    }
    if let Some(local_app_data) = &env.local_app_data {
        uv_candidates.push(local_app_data.join("uv").join("cache"));
    }
    emit_candidates(
        &uv_candidates,
        CacheMeta {
            title: "uv cache",
            subtitle: "Downloaded again when needed",
            explanation: "Cached Python packages and wheels downloaded by uv. They are downloaded again when needed.",
            command: None,
        },
        &mut seen,
        &mut items,
    );

    let mut pip_candidates = Vec::new();
    if let Some(home) = &env.home {
        pip_candidates.push(home.join("Library").join("Caches").join("pip"));
    }
    if let Some(xdg_cache) = &env.xdg_cache_home {
        pip_candidates.push(xdg_cache.join("pip"));
    }
    if let Some(local_app_data) = &env.local_app_data {
        pip_candidates.push(local_app_data.join("pip").join("Cache"));
    }
    emit_candidates(
        &pip_candidates,
        CacheMeta {
            title: "pip cache",
            subtitle: "Downloaded again when needed",
            explanation: "Cached Python packages and wheels downloaded by pip. They are downloaded again when needed.",
            command: None,
        },
        &mut seen,
        &mut items,
    );

    let mut bun_candidates = Vec::new();
    if let Some(bun_install) = &overrides.bun_install {
        bun_candidates.push(bun_install.join("install").join("cache"));
    }
    if let Some(home) = &env.home {
        bun_candidates.push(home.join(".bun").join("install").join("cache"));
    }
    emit_candidates(
        &bun_candidates,
        CacheMeta {
            title: "Bun cache",
            subtitle: "Downloaded again when needed",
            explanation: "Cached packages downloaded by Bun. They are downloaded again when needed.",
            command: None,
        },
        &mut seen,
        &mut items,
    );

    let mut gradle_candidates = Vec::new();
    if let Some(gradle_home) = &overrides.gradle_user_home {
        gradle_candidates.push(gradle_home.join("caches"));
    }
    if let Some(home) = &env.home {
        gradle_candidates.push(home.join(".gradle").join("caches"));
    }
    emit_candidates(
        &gradle_candidates,
        CacheMeta {
            title: "Gradle caches",
            subtitle: "Downloaded again when needed",
            explanation: "Downloaded Gradle artifacts and build caches. Gradle downloads or rebuilds them when needed.",
            command: None,
        },
        &mut seen,
        &mut items,
    );

    let mut go_candidates = Vec::new();
    if let Some(gomodcache) = &overrides.gomodcache
        && is_real_dir(&gomodcache.join("cache").join("download"))
    {
        go_candidates.push(gomodcache.clone());
    }
    if let Some(gopath) = &overrides.gopath {
        go_candidates.push(gopath.join("pkg").join("mod"));
    }
    if let Some(home) = &env.home {
        go_candidates.push(home.join("go").join("pkg").join("mod"));
    }
    emit_candidates(
        &go_candidates,
        CacheMeta {
            title: "Go module cache",
            subtitle: "Downloaded again when needed",
            explanation: "Downloaded Go module sources. Go fetches them again when needed.",
            command: None,
        },
        &mut seen,
        &mut items,
    );

    let mut t3_updater_candidates = Vec::new();
    if let Some(home) = &env.home {
        t3_updater_candidates.push(home.join("Library").join("Caches").join("t3code-updater"));
    }
    if let Some(local_app_data) = &env.local_app_data {
        t3_updater_candidates.push(local_app_data.join("t3code-updater"));
    }
    emit_candidates(
        &t3_updater_candidates,
        CacheMeta {
            title: "T3 Code updater",
            subtitle: "Downloaded updates",
            explanation: "Cached T3 Code update installers. They are downloaded again if an update is needed.",
            command: None,
        },
        &mut seen,
        &mut items,
    );

    items
}

fn has_cachedir_tag(dir: &Path) -> bool {
    is_real_file(&dir.join("CACHEDIR.TAG"))
}

/// uv tags its cache folder and keeps versioned buckets such as `wheels-v5` in it.
fn looks_like_uv_cache(dir: &Path) -> bool {
    if !is_real_dir(dir) {
        return false;
    }
    if has_cachedir_tag(dir) {
        return true;
    }
    fs::read_dir(dir).is_ok_and(|entries| {
        entries.flatten().take(VALIDATOR_SCAN_LIMIT).any(|entry| {
            entry.file_type().is_ok_and(|ft| ft.is_dir())
                && entry
                    .file_name()
                    .to_str()
                    .and_then(|name| name.rsplit_once("-v"))
                    .is_some_and(|(bucket, version)| {
                        !bucket.is_empty()
                            && !version.is_empty()
                            && version.bytes().all(|b| b.is_ascii_digit())
                    })
        })
    })
}

/// Go's build cache writes a `README` mentioning the Go build system, a `trim.txt`
/// timestamp, and 2-hex-digit shard folders (`00`..`ff`) containing `<hex>-a`/`<hex>-d` files.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn looks_like_go_build_cache(dir: &Path) -> bool {
    if !is_real_dir(dir) {
        return false;
    }
    if has_cachedir_tag(dir) || file_prefix_contains(&dir.join("README"), "Go build system") {
        return true;
    }
    let has_trim = is_real_file(&dir.join("trim.txt"));
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    let mut inspected_shards = 0usize;
    for entry in entries.flatten().take(VALIDATOR_SCAN_LIMIT) {
        if !entry.file_type().is_ok_and(|ft| ft.is_dir()) {
            continue;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !is_hex_dir_name(name_str, 2) {
            continue;
        }
        if has_trim {
            return true;
        }
        if inspected_shards < 16 {
            inspected_shards += 1;
            if fs::read_dir(entry.path()).is_ok_and(|shard| {
                shard.flatten().take(16).any(|item| {
                    item.file_type().is_ok_and(|ft| ft.is_file())
                        && item
                            .file_name()
                            .to_str()
                            .is_some_and(is_go_cache_entry_name)
                })
            }) {
                return true;
            }
        }
    }
    false
}

/// Yarn v1 stores versioned buckets (`v6/.tmp` or `v6/npm-*`) and Yarn Berry stores
/// locator archives (`*-npm-*.zip`, `*-patch-*.zip`, `*-builtin-*.zip`).
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn looks_like_yarn_cache(dir: &Path) -> bool {
    if !is_real_dir(dir) {
        return false;
    }
    if has_cachedir_tag(dir) {
        return true;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten().take(VALIDATOR_SCAN_LIMIT) {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let path = entry.path();
        if ft.is_dir() {
            if name_str.starts_with("npm-")
                && (is_real_file(&path.join(".yarn-metadata.json"))
                    || is_real_file(&path.join(".yarn-tarball.tgz")))
            {
                return true;
            }
            if name_str
                .strip_prefix('v')
                .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
                && (is_real_dir(&path.join(".tmp"))
                    || fs::read_dir(&path).is_ok_and(|sub| {
                        sub.flatten().take(VALIDATOR_SCAN_LIMIT).any(|child| {
                            child.file_type().is_ok_and(|cft| cft.is_dir())
                                && child
                                    .file_name()
                                    .to_str()
                                    .is_some_and(|n| n.starts_with("npm-"))
                        })
                    }))
            {
                return true;
            }
        } else if ft.is_file()
            && let Some(stem) = name_str.strip_suffix(".zip")
            && (stem.contains("-npm-") || stem.contains("-patch-") || stem.contains("-builtin-"))
        {
            return true;
        }
    }
    false
}

/// Only resolve `$RUSTUP_HOME/downloads` when the parent actually looks like a rustup home
/// (`settings.toml` or `toolchains`), so `RUSTUP_HOME=~` can never match `~/Downloads`.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn rustup_downloads_dir(rustup_home: &Path) -> Option<PathBuf> {
    if !is_real_dir(rustup_home) {
        return None;
    }
    if !is_real_file(&rustup_home.join("settings.toml"))
        && !is_real_dir(&rustup_home.join("toolchains"))
    {
        return None;
    }
    let downloads = rustup_home.join("downloads");
    is_real_dir(&downloads).then_some(downloads)
}

/// sccache shards local disk entries two hex nibbles deep (`<0..f>/<0..f>/<key>`).
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn looks_like_sccache_dir(dir: &Path) -> bool {
    if !is_real_dir(dir) {
        return false;
    }
    if has_cachedir_tag(dir) {
        return true;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten().take(VALIDATOR_SCAN_LIMIT) {
        if !entry.file_type().is_ok_and(|ft| ft.is_dir()) {
            continue;
        }
        let name = entry.file_name();
        if !name.to_str().is_some_and(|n| is_hex_dir_name(n, 1)) {
            continue;
        }
        if fs::read_dir(entry.path()).is_ok_and(|sub| {
            sub.flatten().take(32).any(|child| {
                child.file_type().is_ok_and(|ft| ft.is_dir())
                    && child
                        .file_name()
                        .to_str()
                        .is_some_and(|n| is_hex_dir_name(n, 1))
            })
        }) {
            return true;
        }
    }
    false
}

/// NuGet global-packages folders store `<pkg>/<version>/<pkg>.<version>.nupkg` (and `.nuspec`/`.nupkg.metadata`).
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn looks_like_nuget_packages(dir: &Path) -> bool {
    if !is_real_dir(dir) {
        return false;
    }
    if has_cachedir_tag(dir) {
        return true;
    }
    let Ok(packages) = fs::read_dir(dir) else {
        return false;
    };
    for pkg in packages.flatten().take(VALIDATOR_SCAN_LIMIT) {
        if !pkg.file_type().is_ok_and(|ft| ft.is_dir()) {
            continue;
        }
        let Ok(versions) = fs::read_dir(pkg.path()) else {
            continue;
        };
        for ver in versions.flatten().take(16) {
            if !ver.file_type().is_ok_and(|ft| ft.is_dir()) {
                continue;
            }
            if !ver
                .file_name()
                .to_str()
                .is_some_and(|n| n.bytes().next().is_some_and(|b| b.is_ascii_digit()))
            {
                continue;
            }
            if fs::read_dir(ver.path()).is_ok_and(|files| {
                files.flatten().take(32).any(|file| {
                    file.file_type().is_ok_and(|ft| ft.is_file())
                        && file.file_name().to_str().is_some_and(|n| {
                            let lower = n.to_ascii_lowercase();
                            lower.ends_with(".nupkg")
                                || lower.ends_with(".nuspec")
                                || lower.ends_with(".nupkg.metadata")
                                || lower.ends_with(".nupkg.sha512")
                        })
                })
            }) {
                return true;
            }
        }
    }
    false
}

/// pre-commit creates `db.db` alongside a `README` mentioning `pre-commit` and `repo*` folders.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn looks_like_pre_commit_home(dir: &Path) -> bool {
    if !is_real_dir(dir) {
        return false;
    }
    if has_cachedir_tag(dir) {
        return true;
    }
    if !is_real_file(&dir.join("db.db")) {
        return false;
    }
    if file_prefix_contains(&dir.join("README"), "pre-commit") {
        return true;
    }
    fs::read_dir(dir).is_ok_and(|entries| {
        entries.flatten().take(VALIDATOR_SCAN_LIMIT).any(|entry| {
            entry.file_type().is_ok_and(|ft| ft.is_dir())
                && entry
                    .file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with("repo") && n.len() > 4)
        })
    })
}

/// Deno stores module caches under `deps/https`, `deps/http`, `npm/registry.npmjs.org`,
/// `registries`, and `*_cache_v*` SQLite cache files.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn looks_like_deno_dir(dir: &Path) -> bool {
    if !is_real_dir(dir) {
        return false;
    }
    if has_cachedir_tag(dir)
        || is_real_dir(&dir.join("deps").join("https"))
        || is_real_dir(&dir.join("deps").join("http"))
        || is_real_dir(&dir.join("npm").join("registry.npmjs.org"))
        || is_real_dir(&dir.join("registries"))
    {
        return true;
    }
    fs::read_dir(dir).is_ok_and(|entries| {
        entries.flatten().take(VALIDATOR_SCAN_LIMIT).any(|entry| {
            entry.file_type().is_ok_and(|ft| ft.is_file())
                && entry.file_name().to_str().is_some_and(|n| {
                    n.starts_with("dep_analysis_cache_v")
                        || n.starts_with("v8_code_cache_v")
                        || n.starts_with("node_analysis_cache_v")
                })
        })
    })
}

/// Playwright stores browser revisions as `<browser>-<revision>` directories (e.g. `chromium-1148`).
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn looks_like_playwright_browsers(dir: &Path) -> bool {
    if !is_real_dir(dir) {
        return false;
    }
    if has_cachedir_tag(dir) {
        return true;
    }
    fs::read_dir(dir).is_ok_and(|entries| {
        entries.flatten().take(VALIDATOR_SCAN_LIMIT).any(|entry| {
            entry.file_type().is_ok_and(|ft| ft.is_dir())
                && entry.file_name().to_str().is_some_and(|name| {
                    PLAYWRIGHT_BROWSER_PREFIXES.iter().any(|prefix| {
                        name.strip_prefix(prefix).is_some_and(|rev| {
                            !rev.is_empty() && rev.bytes().all(|b| b.is_ascii_digit())
                        })
                    })
                })
        })
    })
}

/// Cypress stores versioned directories (`13.6.0/`) containing `Cypress.app`, `Cypress/`, or `binary_state.json`.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn looks_like_cypress_cache(dir: &Path) -> bool {
    if !is_real_dir(dir) {
        return false;
    }
    if has_cachedir_tag(dir) {
        return true;
    }
    fs::read_dir(dir).is_ok_and(|entries| {
        entries.flatten().take(VALIDATOR_SCAN_LIMIT).any(|entry| {
            if !entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                return false;
            }
            let Some(key) = entry
                .file_name()
                .to_str()
                .and_then(versions::parse_version_key)
            else {
                return false;
            };
            if key.nums.len() < 2 {
                return false;
            }
            let path = entry.path();
            is_real_dir(&path.join("Cypress.app"))
                || is_real_dir(&path.join("Cypress"))
                || is_real_file(&path.join("binary_state.json"))
        })
    })
}

fn file_prefix_contains(path: &Path, needle: &str) -> bool {
    if !is_real_file(path) {
        return false;
    }
    let Ok(file) = File::open(path) else {
        return false;
    };
    let mut buf = Vec::new();
    if file.take(MARKER_READ_LIMIT).read_to_end(&mut buf).is_err() {
        return false;
    }
    String::from_utf8_lossy(&buf).contains(needle)
}

fn is_hex_dir_name(name: &str, exact_len: usize) -> bool {
    name.len() == exact_len && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_go_cache_entry_name(name: &str) -> bool {
    name.strip_suffix("-a")
        .or_else(|| name.strip_suffix("-d"))
        .is_some_and(|hex| hex.len() >= 16 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

struct CacheMeta<'a> {
    title: &'a str,
    subtitle: &'a str,
    explanation: &'a str,
    command: Option<&'a str>,
}

fn emit_candidates(
    candidates: &[PathBuf],
    meta: CacheMeta<'_>,
    seen: &mut HashSet<PathBuf>,
    items: &mut Vec<DevItem>,
) {
    for candidate in candidates {
        if !is_real_dir(candidate) {
            continue;
        }
        let key = canonical_key(candidate);
        if !seen.insert(key) {
            continue;
        }

        let (safety, reclaimable) = if meta.command.is_some() {
            (DevSafety::Command, ReclaimableSize::NotApplicable)
        } else {
            (DevSafety::Safe, ReclaimableSize::Measuring)
        };

        let path_str = candidate.to_string_lossy().into_owned();
        items.push(DevItem {
            id: path_str.clone(),
            group: DevGroup::PackageCaches,
            kind: DevItemKind::PackageCache,
            title: meta.title.into(),
            subtitle: meta.subtitle.into(),
            explanation: meta.explanation.into(),
            path: Some(path_str),
            safety,
            command: meta.command.map(str::to_owned),
            allocated_bytes: scan::stored_size(candidate),
            reclaimable,
            modified: modified_secs(candidate),
            evidence: None,
        });
    }
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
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
            "storage-saver-caches-test-{}-{}-{}",
            label,
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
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
            now_secs: 1_700_000_000,
        }
    }

    #[test]
    fn detects_existing_command_and_safe_caches_with_dedup() {
        let home = make_temp_dir("detect");
        let pnpm_store = home.join("Library").join("pnpm").join("store");
        let cargo_reg = home.join(".cargo").join("registry");
        let uv_cache = home.join("Library").join("Caches").join("uv");
        let brew = home.join("Library").join("Caches").join("Homebrew");
        let npm = home.join(".npm").join("_cacache");
        let npx = home.join(".npm").join("_npx");
        let pip = home.join("Library").join("Caches").join("pip");
        let bun = home.join(".bun").join("install").join("cache");
        let gradle = home.join(".gradle").join("caches");
        let gomod = home.join("go").join("pkg").join("mod");
        let t3_updater = home.join("Library").join("Caches").join("t3code-updater");

        for dir in [
            &pnpm_store,
            &cargo_reg,
            &uv_cache,
            &brew,
            &npm,
            &npx,
            &pip,
            &bun,
            &gradle,
            &gomod,
            &t3_updater,
        ] {
            fs::create_dir_all(dir).unwrap();
        }

        let mut env = test_env(home.clone());
        env.xdg_cache_home = Some(home.join("Library").join("Caches"));
        env.xdg_data_home = Some(home.join("Library"));

        let overrides = CacheOverrides {
            pnpm_home: Some(home.join("Library").join("pnpm")),
            npm_config_cache: Some(home.join(".npm")),
            cargo_home: Some(home.join(".cargo")),
            uv_cache_dir: Some(uv_cache.clone()),
            bun_install: Some(home.join(".bun")),
            gradle_user_home: Some(home.join(".gradle")),
            gomodcache: Some(gomod.clone()),
            gopath: Some(home.join("go")),
            ..CacheOverrides::default()
        };

        let items = detect_caches_with(&env, &overrides);
        assert_eq!(items.len(), 11, "{items:?}");

        let pnpm = items.iter().find(|i| i.title == "pnpm store").unwrap();
        assert_eq!(pnpm.safety, DevSafety::Command);
        assert_eq!(pnpm.command.as_deref(), Some("pnpm store prune"));
        assert_eq!(pnpm.reclaimable, ReclaimableSize::NotApplicable);

        let brew_item = items
            .iter()
            .find(|i| i.title == "Homebrew downloads")
            .unwrap();
        assert_eq!(brew_item.safety, DevSafety::Command);
        assert_eq!(brew_item.command.as_deref(), Some("brew cleanup"));

        let cargo_item = items.iter().find(|i| i.title == "Cargo registry").unwrap();
        assert_eq!(cargo_item.safety, DevSafety::Safe);
        assert_eq!(cargo_item.reclaimable, ReclaimableSize::Measuring);
        assert!(cargo_item.command.is_none());

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn overrides_are_offered_only_with_evidence_of_a_cache() {
        let home = make_temp_dir("overrides");
        let npm = home.join("custom-npm");
        let uv = home.join("custom-uv");
        let go = home.join("custom-go");
        for dir in [&npm, &uv, &go] {
            fs::create_dir_all(dir.join("my-project")).unwrap();
        }
        let overrides = CacheOverrides {
            npm_config_cache: Some(npm.clone()),
            uv_cache_dir: Some(uv.clone()),
            gomodcache: Some(go.clone()),
            ..CacheOverrides::default()
        };
        let env = test_env(home.clone());
        let paths = || -> Vec<String> {
            detect_caches_with(&env, &overrides)
                .into_iter()
                .filter_map(|item| item.path)
                .collect()
        };
        let text = |path: &Path| path.to_string_lossy().into_owned();
        assert_eq!(paths(), Vec::<String>::new());

        fs::create_dir_all(npm.join("_cacache")).unwrap();
        fs::create_dir_all(uv.join("wheels-v5")).unwrap();
        fs::create_dir_all(go.join("cache").join("download")).unwrap();
        assert_eq!(paths(), [text(&npm.join("_cacache")), text(&uv), text(&go)]);

        fs::remove_dir_all(uv.join("wheels-v5")).unwrap();
        assert!(!paths().contains(&text(&uv)));
        fs::write(uv.join("CACHEDIR.TAG"), b"tag").unwrap();
        assert!(paths().contains(&text(&uv)));

        let _ = fs::remove_dir_all(&home);
    }

    #[cfg(unix)]
    #[test]
    fn ignores_symlinked_cache_directories() {
        use std::os::unix::fs::symlink;

        let home = make_temp_dir("symlink");
        let target = make_temp_dir("target");
        fs::create_dir_all(home.join(".cargo")).unwrap();
        symlink(&target, home.join(".cargo").join("registry")).unwrap();

        let items = detect_caches_with(&test_env(home.clone()), &CacheOverrides::default());
        assert!(items.is_empty(), "{items:?}");

        let _ = fs::remove_dir_all(&home);
        let _ = fs::remove_dir_all(&target);
    }

    #[test]
    fn go_build_cache_validator_requires_go_markers() {
        let root = make_temp_dir("val-gocache");
        let dir = root.join("go-build");
        fs::create_dir_all(dir.join("0a")).unwrap();
        fs::write(dir.join("README"), b"# Regular project README\n").unwrap();
        fs::write(dir.join("0a").join("notes.txt"), b"not cache").unwrap();
        assert!(!looks_like_go_build_cache(&dir));

        // Real Go build README matches.
        fs::write(
            dir.join("README"),
            b"This directory holds cached build artifacts from the Go build system.\n",
        )
        .unwrap();
        assert!(looks_like_go_build_cache(&dir));

        // Without README, trim.txt + 2-hex shard dir matches.
        fs::remove_file(dir.join("README")).unwrap();
        assert!(!looks_like_go_build_cache(&dir));
        fs::write(dir.join("trim.txt"), b"1700000000").unwrap();
        assert!(looks_like_go_build_cache(&dir));

        // Without trim.txt, a hex action/data entry inside a shard matches.
        fs::remove_file(dir.join("trim.txt")).unwrap();
        assert!(!looks_like_go_build_cache(&dir));
        fs::write(
            dir.join("0a").join("0123456789abcdef0123456789abcdef-a"),
            b"",
        )
        .unwrap();
        assert!(looks_like_go_build_cache(&dir));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn yarn_cache_validator_handles_v1_berry_and_rejects_unrelated_dirs() {
        let root = make_temp_dir("val-yarn");

        // Unrelated v1 folder and unrelated zip must not match.
        let bogus = root.join("bogus");
        fs::create_dir_all(bogus.join("v6").join("notes")).unwrap();
        fs::create_dir_all(bogus.join("npm-my-app")).unwrap();
        fs::write(bogus.join("archive.zip"), b"zip").unwrap();
        assert!(!looks_like_yarn_cache(&bogus));

        // Yarn v1 top-level (`v6/.tmp`).
        let v1_root = root.join("yarn-v1");
        fs::create_dir_all(v1_root.join("v6").join(".tmp")).unwrap();
        assert!(looks_like_yarn_cache(&v1_root));

        // Yarn v1 versioned dir directly (`npm-pkg/.yarn-metadata.json`).
        let v1_inner = root.join("yarn-v1-inner");
        fs::create_dir_all(v1_inner.join("npm-lodash-4.17.21")).unwrap();
        fs::write(
            v1_inner
                .join("npm-lodash-4.17.21")
                .join(".yarn-metadata.json"),
            b"{}",
        )
        .unwrap();
        assert!(looks_like_yarn_cache(&v1_inner));

        // Yarn Berry cache (`*-npm-*.zip`).
        let berry = root.join("yarn-berry");
        fs::create_dir_all(&berry).unwrap();
        fs::write(berry.join("lodash-npm-4.17.21-6382451519.zip"), b"zip").unwrap();
        assert!(looks_like_yarn_cache(&berry));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rustup_downloads_validator_never_matches_plain_home_downloads() {
        let root = make_temp_dir("val-rustup");
        let fake_home = root.join("home");
        fs::create_dir_all(fake_home.join("downloads")).unwrap();
        assert_eq!(rustup_downloads_dir(&fake_home), None);

        // With `settings.toml` or `toolchains`, `downloads` is accepted.
        fs::write(fake_home.join("settings.toml"), b"version = \"12\"\n").unwrap();
        assert_eq!(
            rustup_downloads_dir(&fake_home),
            Some(fake_home.join("downloads"))
        );

        fs::remove_file(fake_home.join("settings.toml")).unwrap();
        fs::create_dir_all(fake_home.join("toolchains")).unwrap();
        assert_eq!(
            rustup_downloads_dir(&fake_home),
            Some(fake_home.join("downloads"))
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sccache_and_nuget_validators_require_expected_structure() {
        let root = make_temp_dir("val-sccache-nuget");

        let sc = root.join("sccache");
        fs::create_dir_all(sc.join("a").join("docs")).unwrap();
        fs::create_dir_all(sc.join("g").join("h")).unwrap();
        assert!(!looks_like_sccache_dir(&sc));
        fs::create_dir_all(sc.join("a").join("f")).unwrap();
        assert!(looks_like_sccache_dir(&sc));

        let nuget = root.join("nuget");
        fs::create_dir_all(nuget.join("newtonsoft.json").join("13.0.3")).unwrap();
        fs::write(
            nuget
                .join("newtonsoft.json")
                .join("13.0.3")
                .join("README.txt"),
            b"hi",
        )
        .unwrap();
        assert!(!looks_like_nuget_packages(&nuget));
        fs::write(
            nuget
                .join("newtonsoft.json")
                .join("13.0.3")
                .join("newtonsoft.json.13.0.3.nupkg"),
            b"pkg",
        )
        .unwrap();
        assert!(looks_like_nuget_packages(&nuget));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn pre_commit_and_deno_validators_require_specific_markers() {
        let root = make_temp_dir("val-precommit-deno");

        let pc = root.join("pre-commit");
        fs::create_dir_all(&pc).unwrap();
        fs::write(pc.join("db.db"), b"sqlite").unwrap();
        assert!(!looks_like_pre_commit_home(&pc));
        fs::create_dir_all(pc.join("repo1a2b3c")).unwrap();
        assert!(looks_like_pre_commit_home(&pc));
        fs::remove_dir_all(pc.join("repo1a2b3c")).unwrap();
        fs::write(
            pc.join("README"),
            b"This directory is maintained by pre-commit.\n",
        )
        .unwrap();
        assert!(looks_like_pre_commit_home(&pc));

        let deno = root.join("deno");
        fs::create_dir_all(deno.join("deps").join("other")).unwrap();
        fs::create_dir_all(deno.join("gen")).unwrap();
        assert!(!looks_like_deno_dir(&deno));
        fs::create_dir_all(deno.join("deps").join("https")).unwrap();
        assert!(looks_like_deno_dir(&deno));
        fs::remove_dir_all(deno.join("deps")).unwrap();
        fs::write(deno.join("dep_analysis_cache_v2"), b"db").unwrap();
        assert!(looks_like_deno_dir(&deno));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn playwright_and_cypress_validators_check_revisions_and_payloads() {
        let root = make_temp_dir("val-browsers");

        let pw = root.join("ms-playwright");
        fs::create_dir_all(pw.join("chromium-notes")).unwrap();
        fs::create_dir_all(pw.join("chromium-")).unwrap();
        assert!(!looks_like_playwright_browsers(&pw));
        fs::create_dir_all(pw.join("chromium-1148")).unwrap();
        assert!(looks_like_playwright_browsers(&pw));

        let cy = root.join("cypress");
        fs::create_dir_all(cy.join("13.6.0")).unwrap();
        fs::create_dir_all(cy.join("1")).unwrap();
        fs::write(cy.join("1").join("binary_state.json"), b"{}").unwrap();
        assert!(!looks_like_cypress_cache(&cy));
        fs::write(cy.join("13.6.0").join("binary_state.json"), b"{}").unwrap();
        assert!(looks_like_cypress_cache(&cy));

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn new_validators_reject_symlinks() {
        use std::os::unix::fs::symlink;

        let root = make_temp_dir("val-symlinks");
        let target = root.join("real-cache");
        fs::create_dir_all(&target).unwrap();
        fs::write(
            target.join("CACHEDIR.TAG"),
            b"Signature: 8a477f597d28d172789f06886806bc55",
        )
        .unwrap();
        let link = root.join("linked-cache");
        symlink(&target, &link).unwrap();

        assert!(!looks_like_go_build_cache(&link));
        assert!(!looks_like_yarn_cache(&link));
        assert!(!looks_like_sccache_dir(&link));
        assert!(!looks_like_nuget_packages(&link));
        assert!(!looks_like_pre_commit_home(&link));
        assert!(!looks_like_deno_dir(&link));
        assert!(!looks_like_playwright_browsers(&link));
        assert!(!looks_like_cypress_cache(&link));

        let rustup = root.join("rustup");
        fs::create_dir_all(&rustup).unwrap();
        fs::write(rustup.join("settings.toml"), b"").unwrap();
        symlink(&target, rustup.join("downloads")).unwrap();
        assert_eq!(rustup_downloads_dir(&rustup), None);

        let _ = fs::remove_dir_all(&root);
    }
}
