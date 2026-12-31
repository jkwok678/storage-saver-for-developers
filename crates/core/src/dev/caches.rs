//! Package manager and developer tool cache discovery.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

#[cfg(windows)]
use crate::platform;
use crate::scan;

use super::types::{
    DevEnv, DevEvidence, DevGroup, DevItem, DevItemKind, DevSafety, ReclaimableSize,
};
use super::versions;
use super::{jetbrains, local_models, toolchains};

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
    pub(crate) gocache: Option<PathBuf>,
    pub(crate) yarn_cache_folder: Option<PathBuf>,
    pub(crate) rustup_home: Option<PathBuf>,
    pub(crate) sccache_dir: Option<PathBuf>,
    pub(crate) nuget_packages: Option<PathBuf>,
    pub(crate) pre_commit_home: Option<PathBuf>,
    pub(crate) deno_dir: Option<PathBuf>,
    pub(crate) playwright_browsers_path: Option<PathBuf>,
    pub(crate) cypress_cache_folder: Option<PathBuf>,
    pub(crate) android_user_home: Option<PathBuf>,
    pub(crate) pub_cache: Option<PathBuf>,
    pub(crate) hf_home: Option<PathBuf>,
    pub(crate) hf_hub_cache: Option<PathBuf>,
    pub(crate) ollama_models: Option<PathBuf>,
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
            android_user_home: env_path("ANDROID_USER_HOME"),
            pub_cache: env_path("PUB_CACHE"),
            hf_home: env_path("HF_HOME"),
            hf_hub_cache: env_path("HF_HUB_CACHE").or_else(|| env_path("HUGGINGFACE_HUB_CACHE")),
            ollama_models: env_path("OLLAMA_MODELS"),
        }
    }
}

pub(crate) fn detect_caches_with(env: &DevEnv, overrides: &CacheOverrides) -> Vec<DevItem> {
    let mut seen = HashSet::new();
    let mut items = Vec::new();

    for spec in cache_specs(env, overrides) {
        let safety = spec.safety();
        for path in spec.candidates {
            push_cache_item(
                CacheItem {
                    path,
                    title: spec.title.into(),
                    subtitle: spec.subtitle.into(),
                    explanation: spec.explanation,
                    safety,
                    command: spec.command.map(str::to_owned),
                    owner: spec.owner,
                },
                &mut seen,
                &mut items,
            );
        }
    }

    emit_cypress_versions(&cypress_cache_roots(env, overrides), &mut seen, &mut items);

    items
}

pub(super) struct CacheClassification {
    pub(super) safety: DevSafety,
    pub(super) owner: Option<&'static str>,
    pub(super) reason: String,
    pub(super) command: Option<String>,
}

/// Classify a resolved path against every known package, compiler, and browser cache
/// (including validated env overrides and Cypress version retention).
pub(super) fn classify_cache_path(
    resolved: &Path,
    env: &DevEnv,
    overrides: &CacheOverrides,
) -> Option<CacheClassification> {
    let key = canonical_key(resolved);

    // Command caches appear ahead of safe caches in `cache_specs`, so nested command caches
    // (such as `~/Library/Caches/Homebrew`) always match before broader safe folders.
    let specs = cache_specs(env, overrides);
    for spec in &specs {
        if spec
            .candidates
            .iter()
            .any(|candidate| key.starts_with(canonical_key(candidate)))
        {
            return Some(CacheClassification {
                safety: spec.safety(),
                owner: spec.owner,
                reason: spec.explanation.to_owned(),
                command: spec.command.map(str::to_owned),
            });
        }
    }

    // Check Cypress roots before generic `~/Library/Caches` fallback so current versions
    // remain `Review` rather than being downgraded to a generic safe user cache.
    for root in cypress_cache_roots(env, overrides) {
        let root_key = canonical_key(&root);
        if key == root_key {
            return Some(CacheClassification {
                safety: DevSafety::Review,
                owner: None,
                reason: "Cypress binary cache; older versions can be removed individually, while removing the whole folder removes the current version too.".into(),
                command: None,
            });
        }
        if key.starts_with(&root_key) {
            for version in cypress_root_versions(&root) {
                let ver_key = canonical_key(&version.path);
                if key == ver_key || key.starts_with(&ver_key) {
                    return Some(if version.superseded {
                        CacheClassification {
                            safety: DevSafety::Safe,
                            owner: None,
                            reason: "Older Cypress binary; newest version is kept.".into(),
                            command: None,
                        }
                    } else {
                        CacheClassification {
                            safety: DevSafety::Review,
                            owner: None,
                            reason:
                                "Current Cypress binary; re-downloaded automatically if removed."
                                    .into(),
                            command: None,
                        }
                    });
                }
            }
            return Some(CacheClassification {
                safety: DevSafety::Review,
                owner: None,
                reason: "Cypress binary cache; review before removing.".into(),
                command: None,
            });
        }
    }

    // Broader fallback roots under `home` that `explain` has always recognized.
    if let Some(home) = env.home.as_deref() {
        const FALLBACK_SAFE_ROOTS: &[(&[&str], &str)] = &[
            (
                &[".npm"],
                "npm cache; packages are downloaded again when needed",
            ),
            (
                &["Library", "Caches"],
                "macOS user cache; rebuilt automatically when needed",
            ),
        ];
        for (parts, reason) in FALLBACK_SAFE_ROOTS {
            let mut target = home.to_path_buf();
            for p in *parts {
                target.push(p);
            }
            let target_key = canonical_key(&target);
            if !key.starts_with(&target_key) {
                continue;
            }
            // A broad folder is only as safe as what is in it.
            let holds = |dirs: &[PathBuf]| {
                dirs.iter()
                    .any(|dir| is_real_dir(dir) && canonical_key(dir).starts_with(&key))
            };
            let review = specs
                .iter()
                .find(|spec| spec.review && holds(&spec.candidates))
                .map(|spec| (spec.title, spec.explanation))
                .or_else(|| {
                    holds(&jetbrains::roots(env))
                        .then_some(("JetBrains caches", jetbrains::EXPLANATION))
                });
            return Some(match review {
                Some((title, explanation)) => CacheClassification {
                    safety: DevSafety::Review,
                    owner: None,
                    reason: format!("Contains the {title}. {explanation}"),
                    command: None,
                },
                None => CacheClassification {
                    safety: DevSafety::Safe,
                    owner: None,
                    reason: (*reason).to_owned(),
                    command: None,
                },
            });
        }
    }

    None
}

