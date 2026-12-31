//! Xcode, Android and Flutter caches, builds and disk images.
//!
//! Plain caches are rows in the table shared with `caches`. Only what needs a closer look, such as
//! whether a build is running, is handled here, along with `local_models` and `jetbrains`.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use rayon::prelude::*;

use super::caches::{
    CacheClassification, CacheItem, CacheOverrides, CacheSpec, canonical_key, is_real_dir,
    is_real_file, push_cache_item,
};
use super::types::{DevEnv, DevItem, DevSafety};
use super::{jetbrains, local_models};

/// A build or download with anything modified within this window is treated as in use.
const RECENT_SECS: u64 = 600;

const DEVICE_SUPPORT: &str =
    "Debug symbols copied from your devices. Xcode copies them again when a device reconnects.";

/// Path under home, title, subtitle and explanation.
const APPLE_CACHES: &[(&str, &str, &str, &str)] = &[
    (
        "Library/Developer/Xcode/iOS DeviceSupport",
        "Xcode iOS DeviceSupport",
        "Debug symbols",
        DEVICE_SUPPORT,
    ),
    (
        "Library/Developer/Xcode/watchOS DeviceSupport",
        "Xcode watchOS DeviceSupport",
        "Debug symbols",
        DEVICE_SUPPORT,
    ),
    (
        "Library/Developer/Xcode/tvOS DeviceSupport",
        "Xcode tvOS DeviceSupport",
        "Debug symbols",
        DEVICE_SUPPORT,
    ),
    (
        "Library/Developer/Xcode/visionOS DeviceSupport",
        "Xcode visionOS DeviceSupport",
        "Debug symbols",
        DEVICE_SUPPORT,
    ),
    (
        "Library/Caches/com.apple.dt.Xcode",
        "Xcode caches",
        "Rebuilt automatically when needed",
        "Xcode application caches. Rebuilt automatically when needed.",
    ),
    (
        "Library/Developer/CoreSimulator/Caches",
        "CoreSimulator caches",
        "Simulator runtime caches",
        "Cached simulator runtime data. Rebuilt automatically when simulators boot.",
    ),
    (
        "Library/Caches/CocoaPods",
        "CocoaPods cache",
        "Downloaded again when needed",
        "Cached CocoaPods specs and pods. CocoaPods fetches them again when needed.",
    ),
    (
        "Library/Caches/org.swift.swiftpm",
        "Swift Package Manager cache",
        "Downloaded again when needed",
        "Cached SwiftPM repositories and artifacts. SwiftPM fetches them again when needed.",
    ),
    (
        "Library/Caches/org.carthage.CarthageKit",
        "Carthage cache",
        "Downloaded again when needed",
        "Cached Carthage checkouts and binaries. Carthage fetches them again when needed.",
    ),
];

/// The caches that need no closer look, for the table in `caches`.
pub(super) fn cache_specs(env: &DevEnv, overrides: &CacheOverrides) -> Vec<CacheSpec> {
    let mut specs = Vec::new();

    if let Some(home) = &env.home {
        for &(path, title, subtitle, explanation) in APPLE_CACHES {
            specs.push(CacheSpec {
                title,
                subtitle,
                explanation,
                owner: Some("xcode"),
                candidates: vec![home.join(path)],
                ..CacheSpec::default()
            });
        }
        specs.push(CacheSpec {
            title: "CoreSimulator devices",
            subtitle: "Simulator disk images",
            explanation: "Let Xcode remove the simulators it can no longer run, rather than deleting their folders.",
            command: Some("xcrun simctl delete unavailable"),
            owner: Some("xcode"),
            candidates: vec![home.join("Library/Developer/CoreSimulator/Devices")],
            ..CacheSpec::default()
        });
    }

    let android_homes = android_user_homes(env, overrides);
    specs.push(CacheSpec {
        title: "Android build cache",
        subtitle: "Rebuilt automatically when needed",
        explanation: "Cached Android Gradle build artifacts. Rebuilt automatically when needed.",
        owner: Some("android"),
        candidates: android_homes
            .iter()
            .map(|home| home.join("build-cache"))
            .collect(),
        ..CacheSpec::default()
    });
    specs.push(CacheSpec {
        title: "Android SDK cache",
        subtitle: "Downloaded again when needed",
        explanation: "Cached Android SDK metadata and downloads. Downloaded again when needed.",
        owner: Some("android"),
        candidates: android_homes
            .iter()
            .map(|home| home.join("cache"))
            .collect(),
        ..CacheSpec::default()
    });

    specs.push(CacheSpec {
        title: "Flutter / Dart packages",
        subtitle: "Downloaded again when needed",
        explanation: "Cached Dart and Flutter packages. `dart pub get` or `flutter pub get` downloads them again.",
        owner: Some("flutter"),
        candidates: pub_package_dirs(env, overrides),
        ..CacheSpec::default()
    });

    specs
}

