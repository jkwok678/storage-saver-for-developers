//! Models downloaded by Hugging Face libraries and Ollama.

use std::fs;
use std::path::{Path, PathBuf};

use super::caches::{
    CacheClassification, CacheItem, CacheOverrides, CacheSpec, canonical_key, is_real_dir,
};
use super::toolchains::{entries_covered, real_subdirs, recently_modified};
use super::types::{DevEnv, DevSafety};

/// Folder prefix in the hub cache, and what `hf` calls it.
const REPO_KINDS: &[(&str, &str)] = &[
    ("models--", "model"),
    ("datasets--", "dataset"),
    ("spaces--", "space"),
];

const HUB: &str =
    "Downloaded from Hugging Face. Downloaded again when next used, if it is still published.";
const HUB_IN_USE: &str =
    "Something here changed within the last 10 minutes, so it may still be downloading.";
const HUB_SHARED: &str = "Keeps its large files in a store shared with other downloads. Moving this folder to the Trash would leave them behind, so let `hf` remove it.";
const HUB_STORE: &str = "Large files shared by your Hugging Face downloads. This removes only the ones nothing uses any more. To free the rest, remove a download: `hf cache ls` shows their full sizes.";

/// Plain caches, for the table in `caches`.
pub(super) fn cache_specs(env: &DevEnv, overrides: &CacheOverrides) -> Vec<CacheSpec> {
    // Not in a custom `HF_HOME`: `datasets` there may be somebody's own.
    let homes = default_hf_homes(env);
    let in_homes = |name: &str| homes.iter().map(|home| home.join(name)).collect();

    // Ollama is asked to do the removing, so a custom folder only has to look right.
    let custom_ollama = overrides
        .ollama_models
        .clone()
        .filter(|dir| is_real_dir(&dir.join("blobs")) && is_real_dir(&dir.join("manifests")));
    let default_ollama = env
        .home
        .as_ref()
        .map(|home| home.join(".ollama").join("models"));

    vec![
        CacheSpec {
            title: "Ollama models",
            subtitle: "Models share files",
            explanation: "See your models with `ollama list`, then remove one with `ollama rm` and its name. Models you created yourself cannot be downloaded again.",
            command: Some("ollama list"),
            owner: Some("ollama"),
            candidates: custom_ollama.into_iter().chain(default_ollama).collect(),
            ..CacheSpec::default()
        },
        CacheSpec {
            title: "Hugging Face upload cache",
            subtitle: "Rebuilt automatically when needed",
            explanation: "Speeds up uploads to Hugging Face. An unfinished upload would start over.",
            owner: Some("huggingface"),
            candidates: in_homes("xet"),
            ..CacheSpec::default()
        },
        CacheSpec {
            title: "Hugging Face processed datasets",
            subtitle: "Made from your datasets",
            explanation: "Datasets converted or processed by the `datasets` library. Making them again needs the original data, and can take long.",
            review: true,
            owner: Some("huggingface"),
            candidates: in_homes("datasets"),
            ..CacheSpec::default()
        },
    ]
}

/// Each model, dataset and space in the Hugging Face cache, and the store they may share.
pub(super) fn detect(
    env: &DevEnv,
    overrides: &CacheOverrides,
    cancel: &(dyn Fn() -> bool + Sync),
) -> Vec<CacheItem> {
    let mut found = Vec::new();
    for hub in hub_dirs(env, overrides) {
        for (path, _) in real_subdirs(&hub) {
            let Some(verdict) = classify_entry(&path, env.now_secs, cancel) else {
                continue;
            };
            let (title, subtitle) = match repo_id(&path) {
                Some((kind, id)) => (
                    format!("Hugging Face {kind}: {id}"),
                    if verdict.command.is_some() {
                        "Most of it is in the shared files"
                    } else {
                        "Downloaded files"
                    },
                ),
                None => (
                    "Hugging Face shared files".into(),
                    "Used by several downloads",
                ),
            };
            found.push(CacheItem {
                path,
                title,
                subtitle: subtitle.into(),
                explanation: verdict.explanation,
                safety: verdict.safety,
                command: verdict.command,
                owner: Some("huggingface"),
            });
        }
    }
    found
}