/// One known cache. Safe to delete unless it names a `command` or asks for `review`.
#[derive(Default)]
pub(super) struct CacheSpec {
    pub(super) title: &'static str,
    pub(super) subtitle: &'static str,
    pub(super) explanation: &'static str,
    pub(super) command: Option<&'static str>,
    pub(super) review: bool,
    pub(super) owner: Option<&'static str>,
    pub(super) candidates: Vec<PathBuf>,
}

impl CacheSpec {
    fn safety(&self) -> DevSafety {
        if self.command.is_some() {
            DevSafety::Command
        } else if self.review {
            DevSafety::Review
        } else {
            DevSafety::Safe
        }
    }
}

fn cache_specs(env: &DevEnv, overrides: &CacheOverrides) -> Vec<CacheSpec> {
    let mut specs = Vec::new();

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
    specs.push(CacheSpec {
        title: "pnpm store",
        subtitle: "Shared by your projects",
        explanation: "Let pnpm remove only the packages no project uses.",
        command: Some("pnpm store prune"),
        candidates: pnpm_candidates,
        ..CacheSpec::default()
    });

    if let Some(home) = &env.home {
        specs.push(CacheSpec {
            title: "Homebrew downloads",
            subtitle: "Old installers",
            explanation: "Let Homebrew decide which downloaded bottles and casks are out of date.",
            command: Some("brew cleanup"),
            candidates: vec![home.join("Library").join("Caches").join("Homebrew")],
            ..CacheSpec::default()
        });

        specs.push(CacheSpec {
            title: "Conda package cache",
            subtitle: "Shared across environments",
            explanation: "Hard-linked into Conda and Mamba environments. Let Conda remove unused package tarballs and caches.",
            command: Some("conda clean --all"),
            candidates: vec![
                home.join(".conda").join("pkgs"),
                home.join("miniconda3").join("pkgs"),
                home.join("anaconda3").join("pkgs"),
                home.join("miniforge3").join("pkgs"),
                home.join("mambaforge").join("pkgs"),
            ],
            ..CacheSpec::default()
        });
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
    specs.push(CacheSpec {
        title: "npm cache",
        subtitle: "Downloaded again when needed",
        explanation: "Cached tarballs from npm installs. npm downloads packages again when needed.",
        candidates: npm_candidates,
        ..CacheSpec::default()
    });

    if let Some(home) = &env.home {
        specs.push(CacheSpec {
            title: "npx cache",
            subtitle: "Temporary CLI packages",
            explanation: "Cached packages downloaded for one-off npx commands. They are downloaded again when run.",
            candidates: vec![home.join(".npm").join("_npx")],
            ..CacheSpec::default()
        });
    }

    let mut cargo_candidates = Vec::new();
    if let Some(cargo_home) = &overrides.cargo_home {
        cargo_candidates.push(cargo_home.join("registry"));
    }
    if let Some(home) = &env.home {
        cargo_candidates.push(home.join(".cargo").join("registry"));
    }
    specs.push(CacheSpec {
        title: "Cargo registry",
        subtitle: "Downloaded again when needed",
        explanation: "Downloaded crate sources and archives. Cargo fetches them again when needed.",
        candidates: cargo_candidates,
        ..CacheSpec::default()
    });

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
    specs.push(CacheSpec {
        title: "uv cache",
        subtitle: "Downloaded again when needed",
        explanation: "Cached Python packages and wheels downloaded by uv. They are downloaded again when needed.",
        candidates: uv_candidates,
        ..CacheSpec::default()
    });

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
    specs.push(CacheSpec {
        title: "pip cache",
        subtitle: "Downloaded again when needed",
        explanation: "Cached Python packages and wheels downloaded by pip. They are downloaded again when needed.",
        candidates: pip_candidates,
        ..CacheSpec::default()
    });

    let mut bun_candidates = Vec::new();
    if let Some(bun_install) = &overrides.bun_install {
        bun_candidates.push(bun_install.join("install").join("cache"));
    }
    if let Some(home) = &env.home {
        bun_candidates.push(home.join(".bun").join("install").join("cache"));
    }
    specs.push(CacheSpec {
        title: "Bun cache",
        subtitle: "Downloaded again when needed",
        explanation: "Cached packages downloaded by Bun. They are downloaded again when needed.",
        candidates: bun_candidates,
        ..CacheSpec::default()
    });

    let mut gradle_candidates = Vec::new();
    if let Some(gradle_home) = &overrides.gradle_user_home {
        gradle_candidates.push(gradle_home.join("caches"));
    }
    if let Some(home) = &env.home {
        gradle_candidates.push(home.join(".gradle").join("caches"));
    }
    specs.push(CacheSpec {
        title: "Gradle caches",
        subtitle: "Downloaded again when needed",
        explanation: "Downloaded Gradle artifacts and build caches. Gradle downloads or rebuilds them when needed.",
        candidates: gradle_candidates,
        ..CacheSpec::default()
    });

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
    specs.push(CacheSpec {
        title: "Go module cache",
        subtitle: "Downloaded again when needed",
        explanation: "Downloaded Go module sources. Go fetches them again when needed.",
        candidates: go_candidates,
        ..CacheSpec::default()
    });

    let mut t3_updater_candidates = Vec::new();
    if let Some(home) = &env.home {
        t3_updater_candidates.push(home.join("Library").join("Caches").join("t3code-updater"));
    }
    if let Some(local_app_data) = &env.local_app_data {
        t3_updater_candidates.push(local_app_data.join("t3code-updater"));
    }
    specs.push(CacheSpec {
        title: "T3 Code updater",
        subtitle: "Downloaded updates",
        explanation:
            "Cached T3 Code update installers. They are downloaded again if an update is needed.",
        candidates: t3_updater_candidates,
        ..CacheSpec::default()
    });

    let mut go_build_candidates = Vec::new();
    if let Some(gocache) = &overrides.gocache
        && looks_like_go_build_cache(gocache)
    {
        go_build_candidates.push(gocache.clone());
    }
    if let Some(home) = &env.home {
        go_build_candidates.push(home.join("Library").join("Caches").join("go-build"));
    }
    if let Some(xdg_cache) = &env.xdg_cache_home {
        go_build_candidates.push(xdg_cache.join("go-build"));
    }
    if let Some(local_app_data) = &env.local_app_data {
        go_build_candidates.push(local_app_data.join("go-build"));
    }
    specs.push(CacheSpec {
        title: "Go build cache",
        subtitle: "Rebuilt automatically when needed",
        explanation:
            "Cached build artifacts from the Go compiler. Go rebuilds them automatically when needed.",
        candidates: go_build_candidates,
        ..CacheSpec::default()
    });

    let mut yarn_candidates = Vec::new();
    if let Some(yarn_cache) = &overrides.yarn_cache_folder
        && looks_like_yarn_cache(yarn_cache)
    {
        yarn_candidates.push(yarn_cache.clone());
    }
    if let Some(home) = &env.home {
        yarn_candidates.push(home.join("Library").join("Caches").join("Yarn"));
    }
    if let Some(xdg_cache) = &env.xdg_cache_home {
        yarn_candidates.push(xdg_cache.join("yarn"));
    }
    if let Some(local_app_data) = &env.local_app_data {
        yarn_candidates.push(local_app_data.join("Yarn").join("Cache"));
    }
    specs.push(CacheSpec {
        title: "Yarn cache",
        subtitle: "Downloaded again when needed",
        explanation: "Cached packages downloaded by Yarn. Yarn fetches them again when needed.",
        candidates: yarn_candidates,
        ..CacheSpec::default()
    });

    if let Some(home) = &env.home {
        specs.push(CacheSpec {
            title: "Yarn Berry cache",
            subtitle: "Downloaded again when needed",
            explanation:
                "Global Yarn Berry package cache. Yarn downloads packages again when needed.",
            candidates: vec![home.join(".yarn").join("berry").join("cache")],
            ..CacheSpec::default()
        });
    }

    let mut cargo_git_candidates = Vec::new();
    // `git` is also where people keep their repositories, so `CARGO_HOME=~` must not match it.
    if let Some(cargo_home) = &overrides.cargo_home
        && is_real_dir(&cargo_home.join("git").join("db"))
    {
        cargo_git_candidates.push(cargo_home.join("git"));
    }
    if let Some(home) = &env.home {
        cargo_git_candidates.push(home.join(".cargo").join("git"));
    }
    specs.push(CacheSpec {
        title: "Cargo git cache",
        subtitle: "Downloaded again when needed",
        explanation: "Cached Git repositories and checkouts for Cargo dependencies. Cargo fetches them again when needed.",
        candidates: cargo_git_candidates,
        ..CacheSpec::default()
    });

    let mut rustup_download_candidates = Vec::new();
    if let Some(rustup_home) = &overrides.rustup_home
        && let Some(downloads) = rustup_downloads_dir(rustup_home)
    {
        rustup_download_candidates.push(downloads);
    }
    if let Some(home) = &env.home {
        rustup_download_candidates.push(home.join(".rustup").join("downloads"));
    }
    specs.push(CacheSpec {
        title: "Rustup downloads",
        subtitle: "Downloaded toolchain archives",
        explanation:
            "Cached Rust toolchain download archives. Installed toolchains are kept untouched.",
        candidates: rustup_download_candidates,
        ..CacheSpec::default()
    });

    let mut sccache_candidates = Vec::new();
    if let Some(sccache_dir) = &overrides.sccache_dir
        && looks_like_sccache_dir(sccache_dir)
    {
        sccache_candidates.push(sccache_dir.clone());
    }
    if let Some(home) = &env.home {
        sccache_candidates.push(home.join("Library").join("Caches").join("Mozilla.sccache"));
    }
    if let Some(xdg_cache) = &env.xdg_cache_home {
        sccache_candidates.push(xdg_cache.join("sccache"));
    }
    if let Some(local_app_data) = &env.local_app_data {
        sccache_candidates.push(local_app_data.join("Mozilla").join("sccache"));
    }
    specs.push(CacheSpec {
        title: "sccache",
        subtitle: "Rebuilt automatically when needed",
        explanation:
            "Shared compilation cache from sccache. Future builds repopulate it automatically.",
        candidates: sccache_candidates,
        ..CacheSpec::default()
    });

    if let Some(home) = &env.home {
        specs.push(CacheSpec {
            title: "Maven repository",
            subtitle: "May hold your own builds",
            explanation: "Downloaded Maven dependencies, plus anything you added with `mvn install`. Maven cannot download those again.",
            review: true,
            candidates: vec![home.join(".m2").join("repository")],
            ..CacheSpec::default()
        });
    }

    let mut nuget_candidates = Vec::new();
    if let Some(nuget_packages) = &overrides.nuget_packages
        && looks_like_nuget_packages(nuget_packages)
    {
        nuget_candidates.push(nuget_packages.clone());
    }
    if let Some(home) = &env.home {
        nuget_candidates.push(home.join(".nuget").join("packages"));
    }
    specs.push(CacheSpec {
        title: "NuGet packages",
        subtitle: "Downloaded again when needed",
        explanation: "Global NuGet package cache. .NET restores packages again on the next build.",
        candidates: nuget_candidates,
        ..CacheSpec::default()
    });

    let mut poetry_candidates = Vec::new();
    if let Some(home) = &env.home {
        poetry_candidates.push(home.join("Library").join("Caches").join("pypoetry"));
    }
    if let Some(xdg_cache) = &env.xdg_cache_home {
        poetry_candidates.push(xdg_cache.join("pypoetry"));
    }
    if let Some(local_app_data) = &env.local_app_data {
        poetry_candidates.push(local_app_data.join("pypoetry").join("Cache"));
    }
    specs.push(CacheSpec {
        title: "Poetry cache",
        subtitle: "Downloaded again when needed",
        explanation: "Cached Python packages and wheels downloaded by Poetry. They are downloaded again when needed.",
        candidates: poetry_candidates,
        ..CacheSpec::default()
    });

    let mut pre_commit_candidates = Vec::new();
    if let Some(pre_commit_home) = &overrides.pre_commit_home
        && looks_like_pre_commit_home(pre_commit_home)
    {
        pre_commit_candidates.push(pre_commit_home.clone());
    }
    if let Some(home) = &env.home {
        pre_commit_candidates.push(home.join(".cache").join("pre-commit"));
    }
    if let Some(xdg_cache) = &env.xdg_cache_home {
        pre_commit_candidates.push(xdg_cache.join("pre-commit"));
    }
    if let Some(local_app_data) = &env.local_app_data {
        pre_commit_candidates.push(local_app_data.join("pre-commit"));
    }
    specs.push(CacheSpec {
        title: "pre-commit cache",
        subtitle: "Rebuilt automatically when needed",
        explanation:
            "Cached Git hook environments created by pre-commit. They are recreated on the next commit.",
        candidates: pre_commit_candidates,
        ..CacheSpec::default()
    });

    let mut deno_candidates = Vec::new();
    if let Some(deno_dir) = &overrides.deno_dir
        && looks_like_deno_dir(deno_dir)
    {
        deno_candidates.push(deno_dir.clone());
    }
    if let Some(home) = &env.home {
        deno_candidates.push(home.join("Library").join("Caches").join("deno"));
    }
    if let Some(xdg_cache) = &env.xdg_cache_home {
        deno_candidates.push(xdg_cache.join("deno"));
    }
    if let Some(local_app_data) = &env.local_app_data {
        deno_candidates.push(local_app_data.join("deno"));
    }
    let deno_storage = deno_candidates.iter().any(|dir| holds_deno_storage(dir));
    specs.push(CacheSpec {
        title: "Deno cache",
        subtitle: if deno_storage {
            "Holds local databases"
        } else {
            "Downloaded again when needed"
        },
        explanation: if deno_storage {
            "Also holds Deno KV databases and localStorage from your scripts, which cannot be downloaded again."
        } else {
            "Cached remote modules, npm packages, and compiled code from Deno. Deno fetches them again when needed."
        },
        review: deno_storage,
        candidates: deno_candidates,
        ..CacheSpec::default()
    });

    let mut playwright_candidates = Vec::new();
    if let Some(playwright_dir) = &overrides.playwright_browsers_path
        && looks_like_playwright_browsers(playwright_dir)
    {
        playwright_candidates.push(playwright_dir.clone());
    }
    if let Some(home) = &env.home {
        playwright_candidates.push(home.join("Library").join("Caches").join("ms-playwright"));
    }
    if let Some(xdg_cache) = &env.xdg_cache_home {
        playwright_candidates.push(xdg_cache.join("ms-playwright"));
    }
    if let Some(local_app_data) = &env.local_app_data {
        playwright_candidates.push(local_app_data.join("ms-playwright"));
    }
    specs.push(CacheSpec {
        title: "Playwright browsers",
        subtitle: "Downloaded browser binaries",
        explanation: "Cached Chromium, Firefox, and WebKit binaries for Playwright. Reinstall anytime with `npx playwright install`.",
        candidates: playwright_candidates,
        ..CacheSpec::default()
    });

    let mut puppeteer_candidates = Vec::new();
    if let Some(home) = &env.home {
        puppeteer_candidates.push(home.join(".cache").join("puppeteer"));
    }
    if let Some(xdg_cache) = &env.xdg_cache_home {
        puppeteer_candidates.push(xdg_cache.join("puppeteer"));
    }
    specs.push(CacheSpec {
        title: "Puppeteer cache",
        subtitle: "Downloaded browser binaries",
        explanation:
            "Cached browser binaries downloaded by Puppeteer. They are downloaded again when needed.",
        candidates: puppeteer_candidates,
        ..CacheSpec::default()
    });

    let mut electron_candidates = Vec::new();
    if let Some(home) = &env.home {
        electron_candidates.push(home.join("Library").join("Caches").join("electron"));
    }
    if let Some(xdg_cache) = &env.xdg_cache_home {
        electron_candidates.push(xdg_cache.join("electron"));
    }
    if let Some(local_app_data) = &env.local_app_data {
        electron_candidates.push(local_app_data.join("electron").join("Cache"));
    }
    specs.push(CacheSpec {
        title: "Electron cache",
        subtitle: "Downloaded Electron binaries",
        explanation: "Cached Electron runtime archives. They are downloaded again when needed.",
        candidates: electron_candidates,
        ..CacheSpec::default()
    });

    let mut electron_builder_candidates = Vec::new();
    if let Some(home) = &env.home {
        electron_builder_candidates
            .push(home.join("Library").join("Caches").join("electron-builder"));
    }
    if let Some(xdg_cache) = &env.xdg_cache_home {
        electron_builder_candidates.push(xdg_cache.join("electron-builder"));
    }
    if let Some(local_app_data) = &env.local_app_data {
        electron_builder_candidates.push(local_app_data.join("electron-builder").join("Cache"));
    }
    specs.push(CacheSpec {
        title: "electron-builder cache",
        subtitle: "Downloaded packaging tools",
        explanation: "Cached code-signing and packaging binaries downloaded by electron-builder. They are downloaded again when needed.",
        candidates: electron_builder_candidates,
        ..CacheSpec::default()
    });

    specs.extend(toolchains::cache_specs(env, overrides));
    specs.extend(local_models::cache_specs(env, overrides));
    specs
}

fn cypress_cache_roots(env: &DevEnv, overrides: &CacheOverrides) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(cypress_dir) = &overrides.cypress_cache_folder
        && looks_like_cypress_cache(cypress_dir)
    {
        roots.push(cypress_dir.clone());
    }
    if let Some(home) = &env.home {
        roots.push(home.join("Library").join("Caches").join("Cypress"));
    }
    if let Some(xdg_cache) = &env.xdg_cache_home {
        roots.push(xdg_cache.join("Cypress"));
    }
    if let Some(local_app_data) = &env.local_app_data {
        roots.push(local_app_data.join("Cypress").join("Cache"));
    }
    roots
}