/// Xcode builds and archives, Android emulator images, downloaded models and JetBrains caches.
pub(crate) fn detect_toolchains_with(
    env: &DevEnv,
    overrides: &CacheOverrides,
    cancel: &(dyn Fn() -> bool + Sync),
) -> Vec<DevItem> {
    let mut found = Vec::new();

    if let Some(root) = derived_data_root(env) {
        found.par_extend(real_subdirs(&root).into_par_iter().map(|(path, name)| {
            let (safety, subtitle, explanation) =
                derived_data_verdict(recently_modified(&path, env.now_secs, cancel));
            CacheItem {
                path,
                title: format!("Xcode DerivedData: {name}"),
                subtitle: subtitle.into(),
                explanation,
                safety,
                command: None,
                owner: Some("xcode"),
            }
        }));
    }

    if let Some(root) = archives_root(env) {
        for (path, stem, date) in find_xcode_archives(&root) {
            found.push(CacheItem {
                path,
                title: format!("Xcode archive: {stem}"),
                subtitle: match date {
                    Some(date) => format!("Release archive · {date}"),
                    None => "Release archive".into(),
                },
                explanation: ARCHIVE,
                safety: DevSafety::Review,
                command: None,
                owner: Some("xcode"),
            });
        }
    }

    for home in android_user_homes(env, overrides) {
        for (path, name) in real_subdirs(&home.join("avd")) {
            if !is_android_avd_dir(&path) {
                continue;
            }
            let (safety, subtitle, explanation) = avd_verdict(avd_in_use(&path));
            found.push(CacheItem {
                title: format!(
                    "Android AVD: {}",
                    strip_suffix(&name, ".avd").unwrap_or(&name)
                ),
                path,
                subtitle: subtitle.into(),
                explanation,
                safety,
                command: None,
                owner: Some("android"),
            });
        }
    }

    found.extend(local_models::detect(env, overrides, cancel));
    found.extend(jetbrains::detect(env));

    let mut seen = HashSet::new();
    let mut items = Vec::new();
    for item in found {
        push_cache_item(item, &mut seen, &mut items);
    }
    items
}

/// What `explain` says about a path in one of the folders `detect_toolchains_with` looks at.
pub(super) fn classify_toolchain_path(
    resolved: &Path,
    env: &DevEnv,
    overrides: &CacheOverrides,
) -> Option<CacheClassification> {
    let key = canonical_key(resolved);
    let answer = |owner, safety, explanation: &str| {
        Some(CacheClassification {
            safety,
            owner: Some(owner),
            reason: explanation.to_owned(),
            command: None,
        })
    };

    if let Some(entries) = derived_data_root(env).and_then(|root| entries_covered(&root, &key)) {
        let in_use = entries
            .iter()
            .any(|entry| recently_modified(entry, env.now_secs, &|| false));
        let (safety, _, explanation) = derived_data_verdict(in_use);
        return answer("xcode", safety, explanation);
    }
    if archives_root(env).is_some_and(|root| key.starts_with(canonical_key(&root))) {
        return answer("xcode", DevSafety::Review, ARCHIVE);
    }
    for home in android_user_homes(env, overrides) {
        if let Some(entries) = entries_covered(&home.join("avd"), &key) {
            let in_use = entries.iter().any(|entry| avd_in_use(entry));
            let (safety, _, explanation) = avd_verdict(in_use);
            return answer("android", safety, explanation);
        }
    }
    local_models::classify(&key, env, overrides).or_else(|| jetbrains::classify(&key, env))
}