/// What `explain` says about a path in the Hugging Face cache.
pub(super) fn classify(
    key: &Path,
    env: &DevEnv,
    overrides: &CacheOverrides,
) -> Option<CacheClassification> {
    for hub in hub_dirs(env, overrides) {
        let Some(entries) = entries_covered(&hub, key) else {
            continue;
        };
        let whole_hub = key == canonical_key(&hub);
        let verdicts = entries
            .iter()
            .filter_map(|entry| classify_entry(entry, env.now_secs, &|| false));
        let verdict = verdicts
            .into_iter()
            .find(|verdict| !whole_hub || verdict.safety == DevSafety::InUse)
            .unwrap_or(Verdict::review());
        return Some(CacheClassification {
            safety: verdict.safety,
            owner: Some("huggingface"),
            reason: verdict.explanation.into(),
            command: verdict.command,
        });
    }
    None
}

/// Whether `path` is a Hugging Face download that something wrote to just now.
pub(super) fn is_downloading(path: &Path, now_secs: u64) -> bool {
    repo_id(path).is_some() && recently_modified(path, now_secs, &|| false)
}

struct Verdict {
    safety: DevSafety,
    explanation: &'static str,
    command: Option<String>,
}

impl Verdict {
    fn review() -> Self {
        Self {
            safety: DevSafety::Review,
            explanation: HUB,
            command: None,
        }
    }
}

/// `None` for anything that is neither a download nor the shared store.
fn classify_entry(
    entry: &Path,
    now_secs: u64,
    cancel: &(dyn Fn() -> bool + Sync),
) -> Option<Verdict> {
    let Some((kind, id)) = repo_id(entry) else {
        return (entry.file_name()? == "blobs").then(|| Verdict {
            safety: DevSafety::Command,
            explanation: HUB_STORE,
            command: Some("hf cache prune".into()),
        });
    };
    Some(if recently_modified(entry, now_secs, cancel) {
        Verdict {
            safety: DevSafety::InUse,
            explanation: HUB_IN_USE,
            command: None,
        }
    } else if uses_shared_store(entry) {
        Verdict {
            safety: DevSafety::Command,
            explanation: HUB_SHARED,
            command: Some(format!("hf cache rm {kind}/{id}")),
        }
    } else {
        Verdict::review()
    })
}

/// `models--org--name` is the model `org/name`. The id ends up in a command to paste, so a folder
/// name with anything a repository cannot have in its name is not one.
fn repo_id(dir: &Path) -> Option<(&'static str, String)> {
    let name = dir.file_name()?.to_str()?;
    let (kind, rest) = REPO_KINDS
        .iter()
        .find_map(|(prefix, kind)| Some((*kind, name.strip_prefix(prefix)?)))?;
    let id = rest.replace("--", "/");
    let valid = id.split('/').count() <= 2
        && id.split('/').all(|part| {
            part.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        });
    valid.then_some((kind, id))
}

/// Whether the repository's own `blobs` are links into the store next to it.
fn uses_shared_store(repo: &Path) -> bool {
    fs::read_dir(repo.join("blobs")).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|entry| entry.file_type().is_ok_and(|kind| kind.is_symlink()))
    })
}

fn default_hf_homes(env: &DevEnv) -> Vec<PathBuf> {
    let xdg = env.xdg_cache_home.clone();
    let home = env.home.as_ref().map(|home| home.join(".cache"));
    xdg.into_iter()
        .chain(home)
        .map(|cache| cache.join("huggingface"))
        .collect()
}