/// Deno keeps the default `Deno.openKv()` database and `localStorage` of each script in its cache
/// folder, under `location_data`.
pub(super) fn holds_deno_storage(dir: &Path) -> bool {
    match fs::read_dir(dir.join("location_data")) {
        Ok(mut entries) => entries.next().is_some(),
        // When in doubt, keep it.
        Err(err) => !matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory),
    }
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

struct CypressVersion {
    path: PathBuf,
    name: String,
    mtime: Option<u64>,
    superseded: bool,
}

fn cypress_root_versions(root: &Path) -> Vec<CypressVersion> {
    if !is_real_dir(root) {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };

    let mut versions_found: Vec<(PathBuf, String, versions::VersionKey, Option<u64>)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !is_real_dir(&path) {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.is_empty() || name.starts_with('.') {
            continue;
        }
        let Some(key) = versions::parse_version_key(name) else {
            continue;
        };
        if key.nums.len() < 2 {
            continue;
        }
        let mtime = modified_secs(&path).max(modified_secs(&path.join("binary_state.json")));
        let name = name.to_owned();
        versions_found.push((path, name, key, mtime));
    }
    if versions_found.is_empty() {
        return Vec::new();
    }

    let max_mtime = versions_found.iter().filter_map(|(_, _, _, m)| *m).max();
    let max_ver = versions_found.iter().map(|(_, _, k, _)| k).max().cloned();

    versions_found.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.1.cmp(&b.1)));
    let total = versions_found.len();

    versions_found
        .into_iter()
        .map(|(path, name, key, mtime)| {
            // Keep both the newest-by-mtime and highest-by-version entries as Review;
            // only strictly superseded versions are marked Safe.
            let superseded = total >= 2
                && max_mtime.is_some_and(|newest| mtime.is_some_and(|m| m < newest))
                && max_ver.as_ref().is_some_and(|highest| &key < highest);
            CypressVersion {
                path,
                name,
                mtime,
                superseded,
            }
        })
        .collect()
}