const ARCHIVE: &str = "Xcode release archive with its debug symbols. Not rebuilt automatically, and needed to read crash reports from that release.";

/// Safety, subtitle and explanation.
fn derived_data_verdict(in_use: bool) -> (DevSafety, &'static str, &'static str) {
    if in_use {
        (
            DevSafety::InUse,
            "Recently modified · may be in use",
            "Something in this Xcode DerivedData changed within the last 10 minutes, so a build may be running.",
        )
    } else {
        (
            DevSafety::Safe,
            "Xcode build cache",
            "Derived build data created by Xcode. Xcode rebuilds it on the next build.",
        )
    }
}

/// Safety, subtitle and explanation.
fn avd_verdict(in_use: bool) -> (DevSafety, &'static str, &'static str) {
    if in_use {
        (
            DevSafety::InUse,
            "Emulator running (locked)",
            "This Android Virtual Device has an emulator lockfile. Close the emulator before removing it.",
        )
    } else {
        (
            DevSafety::Review,
            "Android Emulator disk image",
            "Android Virtual Device with its apps and data. You would have to create and set it up again.",
        )
    }
}

/// Whether `path` is in Xcode's DerivedData and something in it changed recently.
pub(super) fn derived_data_in_use(path: &Path, env: &DevEnv) -> bool {
    derived_data_root(env).is_some_and(|root| canonical_key(path).starts_with(canonical_key(&root)))
        && recently_modified(path, env.now_secs, &|| false)
}

/// Whether `dir` is an Android Virtual Device with an emulator lockfile in it.
pub(super) fn avd_in_use(dir: &Path) -> bool {
    is_android_avd_dir(dir)
        && fs::read_dir(dir).is_ok_and(|entries| {
            entries
                .flatten()
                .any(|entry| has_suffix(&entry.file_name().to_string_lossy(), ".lock"))
        })
}

/// Whether anything in `path`, however deep, changed within the in-use window. A build writes far
/// below its folder without touching the dates above. What cannot be read counts as recent.
pub(super) fn recently_modified(
    path: &Path,
    now_secs: u64,
    cancel: &(dyn Fn() -> bool + Sync),
) -> bool {
    let recent = |meta: &fs::Metadata| {
        meta.modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .is_none_or(|time| now_secs.saturating_sub(time.as_secs()) < RECENT_SECS)
    };
    let Ok(meta) = fs::symlink_metadata(path) else {
        return true;
    };
    if recent(&meta) {
        return true;
    }
    let mut stack = Vec::new();
    if meta.is_dir() {
        stack.push(path.to_path_buf());
    }
    while let Some(dir) = stack.pop() {
        if cancel() {
            return true;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            return true;
        };
        for entry in entries {
            // `DirEntry::metadata` does not follow symlinks.
            let Ok((entry, meta)) = entry.and_then(|entry| {
                let meta = entry.metadata()?;
                Ok((entry, meta))
            }) else {
                return true;
            };
            if recent(&meta) {
                return true;
            }
            if meta.is_dir() {
                stack.push(entry.path());
            }
        }
    }
    false
}

fn derived_data_root(env: &DevEnv) -> Option<PathBuf> {
    let home = env.home.as_deref()?;
    Some(home.join("Library/Developer/Xcode/DerivedData"))
}

fn archives_root(env: &DevEnv) -> Option<PathBuf> {
    let home = env.home.as_deref()?;
    Some(home.join("Library/Developer/Xcode/Archives"))
}

/// The entries of `root` that `key` stands for: all of them for `root` itself, or the one it is in.
pub(super) fn entries_covered(root: &Path, key: &Path) -> Option<Vec<PathBuf>> {
    let rel = key.strip_prefix(canonical_key(root)).ok()?;
    Some(match rel.components().next() {
        Some(first) => vec![root.join(first)],
        None => fs::read_dir(root)
            .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
            .unwrap_or_default(),
    })
}

