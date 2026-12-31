//! Developer cleanup scanning, honest reclaimable sizing, and guarded Trash actions.

mod ai_tools;
mod caches;
mod docker;
mod explain;
mod jetbrains;
mod local_models;
mod projects;
mod sizing;
mod temp;
mod toolchains;
mod trash;
mod types;
mod versions;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use rayon::prelude::*;

pub use docker::*;
pub use explain::{explain_path, explain_path_with};
pub(crate) use trash::check_path_not_in_use;
pub use trash::trash_dev_items;
pub use types::*;

static DEV_GENERATION: AtomicU64 = AtomicU64::new(0);
static LATEST_DEV_SCAN: Mutex<Option<DevScanSnapshot>> = Mutex::new(None);
/// Everything the current or last scan has discovered, by id. Filled as items are found, so
/// items can be trashed after a scan is stopped. Only these may be moved to the Trash.
static DISCOVERED: Mutex<BTreeMap<String, DevItem>> = Mutex::new(BTreeMap::new());

fn discovered() -> std::sync::MutexGuard<'static, BTreeMap<String, DevItem>> {
    DISCOVERED.lock().unwrap_or_else(|err| err.into_inner())
}

pub(super) fn discovered_item(id: &str) -> Option<DevItem> {
    discovered().get(id).cloned()
}

/// Cancel any in-flight developer cleanup scan.
pub fn stop_developer_scan() {
    DEV_GENERATION.fetch_add(1, Ordering::AcqRel);
}

/// Return the snapshot from the most recently completed developer cleanup scan.
pub fn latest_dev_snapshot() -> Option<DevScanSnapshot> {
    LATEST_DEV_SCAN
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .clone()
}

/// Remove items that were successfully moved to the Trash from the cached scan snapshot.
pub(super) fn prune_trashed_from_snapshot(outcomes: &[DevTrashOutcome]) {
    let removed_ids: HashSet<&str> = outcomes
        .iter()
        .filter(|outcome| outcome.result.is_ok())
        .map(|outcome| outcome.id.as_str())
        .collect();
    let removed_paths: HashSet<&str> = outcomes
        .iter()
        .filter(|outcome| outcome.result.is_ok())
        .map(|outcome| outcome.path.as_str())
        .collect();

    if removed_ids.is_empty() && removed_paths.is_empty() {
        return;
    }

    discovered().retain(|id, _| !removed_ids.contains(id.as_str()));

    let mut guard = LATEST_DEV_SCAN
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    if let Some(snapshot) = guard.as_mut() {
        snapshot.items.retain(|item| {
            !removed_ids.contains(item.id.as_str())
                && !item
                    .path
                    .as_deref()
                    .is_some_and(|p| removed_paths.contains(p))
        });
    }
}

/// Scan developer temp files, project artifacts, package caches, and AI tool directories.
///
/// Events are streamed via `on_event`. Returning `false` from `on_event` cancels the scan.
pub fn scan_developer(
    config: &DevScanConfig,
    on_event: impl Fn(DevScanEvent) -> bool + Sync,
) -> Result<(), String> {
    let generation = DEV_GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
    let env = DevEnv::current();
    let cache_overrides = caches::CacheOverrides::current();
    let is_cancelled = || DEV_GENERATION.load(Ordering::Acquire) != generation;
    scan_developer_with(
        &env,
        config,
        &cache_overrides,
        &is_cancelled,
        true,
        on_event,
    )
}

pub(crate) fn scan_developer_with(
    env: &DevEnv,
    config: &DevScanConfig,
    cache_overrides: &caches::CacheOverrides,
    is_cancelled: &(dyn Fn() -> bool + Sync),
    store_snapshot: bool,
    on_event: impl Fn(DevScanEvent) -> bool + Sync,
) -> Result<(), String> {
    let listener_alive = AtomicBool::new(true);
    let cancelled = || is_cancelled() || !listener_alive.load(Ordering::Acquire);
    let emit = |event: DevScanEvent| -> bool {
        if !listener_alive.load(Ordering::Acquire) {
            return false;
        }
        if !on_event(event) {
            listener_alive.store(false, Ordering::Release);
            return false;
        }
        true
    };

    let mut items = Vec::new();
    if store_snapshot {
        discovered().clear();
    }

    let detectors: [Box<dyn Fn() -> Vec<DevItem>>; 5] = [
        Box::new(|| temp::detect_temp(env, config, &cancelled)),
        Box::new(|| projects::detect_projects(env, config, &cancelled)),
        Box::new(|| caches::detect_caches_with(env, cache_overrides)),
        Box::new(|| toolchains::detect_toolchains_with(env, cache_overrides, &cancelled)),
        Box::new(|| ai_tools::detect_ai_tools(env, config)),
    ];

    for detect in detectors {
        if cancelled() {
            return Ok(());
        }
        let mut batch = detect();
        if cancelled() {
            return Ok(());
        }
        enforce_safety_belt(&mut batch);
        if !batch.is_empty() {
            if store_snapshot {
                let mut registry = discovered();
                // Checked under the lock so a superseded scan cannot add to a newer one.
                if !cancelled() {
                    for item in &batch {
                        registry
                            .entry(item.id.clone())
                            .or_insert_with(|| item.clone());
                    }
                }
            }
            emit(DevScanEvent::Discovered {
                items: batch.clone(),
            });
            items.extend(batch);
        }
    }

    items.par_iter_mut().for_each(|item| {
        if cancelled() {
            return;
        }
        let Some(path_str) = item.path.as_deref() else {
            return;
        };
        let (allocated_bytes, reclaimable) = if item.safety.selectable() {
            let Some((allocated_bytes, reclaimable)) =
                sizing::measure_reclaimable(Path::new(path_str), &cancelled)
            else {
                return;
            };
            (allocated_bytes, reclaimable)
        } else {
            let Some(allocated_bytes) = sizing::measure_allocated(Path::new(path_str), &cancelled)
            else {
                return;
            };
            (allocated_bytes, ReclaimableSize::NotApplicable)
        };
        item.allocated_bytes = Some(allocated_bytes);
        item.reclaimable = reclaimable;
        if !cancelled() {
            emit(DevScanEvent::Sized {
                id: item.id.clone(),
                allocated_bytes,
                reclaimable,
            });
        }
    });

    if cancelled() {
        return Ok(());
    }

    if store_snapshot {
        let snapshot_items = items
            .into_iter()
            .filter(|item| {
                !matches!(
                    item.kind,
                    DevItemKind::TempEntry | DevItemKind::ClaudeTempSession { .. }
                ) || item
                    .allocated_bytes
                    .is_some_and(|bytes| bytes >= config.temp_min_bytes)
            })
            .collect();
        let mut guard = LATEST_DEV_SCAN
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        *guard = Some(DevScanSnapshot {
            items: snapshot_items,
            scanned_at: env.now_secs,
        });
    }

    emit(DevScanEvent::Done);
    Ok(())
}

/// Never allow a protected path to remain selectable, regardless of which detector produced it.
fn enforce_safety_belt(batch: &mut [DevItem]) {
    for item in batch {
        if item.safety.selectable()
            && item
                .path
                .as_deref()
                .is_some_and(|p| crate::scan::is_protected_path(Path::new(p)))
        {
            item.safety = DevSafety::Keep;
            item.reclaimable = ReclaimableSize::NotApplicable;
        }
    }
}