fn emit_cypress_versions(roots: &[PathBuf], seen: &mut HashSet<PathBuf>, items: &mut Vec<DevItem>) {
    let mut seen_roots = HashSet::new();
    for root in roots {
        if !is_real_dir(root) {
            continue;
        }
        let root_key = canonical_key(root);
        if !seen_roots.insert(root_key) {
            continue;
        }

        for version in cypress_root_versions(root) {
            let entry_key = canonical_key(&version.path);
            if !seen.insert(entry_key) {
                continue;
            }

            let (safety, subtitle, explanation) = if version.superseded {
                (
                    DevSafety::Safe,
                    "Old version",
                    "Older Cypress binary; newest version is kept.",
                )
            } else {
                (
                    DevSafety::Review,
                    "Current version",
                    "Current Cypress binary; re-downloaded automatically if removed.",
                )
            };

            let path_str = version.path.to_string_lossy().into_owned();
            items.push(DevItem {
                id: path_str.clone(),
                group: DevGroup::PackageCaches,
                kind: DevItemKind::PackageCache,
                title: format!("Cypress {}", version.name),
                subtitle: subtitle.into(),
                explanation: explanation.into(),
                path: Some(path_str),
                safety,
                command: None,
                allocated_bytes: scan::stored_size(&version.path),
                reclaimable: ReclaimableSize::Measuring,
                modified: version.mtime,
                evidence: None,
            });
        }
    }
}