fn android_user_homes(env: &DevEnv, overrides: &CacheOverrides) -> Vec<PathBuf> {
    let custom = overrides
        .android_user_home
        .clone()
        .filter(|dir| looks_like_android_user_home(dir));
    let default = env.home.as_ref().map(|home| home.join(".android"));
    custom.into_iter().chain(default).collect()
}

fn looks_like_android_user_home(dir: &Path) -> bool {
    is_real_dir(dir)
        && (is_real_dir(&dir.join("avd"))
            || ["adbkey", "debug.keystore", "analytics.settings"]
                .iter()
                .any(|name| is_real_file(&dir.join(name))))
}

/// The downloaded packages of each pub cache. The rest of it holds tools installed with
/// `dart pub global activate` and, before Dart 2.15, the pub.dev sign-in.
fn pub_package_dirs(env: &DevEnv, overrides: &CacheOverrides) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    // An override can name any folder, and `git` may be where someone keeps their repositories.
    if let Some(custom) = &overrides.pub_cache {
        let hosted = custom.join("hosted");
        if real_subdirs(&hosted)
            .iter()
            .any(|(host, _)| is_real_dir(&host.join(".cache")))
        {
            dirs.push(hosted);
        }
        if is_real_dir(&custom.join("git").join("cache")) {
            dirs.push(custom.join("git"));
        }
    }
    let home = env.home.as_ref().map(|home| home.join(".pub-cache"));
    let local = env
        .local_app_data
        .as_ref()
        .map(|local| local.join("Pub").join("Cache"));
    for root in home.into_iter().chain(local) {
        dirs.push(root.join("hosted"));
        dirs.push(root.join("git"));
    }
    dirs
}

/// An `.avd` folder with its config or a disk image in it.
fn is_android_avd_dir(dir: &Path) -> bool {
    let named_avd = dir
        .file_name()
        .is_some_and(|name| has_suffix(&name.to_string_lossy(), ".avd"));
    named_avd
        && is_real_dir(dir)
        && (is_real_file(&dir.join("config.ini"))
            || fs::read_dir(dir).is_ok_and(|entries| {
                entries.flatten().any(|entry| {
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    has_suffix(&name, ".img") || has_suffix(&name, ".qcow2")
                })
            }))
}

/// Each archive with its name and the date folder it is in.
fn find_xcode_archives(root: &Path) -> Vec<(PathBuf, String, Option<String>)> {
    let mut found = Vec::new();
    for (path, name) in real_subdirs(root) {
        if let Some(stem) = strip_suffix(&name, ".xcarchive") {
            found.push((path, stem.to_owned(), None));
            continue;
        }
        for (path, nested) in real_subdirs(&path) {
            if let Some(stem) = strip_suffix(&nested, ".xcarchive") {
                found.push((path, stem.to_owned(), Some(name.clone())));
            }
        }
    }
    found
}

/// `name` without `suffix`, ignoring case, if something is left.
fn strip_suffix<'a>(name: &'a str, suffix: &str) -> Option<&'a str> {
    let at = name.len().checked_sub(suffix.len()).filter(|at| *at > 0)?;
    name.get(at..)
        .is_some_and(|end| end.eq_ignore_ascii_case(suffix))
        .then(|| &name[..at])
}

fn has_suffix(name: &str, suffix: &str) -> bool {
    strip_suffix(name, suffix).is_some()
}

