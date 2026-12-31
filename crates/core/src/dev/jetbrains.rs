//! Caches of JetBrains IDEs, one folder for each product and version.
//!
//! They hold Local History too, so none of them is ever simply safe.

use std::fs;
use std::path::{Path, PathBuf};

use super::caches::{CacheClassification, CacheItem, canonical_key};
use super::toolchains::{entries_covered, real_subdirs};
use super::trash::pid_is_alive;
use super::types::{DevEnv, DevSafety};
use super::versions::parse_version_key;

pub(super) const EXPLANATION: &str = "Caches and indexes, which the IDE builds again, and Local History, which it cannot. Check that you do not need to undo recent edits.";
const IN_USE: &str = "This IDE appears to be running. Quit it before removing its caches.";

pub(super) fn detect(env: &DevEnv) -> Vec<CacheItem> {
    roots(env)
        .iter()
        .flat_map(|root| real_subdirs(root))
        .filter_map(|(path, name)| {
            let (product, version) = product_and_version(&name)?;
            let running = is_running(&path, env);
            Some(CacheItem {
                title: format!("{product} {version} caches"),
                subtitle: if running {
                    "IDE running".into()
                } else {
                    "Includes Local History".into()
                },
                explanation: explanation(running),
                safety: safety(running),
                command: None,
                owner: Some("jetbrains"),
                path,
            })
        })
        .collect()
}

/// What `explain` says about a path in the JetBrains caches.
pub(super) fn classify(key: &Path, env: &DevEnv) -> Option<CacheClassification> {
    let entries = roots(env)
        .iter()
        .find_map(|root| entries_covered(root, key))?;
    let running = entries.iter().any(|entry| is_running(entry, env));
    Some(CacheClassification {
        safety: safety(running),
        owner: Some("jetbrains"),
        reason: explanation(running).into(),
        command: None,
    })
}

/// Whether `path` is in the caches of an IDE that is running.
pub(super) fn in_use(path: &Path, env: &DevEnv) -> bool {
    classify(&canonical_key(path), env).is_some_and(|found| found.safety == DevSafety::InUse)
}

pub(super) fn roots(env: &DevEnv) -> Vec<PathBuf> {
    let mac = env
        .home
        .as_ref()
        .map(|home| home.join("Library/Caches/JetBrains"));
    let windows = env
        .local_app_data
        .as_ref()
        .map(|local| local.join("JetBrains"));
    mac.into_iter().chain(windows).collect()
}

fn safety(running: bool) -> DevSafety {
    if running {
        DevSafety::InUse
    } else {
        DevSafety::Review
    }
}

fn explanation(running: bool) -> &'static str {
    if running { IN_USE } else { EXPLANATION }
}

/// `RustRover2025.1` is RustRover 2025.1. `Toolbox` beside it holds installed apps on Windows.
fn product_and_version(name: &str) -> Option<(&str, &str)> {
    let (product, version) = name.split_at(name.find(|c: char| c.is_ascii_digit())?);
    let named = !product.is_empty() && product.chars().all(|c| c.is_ascii_alphabetic());
    let versioned = parse_version_key(version).is_some_and(|key| key.nums.len() >= 2);
    (named && versioned).then_some((product, version))
}

/// An IDE keeps `.port` in its caches while it runs, and its process id in `.lock` beside its
/// settings. A crash leaves both, so a process that is gone does not count.
fn is_running(caches: &Path, env: &DevEnv) -> bool {
    if fs::symlink_metadata(caches.join(".port")).is_err() {
        return false;
    }
    let pid = env
        .home
        .as_ref()
        .zip(caches.file_name())
        .and_then(|(home, name)| {
            let settings = home
                .join("Library/Application Support/JetBrains")
                .join(name);
            fs::read_to_string(settings.join(".lock")).ok()
        })
        .and_then(|text| text.trim().parse().ok());
    // When in doubt, it is running.
    pid.is_none_or(pid_is_alive)
}

#[cfg(test)]
mod tests {
    use super::super::caches::{CacheOverrides, classify_cache_path};
    use super::super::toolchains::tests::{detect, later, make_temp_dir, safety, test_env};
    use super::*;

    #[test]
    fn lists_each_ide_and_whether_it_runs() {
        let home = make_temp_dir("jetbrains");
        let root = home.join("Library/Caches/JetBrains");
        let settings = home.join("Library/Application Support/JetBrains");
        for name in [
            "IntelliJIdea2024.3",
            "PyCharmCE2025.1",
            "RustRover2025.1",
            "Toolbox",
            "acp-agents",
        ] {
            fs::create_dir_all(root.join(name).join("LocalHistory")).unwrap();
            fs::create_dir_all(settings.join(name)).unwrap();
        }
        let start = |name: &str, pid: u32| {
            fs::write(root.join(name).join(".port"), b"").unwrap();
            fs::write(settings.join(name).join(".lock"), pid.to_string()).unwrap();
        };
        start("RustRover2025.1", std::process::id());
        // Left behind by a crash: no process has this id.
        #[cfg(unix)]
        start("PyCharmCE2025.1", 999_999_999);

        let env = test_env(&home, later());
        let items = detect(&env, &CacheOverrides::default());
        assert_eq!(items.len(), 3, "{items:?}");
        assert_eq!(
            safety(&items, "IntelliJIdea 2024.3 caches"),
            DevSafety::Review
        );
        assert_eq!(safety(&items, "PyCharmCE 2025.1 caches"), DevSafety::Review);
        assert_eq!(safety(&items, "RustRover 2025.1 caches"), DevSafety::InUse);

        assert!(in_use(&root, &env));
        assert!(in_use(&root.join("RustRover2025.1/LocalHistory"), &env));
        assert!(!in_use(&root.join("IntelliJIdea2024.3"), &env));

        // Without its process id, an IDE counts as running.
        fs::remove_file(settings.join("RustRover2025.1/.lock")).unwrap();
        assert!(in_use(&root.join("RustRover2025.1"), &env));

        // All of `Library/Caches` is no longer simply safe.
        let caches = classify_cache_path(
            &home.join("Library/Caches"),
            &env,
            &CacheOverrides::default(),
        );
        assert_eq!(caches.unwrap().safety, DevSafety::Review);

        let _ = fs::remove_dir_all(&home);
    }
}