pub(super) struct CacheItem {
    pub(super) path: PathBuf,
    pub(super) title: String,
    pub(super) subtitle: String,
    pub(super) explanation: &'static str,
    pub(super) safety: DevSafety,
    pub(super) command: Option<String>,
    pub(super) owner: Option<&'static str>,
}

/// Add a cache folder that exists, is not a link, and was not added before.
pub(super) fn push_cache_item(
    cache: CacheItem,
    seen: &mut HashSet<PathBuf>,
    items: &mut Vec<DevItem>,
) {
    if !is_real_dir(&cache.path) || !seen.insert(canonical_key(&cache.path)) {
        return;
    }
    let path = cache.path.to_string_lossy().into_owned();
    items.push(DevItem {
        id: path.clone(),
        group: match cache.owner {
            Some("huggingface" | "ollama") => DevGroup::AiTools,
            _ => DevGroup::PackageCaches,
        },
        kind: DevItemKind::PackageCache,
        title: cache.title,
        subtitle: cache.subtitle,
        explanation: cache.explanation.into(),
        path: Some(path),
        safety: cache.safety,
        command: cache.command,
        allocated_bytes: scan::stored_size(&cache.path),
        reclaimable: if cache.safety.selectable() {
            ReclaimableSize::Measuring
        } else {
            ReclaimableSize::NotApplicable
        },
        modified: modified_secs(&cache.path),
        evidence: cache.owner.map(|owner| DevEvidence {
            owner: Some(owner.into()),
            in_use: cache.safety == DevSafety::InUse,
            ..DevEvidence::default()
        }),
    });
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

pub(super) fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_dir())
}