pub(super) fn real_subdirs(dir: &Path) -> Vec<(PathBuf, String)> {
    if !is_real_dir(dir) {
        return Vec::new();
    }
    let mut dirs: Vec<_> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| Some((entry.path(), entry.file_name().into_string().ok()?)))
        .filter(|(path, name)| !name.starts_with('.') && is_real_dir(path))
        .collect();
    dirs.sort();
    dirs
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::dev::caches::detect_caches_with;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    pub(in crate::dev) fn make_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "storage-saver-toolchains-test-{}-{}-{}",
            label,
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// An hour from now, so that what a test creates is no longer recent.
    pub(in crate::dev) fn later() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 3_600
    }

    pub(in crate::dev) fn test_env(home: &Path, now_secs: u64) -> DevEnv {
        DevEnv {
            home: Some(home.to_path_buf()),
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

    /// Everything both detectors find, checked against what `explain` says about it.
    pub(in crate::dev) fn detect(env: &DevEnv, overrides: &CacheOverrides) -> Vec<DevItem> {
        let mut items = detect_toolchains_with(env, overrides, &|| false);
        items.extend(detect_caches_with(env, overrides));
        for item in &items {
            let path = Path::new(item.path.as_deref().unwrap());
            let explained = crate::dev::explain::explain_path_with_overrides(
                path,
                env,
                &Default::default(),
                overrides,
            );
            assert_eq!(explained.verdict, item.safety.verdict_slug(), "{path:?}");
            assert_eq!(
                explained.owner,
                item.evidence.as_ref().and_then(|e| e.owner.clone()),
                "{path:?}"
            );
        }
        items
    }

    pub(in crate::dev) fn safety(items: &[DevItem], title: &str) -> DevSafety {
        items
            .iter()
            .find(|item| item.title == title)
            .unwrap_or_else(|| panic!("missing {title}: {items:?}"))
            .safety
    }

    #[test]
    fn a_deep_change_marks_only_that_derived_data_in_use() {
        let home = make_temp_dir("derived");
        let now = later();
        let root = home.join("Library/Developer/Xcode/DerivedData");
        let objects = root.join("Active-a/Build/Intermediates.noindex/App.build/Debug/Objects");
        fs::create_dir_all(&objects).unwrap();
        fs::create_dir_all(root.join("Stale-b/Build")).unwrap();
        fs::write(objects.join("main.o"), b"o").unwrap();
        fs::File::options()
            .write(true)
            .open(objects.join("main.o"))
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(now - 60))
            .unwrap();

        let env = test_env(&home, now);
        let items = detect(&env, &CacheOverrides::default());
        assert_eq!(
            safety(&items, "Xcode DerivedData: Active-a"),
            DevSafety::InUse
        );
        assert_eq!(
            safety(&items, "Xcode DerivedData: Stale-b"),
            DevSafety::Safe
        );
        assert!(derived_data_in_use(&root.join("Active-a"), &env));
        assert!(!derived_data_in_use(&root.join("Stale-b"), &env));

        let explain = |path: &Path| {
            classify_toolchain_path(path, &env, &CacheOverrides::default())
                .unwrap()
                .safety
        };
        // The folder above both, and a quiet folder in the busy one.
        assert_eq!(explain(&root), DevSafety::InUse);
        assert_eq!(explain(&root.join("Active-a/Build")), DevSafety::InUse);
        assert_eq!(explain(&root.join("Stale-b/Build")), DevSafety::Safe);

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn detects_apple_caches_archives_and_simulators() {
        let home = make_temp_dir("apple");
        for dir in [
            "Library/Developer/Xcode/iOS DeviceSupport/17.5 (21F79)",
            "Library/Developer/Xcode/Archives/2026-04-01/MyApp.xcarchive",
            "Library/Developer/CoreSimulator/Caches",
            "Library/Developer/CoreSimulator/Devices",
            "Library/Caches/com.apple.dt.Xcode",
            "Library/Caches/CocoaPods",
            "Library/Caches/org.swift.swiftpm",
            "Library/Caches/org.carthage.CarthageKit",
        ] {
            fs::create_dir_all(home.join(dir)).unwrap();
        }

        let items = detect(&test_env(&home, later()), &CacheOverrides::default());
        assert_eq!(items.len(), 8, "{items:?}");
        for title in [
            "Xcode iOS DeviceSupport",
            "CoreSimulator caches",
            "Xcode caches",
            "CocoaPods cache",
            "Swift Package Manager cache",
            "Carthage cache",
        ] {
            assert_eq!(safety(&items, title), DevSafety::Safe, "{title}");
        }
        assert_eq!(safety(&items, "Xcode archive: MyApp"), DevSafety::Review);
        let devices = items
            .iter()
            .find(|item| item.title == "CoreSimulator devices")
            .unwrap();
        assert_eq!(devices.safety, DevSafety::Command);
        assert_eq!(
            devices.command.as_deref(),
            Some("xcrun simctl delete unavailable")
        );

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn detects_android_caches_and_locked_emulators() {
        let home = make_temp_dir("android");
        let android = home.join(".android");
        for dir in [
            "build-cache",
            "cache",
            "avd/Idle.avd",
            "avd/Running.avd",
            "avd/empty.avd",
        ] {
            fs::create_dir_all(android.join(dir)).unwrap();
        }
        fs::write(android.join("debug.keystore"), b"secret").unwrap();
        fs::write(android.join("avd/Idle.avd/config.ini"), b"").unwrap();
        fs::write(android.join("avd/Running.avd/config.ini"), b"").unwrap();
        fs::write(android.join("avd/Running.avd/hardware-qemu.ini.lock"), b"1").unwrap();

        let env = test_env(&home, later());
        let items = detect(&env, &CacheOverrides::default());
        // Neither the empty `.avd` nor the keystore.
        assert_eq!(items.len(), 4, "{items:?}");
        assert_eq!(safety(&items, "Android build cache"), DevSafety::Safe);
        assert_eq!(safety(&items, "Android SDK cache"), DevSafety::Safe);
        assert_eq!(safety(&items, "Android AVD: Idle"), DevSafety::Review);
        assert_eq!(safety(&items, "Android AVD: Running"), DevSafety::InUse);
        let all = classify_toolchain_path(&android.join("avd"), &env, &CacheOverrides::default());
        assert_eq!(all.unwrap().safety, DevSafety::InUse);

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn offers_only_the_packages_of_a_pub_cache() {
        let home = make_temp_dir("pub");
        let local = home.join("AppData").join("Local");
        let cache = home.join(".pub-cache");
        for dir in [
            "hosted/pub.dev",
            "git/cache",
            "bin",
            "global_packages/melos",
        ] {
            fs::create_dir_all(cache.join(dir)).unwrap();
        }
        fs::write(cache.join("credentials.json"), b"{}").unwrap();
        fs::create_dir_all(local.join("Pub/Cache/hosted")).unwrap();
        let mut env = test_env(&home, later());
        env.local_app_data = Some(local.clone());

        let overrides = CacheOverrides::default();
        let mut paths: Vec<PathBuf> = detect(&env, &overrides)
            .into_iter()
            .filter_map(|item| item.path.map(PathBuf::from))
            .collect();
        paths.sort();
        let mut expected = [
            cache.join("git"),
            cache.join("hosted"),
            local.join("Pub").join("Cache").join("hosted"),
        ];
        expected.sort();
        assert_eq!(paths, expected);

        for kept in ["", "bin", "global_packages", "credentials.json"] {
            let explained =
                crate::dev::explain_path_with(&cache.join(kept), &env, &Default::default());
            assert_eq!(explained.verdict, "review", "{kept}");
        }

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn overrides_need_evidence_of_android_or_pub() {
        let home = make_temp_dir("overrides");
        let android = home.join("custom-android");
        let dev = home.join("dev");
        // `git` and `hosted` here are somebody's own folders.
        for dir in ["git/my-repo", "hosted/website"] {
            fs::create_dir_all(dev.join(dir)).unwrap();
        }
        fs::create_dir_all(android.join("cache")).unwrap();
        let overrides = CacheOverrides {
            android_user_home: Some(android.clone()),
            pub_cache: Some(dev.clone()),
            ..CacheOverrides::default()
        };
        let env = test_env(&home, later());
        assert!(detect(&env, &overrides).is_empty());

        fs::write(android.join("adbkey"), b"key").unwrap();
        fs::create_dir_all(dev.join("git/cache")).unwrap();
        fs::create_dir_all(dev.join("hosted/pub.dev/.cache")).unwrap();
        let items = detect(&env, &overrides);
        let paths: Vec<_> = items.iter().filter_map(|i| i.path.as_deref()).collect();
        assert_eq!(items.len(), 3, "{paths:?}");
        assert!(!paths.contains(&dev.to_str().unwrap()));

        let _ = fs::remove_dir_all(&home);
    }
}