fn hub_dirs(env: &DevEnv, overrides: &CacheOverrides) -> Vec<PathBuf> {
    let custom = overrides.hf_home.iter().map(|home| home.join("hub"));
    let defaults = default_hf_homes(env)
        .into_iter()
        .map(|home| home.join("hub"));
    overrides
        .hf_hub_cache
        .iter()
        .cloned()
        .chain(custom)
        .chain(defaults)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::toolchains::tests::{detect, later, make_temp_dir, safety, test_env};
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    fn add_repo(hub: &Path, name: &str) -> PathBuf {
        let blobs = hub.join(name).join("blobs");
        fs::create_dir_all(&blobs).unwrap();
        fs::write(blobs.join("0a1b"), b"weights").unwrap();
        blobs
    }

    #[test]
    fn lists_each_hugging_face_download() {
        let home = make_temp_dir("hf");
        let now = later();
        let hf = home.join(".cache/huggingface");
        let hub = hf.join("hub");
        add_repo(&hub, "models--meta-llama--Llama-3.2-1B");
        add_repo(&hub, "datasets--glue");
        // Neither of these is a repository, and the first must not reach a command.
        add_repo(&hub, "models--a;open -a Calculator");
        add_repo(&hub, ".locks");
        let busy = add_repo(&hub, "models--org--downloading");
        fs::File::options()
            .write(true)
            .open(busy.join("0a1b"))
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(now - 60))
            .unwrap();
        fs::create_dir_all(hf.join("xet")).unwrap();
        fs::create_dir_all(hf.join("datasets")).unwrap();

        let env = test_env(&home, now);
        let items = detect(&env, &CacheOverrides::default());
        assert_eq!(items.len(), 5, "{items:?}");
        for (title, expected) in [
            (
                "Hugging Face model: meta-llama/Llama-3.2-1B",
                DevSafety::Review,
            ),
            ("Hugging Face dataset: glue", DevSafety::Review),
            ("Hugging Face model: org/downloading", DevSafety::InUse),
            ("Hugging Face upload cache", DevSafety::Safe),
            ("Hugging Face processed datasets", DevSafety::Review),
        ] {
            assert_eq!(safety(&items, title), expected, "{title}");
        }
        assert!(is_downloading(&hub.join("models--org--downloading"), now));
        assert!(!is_downloading(&hub.join("datasets--glue"), now));

        let explain = |path: &Path| {
            classify(&canonical_key(path), &env, &CacheOverrides::default())
                .unwrap()
                .safety
        };
        // The folder above them all, a quiet folder in the busy one, and one that is no download.
        assert_eq!(explain(&hub), DevSafety::InUse);
        assert_eq!(explain(&busy), DevSafety::InUse);
        assert_eq!(explain(&hub.join(".locks")), DevSafety::Review);

        let _ = fs::remove_dir_all(&home);
    }

    #[cfg(unix)]
    #[test]
    fn a_download_in_the_shared_store_is_left_to_hf() {
        let home = make_temp_dir("hf-shared");
        let hub = home.join(".cache/huggingface/hub");
        let blobs = add_repo(&hub, "models--org--name");
        fs::create_dir_all(hub.join("blobs/ab")).unwrap();
        fs::write(hub.join("blobs/ab/abcd"), b"weights").unwrap();
        std::os::unix::fs::symlink("../../blobs/ab/abcd", blobs.join("2c3d")).unwrap();

        // The clock is ahead, so the new link is not recent.
        let items = detect(&test_env(&home, later()), &CacheOverrides::default());
        let command = |title: &str| {
            assert_eq!(safety(&items, title), DevSafety::Command);
            let item = items.iter().find(|item| item.title == title);
            item.unwrap().command.clone().unwrap()
        };
        assert_eq!(items.len(), 2, "{items:?}");
        assert_eq!(
            command("Hugging Face model: org/name"),
            "hf cache rm model/org/name"
        );
        assert_eq!(command("Hugging Face shared files"), "hf cache prune");

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn custom_folders_offer_only_what_is_surely_a_download() {
        let home = make_temp_dir("hf-custom");
        let ml = home.join("ml");
        add_repo(&ml.join("hub"), "models--org--name");
        fs::create_dir_all(ml.join("datasets/my-own-data")).unwrap();
        fs::create_dir_all(ml.join("blobs")).unwrap();
        let overrides = CacheOverrides {
            hf_home: Some(ml.clone()),
            ollama_models: Some(ml.clone()),
            ..CacheOverrides::default()
        };
        let env = test_env(&home, later());
        let items = detect(&env, &overrides);
        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(
            safety(&items, "Hugging Face model: org/name"),
            DevSafety::Review
        );

        fs::create_dir_all(ml.join("manifests")).unwrap();
        fs::create_dir_all(home.join(".ollama/models")).unwrap();
        let items = detect(&env, &overrides);
        assert_eq!(items.len(), 3, "{items:?}");
        assert_eq!(safety(&items, "Ollama models"), DevSafety::Command);

        let _ = fs::remove_dir_all(&home);
    }
}