pub(super) fn is_real_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_file())
}

pub(super) fn canonical_key(path: &Path) -> PathBuf {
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

pub(super) fn modified_secs(path: &Path) -> Option<u64> {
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

    #[test]
    fn a_cargo_home_does_not_offer_a_folder_of_repositories() {
        let home = make_temp_dir("cargo-home");
        fs::create_dir_all(home.join("git").join("my-repo")).unwrap();
        let overrides = CacheOverrides {
            cargo_home: Some(home.clone()),
            ..CacheOverrides::default()
        };
        let env = test_env(home.clone());
        assert!(detect_caches_with(&env, &overrides).is_empty());

        fs::create_dir_all(home.join("git").join("db")).unwrap();
        assert_eq!(detect_caches_with(&env, &overrides).len(), 1);

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn a_deno_cache_with_databases_needs_review() {
        let home = make_temp_dir("deno-kv");
        let caches = home.join("Library").join("Caches");
        let deno = caches.join("deno");
        let storage = deno.join("location_data");
        fs::create_dir_all(&storage).unwrap();
        fs::create_dir_all(caches.join("other-app")).unwrap();
        let env = test_env(home.clone());
        let overrides = CacheOverrides::default();
        let explain = |path: &Path| classify_cache_path(path, &env, &overrides).unwrap().safety;

        assert_eq!(
            detect_caches_with(&env, &overrides)[0].safety,
            DevSafety::Safe
        );
        assert_eq!(explain(&caches), DevSafety::Safe);

        fs::create_dir_all(storage.join("0a1b")).unwrap();
        assert_eq!(
            detect_caches_with(&env, &overrides)[0].safety,
            DevSafety::Review
        );
        assert_eq!(explain(&deno), DevSafety::Review);
        assert_eq!(explain(&storage), DevSafety::Review);
        // The folder above it, but not its neighbours.
        assert_eq!(explain(&caches), DevSafety::Review);
        assert_eq!(explain(&caches.join("other-app")), DevSafety::Safe);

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

    fn set_file_mtime(file: &Path, secs: u64) {
        fs::File::options()
            .write(true)
            .open(file)
            .unwrap()
            .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(secs))
            .unwrap();
    }

    #[test]
    fn detects_phase_1_2_caches_with_dedup_and_local_app_data() {
        let home = make_temp_dir("phase12-detect");
        let local_app = home.join("AppData").join("Local");

        let go_build = home.join("Library").join("Caches").join("go-build");
        let yarn_v1 = home.join("Library").join("Caches").join("Yarn");
        let yarn_berry = home.join(".yarn").join("berry").join("cache");
        let cargo_git = home.join(".cargo").join("git");
        let rustup_dl = home.join(".rustup").join("downloads");
        let sccache = home.join("Library").join("Caches").join("Mozilla.sccache");
        let maven = home.join(".m2").join("repository");
        let nuget = home.join(".nuget").join("packages");
        let poetry = home.join("Library").join("Caches").join("pypoetry");
        let conda = home.join("miniconda3").join("pkgs");
        let pre_commit = home.join(".cache").join("pre-commit");
        let deno = home.join("Library").join("Caches").join("deno");
        let playwright = home.join("Library").join("Caches").join("ms-playwright");
        let cypress_v = home
            .join("Library")
            .join("Caches")
            .join("Cypress")
            .join("13.6.0");
        let puppeteer = home.join(".cache").join("puppeteer");
        let electron = home.join("Library").join("Caches").join("electron");
        let electron_builder = home.join("Library").join("Caches").join("electron-builder");
        let win_poetry = local_app.join("pypoetry").join("Cache");

        for dir in [
            &go_build,
            &yarn_v1,
            &yarn_berry,
            &cargo_git,
            &rustup_dl,
            &sccache,
            &maven,
            &nuget,
            &poetry,
            &conda,
            &pre_commit,
            &deno,
            &playwright,
            &cypress_v,
            &puppeteer,
            &electron,
            &electron_builder,
            &win_poetry,
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(go_build.join("CACHEDIR.TAG"), b"tag").unwrap();
        fs::write(yarn_v1.join("CACHEDIR.TAG"), b"tag").unwrap();
        fs::write(home.join(".rustup").join("settings.toml"), b"").unwrap();
        fs::write(sccache.join("CACHEDIR.TAG"), b"tag").unwrap();
        fs::write(nuget.join("CACHEDIR.TAG"), b"tag").unwrap();
        fs::write(pre_commit.join("CACHEDIR.TAG"), b"tag").unwrap();
        fs::write(deno.join("CACHEDIR.TAG"), b"tag").unwrap();
        fs::write(playwright.join("CACHEDIR.TAG"), b"tag").unwrap();
        fs::write(cypress_v.join("binary_state.json"), b"{}").unwrap();

        let mut env = test_env(home.clone());
        env.xdg_cache_home = Some(home.join("Library").join("Caches"));
        env.local_app_data = Some(local_app);

        // Point overrides at the exact same default dirs to verify deduplication.
        let overrides = CacheOverrides {
            cargo_home: Some(home.join(".cargo")),
            gocache: Some(go_build),
            yarn_cache_folder: Some(yarn_v1),
            rustup_home: Some(home.join(".rustup")),
            sccache_dir: Some(sccache),
            nuget_packages: Some(nuget),
            pre_commit_home: Some(pre_commit),
            deno_dir: Some(deno),
            playwright_browsers_path: Some(playwright),
            cypress_cache_folder: Some(home.join("Library").join("Caches").join("Cypress")),
            ..CacheOverrides::default()
        };

        let items = detect_caches_with(&env, &overrides);
        // 17 home-based entries + 1 distinct Windows local_app_data Poetry path.
        assert_eq!(items.len(), 18, "{items:?}");

        let conda_item = items
            .iter()
            .find(|i| i.title == "Conda package cache")
            .unwrap();
        assert_eq!(conda_item.safety, DevSafety::Command);
        assert_eq!(conda_item.command.as_deref(), Some("conda clean --all"));
        assert_eq!(conda_item.reclaimable, ReclaimableSize::NotApplicable);

        for expected_safe in [
            "Go build cache",
            "Yarn cache",
            "Yarn Berry cache",
            "Cargo git cache",
            "Rustup downloads",
            "sccache",
            "NuGet packages",
            "Poetry cache",
            "pre-commit cache",
            "Deno cache",
            "Playwright browsers",
            "Puppeteer cache",
            "Electron cache",
            "electron-builder cache",
        ] {
            let item = items
                .iter()
                .find(|i| i.title == expected_safe)
                .unwrap_or_else(|| panic!("missing cache: {expected_safe}"));
            assert_eq!(item.safety, DevSafety::Safe, "{expected_safe}");
            assert_eq!(
                item.reclaimable,
                ReclaimableSize::Measuring,
                "{expected_safe}"
            );
            assert!(item.command.is_none(), "{expected_safe}");
        }

        let maven_item = items
            .iter()
            .find(|i| i.title == "Maven repository")
            .unwrap();
        assert_eq!(maven_item.safety, DevSafety::Review);

        let cy = items.iter().find(|i| i.title == "Cypress 13.6.0").unwrap();
        assert_eq!(cy.safety, DevSafety::Review);
        assert_eq!(cy.subtitle, "Current version");

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn phase_1_2_overrides_require_cache_evidence() {
        let home = make_temp_dir("phase12-overrides");
        let gocache = home.join("custom-go-build");
        let yarn = home.join("custom-yarn");
        let rustup = home.join("custom-rustup");
        let sccache = home.join("custom-sccache");
        let nuget = home.join("custom-nuget");
        let pre_commit = home.join("custom-pre-commit");
        let deno = home.join("custom-deno");
        let playwright = home.join("custom-playwright");
        let cypress = home.join("custom-cypress");

        for dir in [
            &gocache,
            &yarn,
            &rustup,
            &sccache,
            &nuget,
            &pre_commit,
            &deno,
            &playwright,
            &cypress,
        ] {
            fs::create_dir_all(dir.join("unrelated")).unwrap();
        }
        // Even with a `downloads` dir inside `custom-rustup`, missing rustup markers must reject it.
        fs::create_dir_all(rustup.join("downloads")).unwrap();

        let overrides = CacheOverrides {
            gocache: Some(gocache.clone()),
            yarn_cache_folder: Some(yarn.clone()),
            rustup_home: Some(rustup.clone()),
            sccache_dir: Some(sccache.clone()),
            nuget_packages: Some(nuget.clone()),
            pre_commit_home: Some(pre_commit.clone()),
            deno_dir: Some(deno.clone()),
            playwright_browsers_path: Some(playwright.clone()),
            cypress_cache_folder: Some(cypress.clone()),
            ..CacheOverrides::default()
        };
        let env = test_env(home.clone());
        assert!(detect_caches_with(&env, &overrides).is_empty());

        // Populate valid markers for each override.
        fs::write(
            gocache.join("README"),
            b"This directory holds cached build artifacts from the Go build system.\n",
        )
        .unwrap();
        fs::create_dir_all(yarn.join("v6").join(".tmp")).unwrap();
        fs::write(rustup.join("settings.toml"), b"version = \"12\"\n").unwrap();
        fs::create_dir_all(sccache.join("a").join("b")).unwrap();
        fs::create_dir_all(nuget.join("serde").join("1.0.0")).unwrap();
        fs::write(
            nuget.join("serde").join("1.0.0").join("serde.1.0.0.nupkg"),
            b"pkg",
        )
        .unwrap();
        fs::write(pre_commit.join("db.db"), b"db").unwrap();
        fs::create_dir_all(pre_commit.join("repoabcd12")).unwrap();
        fs::create_dir_all(deno.join("deps").join("https")).unwrap();
        fs::create_dir_all(playwright.join("chromium-1148")).unwrap();
        fs::create_dir_all(cypress.join("13.6.0")).unwrap();
        fs::write(cypress.join("13.6.0").join("binary_state.json"), b"{}").unwrap();

        let items = detect_caches_with(&env, &overrides);
        let titles: Vec<&str> = items.iter().map(|i| i.title.as_str()).collect();
        assert_eq!(items.len(), 9, "{titles:?}");
        for expected in [
            "Go build cache",
            "Yarn cache",
            "Rustup downloads",
            "sccache",
            "NuGet packages",
            "pre-commit cache",
            "Deno cache",
            "Playwright browsers",
            "Cypress 13.6.0",
        ] {
            assert!(titles.contains(&expected), "missing {expected}: {titles:?}");
        }

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn cypress_versions_keep_newest_mtime_and_highest_semver_as_review() {
        let home = make_temp_dir("phase12-cypress");
        let cy_root = home.join("Library").join("Caches").join("Cypress");
        let v_old = cy_root.join("12.17.4");
        let v_mid_recent = cy_root.join("13.6.0");
        let v_high = cy_root.join("13.15.0");
        for dir in [&v_old, &v_mid_recent, &v_high] {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join("binary_state.json"), b"{}").unwrap();
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        // Set future timestamps on binary_state.json so max(dir_mtime, file_mtime) is deterministic
        // on both macOS and Windows.
        set_file_mtime(&v_old.join("binary_state.json"), now + 60);
        set_file_mtime(&v_mid_recent.join("binary_state.json"), now + 300);
        set_file_mtime(&v_high.join("binary_state.json"), now + 180);

        // Non-version or single-component folders are ignored.
        fs::create_dir_all(cy_root.join("1")).unwrap();
        fs::create_dir_all(cy_root.join("tmp")).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let external = make_temp_dir("phase12-cypress-ext");
            symlink(&external, cy_root.join("11.0.0")).unwrap();
            let items = detect_caches_with(&test_env(home.clone()), &CacheOverrides::default());
            assert!(items.iter().all(|i| i.title != "Cypress 11.0.0"));
            let _ = fs::remove_dir_all(&external);
        }

        let items = detect_caches_with(&test_env(home.clone()), &CacheOverrides::default());
        assert_eq!(items.len(), 3, "{items:?}");

        let old = items.iter().find(|i| i.title == "Cypress 12.17.4").unwrap();
        assert_eq!(old.safety, DevSafety::Safe);
        assert_eq!(old.subtitle, "Old version");

        let mid = items.iter().find(|i| i.title == "Cypress 13.6.0").unwrap();
        assert_eq!(mid.safety, DevSafety::Review);
        assert_eq!(mid.subtitle, "Current version");

        let high = items.iter().find(|i| i.title == "Cypress 13.15.0").unwrap();
        assert_eq!(high.safety, DevSafety::Review);
        assert_eq!(high.subtitle, "Current version");

        let _ = fs::remove_dir_all(&home);
    }
}
