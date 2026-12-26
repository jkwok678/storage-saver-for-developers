//! Honest reclaimable space measurement that accounts for APFS clones and hardlinks.

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use super::types::ReclaimableSize;

/// Number of shards for concurrent hardlink tracking (power of two).
const LINK_SHARDS: usize = 32;

fn atomic_saturating_add(target: &AtomicU64, value: u64) {
    if value == 0 {
        return;
    }
    let mut current = target.load(Ordering::Relaxed);
    while let Err(next) = target.compare_exchange_weak(
        current,
        current.saturating_add(value),
        Ordering::Relaxed,
        Ordering::Relaxed,
    ) {
        current = next;
    }
}

/// Measure `(allocated_bytes, reclaimable)` for `path` without following symlinks.
///
/// Returns `None` if `cancelled()` fires or `path` cannot be inspected.
pub fn measure_reclaimable(
    path: &Path,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Option<(u64, ReclaimableSize)> {
    if cancelled() {
        return None;
    }
    let meta = fs::symlink_metadata(path).ok()?;
    let file_type = meta.file_type();
    if file_type.is_symlink() || !(file_type.is_file() || file_type.is_dir()) {
        return Some((0, ReclaimableSize::AtLeast(0)));
    }
    platform_impl::measure_reclaimable_impl(path, &meta, file_type.is_file(), cancelled)
}

/// Measure only allocated bytes for `path` without following symlinks.
///
/// Skips per-file private-size lookups (such as macOS `ATTR_CMNEXT_PRIVATESIZE`)
/// when reclaimable space is not applicable or not needed. Returns `None` if
/// `cancelled()` fires or `path` cannot be inspected.
pub fn measure_allocated(path: &Path, cancelled: &(dyn Fn() -> bool + Sync)) -> Option<u64> {
    if cancelled() {
        return None;
    }
    let meta = fs::symlink_metadata(path).ok()?;
    let file_type = meta.file_type();
    if file_type.is_symlink() || !(file_type.is_file() || file_type.is_dir()) {
        return Some(0);
    }
    platform_impl::measure_allocated_impl(path, &meta, file_type.is_file(), cancelled)
}

#[cfg(target_os = "macos")]
mod platform_impl {
    use std::cell::RefCell;
    use std::collections::hash_map::Entry;
    use std::collections::{HashMap, HashSet};
    use std::ffi::{CString, OsStr};
    use std::fs;
    use std::io::{self, ErrorKind};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Mutex, PoisonError};

    use super::{LINK_SHARDS, ReclaimableSize, atomic_saturating_add};
    use crate::platform;

    // Values verified against macOS <sys/attr.h> and <sys/vnode.h>.
    const ATTR_CMN_ERROR: u32 = 0x2000_0000;
    const ATTR_CMNEXT_PRIVATESIZE: u32 = 0x0000_0008;
    const FSOPT_NOFOLLOW: u64 = 0x0000_0001;
    const FSOPT_ATTR_CMN_EXTENDED: u64 = 0x0000_0020;
    const VREG: u32 = 1;
    const VDIR: u32 = 2;

    const BULK_COMMON: u32 = libc::ATTR_CMN_RETURNED_ATTRS
        | libc::ATTR_CMN_NAME
        | libc::ATTR_CMN_DEVID
        | libc::ATTR_CMN_OBJTYPE
        | libc::ATTR_CMN_FILEID
        | ATTR_CMN_ERROR;
    const BULK_FILE: u32 = libc::ATTR_FILE_LINKCOUNT | libc::ATTR_FILE_ALLOCSIZE;

    thread_local! {
        /// Reused across directory reads. `u64` keeps it 8-byte aligned.
        static RECLAIM_BUFFER: RefCell<Vec<u64>> = RefCell::new(vec![0; 64 * 1024 / 8]);
    }

    fn read_u32(bytes: &[u8], at: usize) -> Option<u32> {
        Some(u32::from_ne_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
    }

    fn read_u64(bytes: &[u8], at: usize) -> Option<u64> {
        Some(u64::from_ne_bytes(bytes.get(at..at + 8)?.try_into().ok()?))
    }

    fn read_i64(bytes: &[u8], at: usize) -> Option<i64> {
        Some(i64::from_ne_bytes(bytes.get(at..at + 8)?.try_into().ok()?))
    }

    fn single_file_reclaimable(path: &Path, meta: &fs::Metadata) -> (u64, ReclaimableSize) {
        let fallback = || {
            let alloc = platform::allocated_bytes(path, meta);
            (alloc, ReclaimableSize::UpTo(alloc))
        };
        let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else {
            return fallback();
        };
        let mut request = libc::attrlist {
            bitmapcount: libc::ATTR_BIT_MAP_COUNT,
            reserved: 0,
            commonattr: libc::ATTR_CMN_RETURNED_ATTRS,
            volattr: 0,
            dirattr: 0,
            fileattr: BULK_FILE,
            forkattr: ATTR_CMNEXT_PRIVATESIZE,
        };
        let mut buffer = [0u64; 16];
        let size = std::mem::size_of_val(&buffer);
        // SAFETY: `cpath` is a valid NUL-terminated string, `request` and `buffer` outlive the
        // call, and `size` matches `buffer`'s byte length.
        let rc = unsafe {
            libc::getattrlist(
                cpath.as_ptr(),
                (&raw mut request).cast(),
                buffer.as_mut_ptr().cast(),
                size,
                (FSOPT_NOFOLLOW | FSOPT_ATTR_CMN_EXTENDED) as libc::c_uint,
            )
        };
        if rc != 0 {
            return fallback();
        }
        // SAFETY: `buffer` is initialized memory and `u8` has no alignment requirements.
        let bytes = unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), size) };
        let Some(length) = read_u32(bytes, 0).map(|n| n as usize) else {
            return fallback();
        };
        let Some(entry) = bytes.get(..length) else {
            return fallback();
        };
        let mut at = 4;
        let take_u32 = |at: &mut usize| {
            let value = read_u32(entry, *at);
            *at += 4;
            value
        };
        let Some(_common) = take_u32(&mut at) else {
            return fallback();
        };
        let Some(_vol) = take_u32(&mut at) else {
            return fallback();
        };
        let Some(_dir) = take_u32(&mut at) else {
            return fallback();
        };
        let Some(file) = take_u32(&mut at) else {
            return fallback();
        };
        let Some(fork) = take_u32(&mut at) else {
            return fallback();
        };
        let links = if file & libc::ATTR_FILE_LINKCOUNT != 0 {
            let Some(v) = take_u32(&mut at) else {
                return fallback();
            };
            v
        } else {
            1
        };
        let alloc = if file & libc::ATTR_FILE_ALLOCSIZE != 0 {
            let Some(v) = read_u64(entry, at) else {
                return fallback();
            };
            at += 8;
            v
        } else {
            return fallback();
        };
        let has_priv = fork & ATTR_CMNEXT_PRIVATESIZE != 0;
        let priv_bytes = if has_priv {
            let Some(raw) = read_i64(entry, at) else {
                return fallback();
            };
            u64::try_from(raw).unwrap_or(0).min(alloc)
        } else {
            alloc
        };
        if links > 1 {
            (
                alloc,
                if has_priv {
                    ReclaimableSize::AtLeast(0)
                } else {
                    ReclaimableSize::UpTo(0)
                },
            )
        } else {
            (
                alloc,
                if has_priv {
                    ReclaimableSize::AtLeast(priv_bytes)
                } else {
                    ReclaimableSize::UpTo(alloc)
                },
            )
        }
    }

    enum RawBulkEntry<'a> {
        Dir(&'a OsStr),
        File {
            dev: u32,
            file_id: u64,
            has_id: bool,
            links: u32,
            alloc: u64,
            priv_bytes: Option<u64>,
        },
    }

    fn parse_entry(entry: &[u8]) -> Option<RawBulkEntry<'_>> {
        let mut at = 4;
        let take_u32 = |at: &mut usize| {
            let value = read_u32(entry, *at);
            *at += 4;
            value
        };
        let common = take_u32(&mut at)?;
        let _vol = take_u32(&mut at)?;
        let _dir = take_u32(&mut at)?;
        let file = take_u32(&mut at)?;
        let fork = take_u32(&mut at)?;

        let mut name: &[u8] = &[];
        if common & libc::ATTR_CMN_NAME != 0 {
            let reference = at;
            let offset = read_u32(entry, at)? as i32;
            let length = read_u32(entry, at + 4)? as usize;
            at += 8;
            let start = reference.checked_add_signed(offset as isize)?;
            name = entry.get(start..start.checked_add(length)?)?;
            name = name.strip_suffix(&[0]).unwrap_or(name);
        }
        let has_dev = common & libc::ATTR_CMN_DEVID != 0;
        let dev = if has_dev { take_u32(&mut at)? } else { 0 };
        let kind = if common & libc::ATTR_CMN_OBJTYPE != 0 {
            take_u32(&mut at)?
        } else {
            0
        };
        let has_file_id = common & libc::ATTR_CMN_FILEID != 0;
        let file_id = if has_file_id {
            let value = read_u64(entry, at)?;
            at += 8;
            value
        } else {
            0
        };
        if common & ATTR_CMN_ERROR != 0 {
            let errno = take_u32(&mut at)?;
            if errno != 0 {
                return None;
            }
        }

        match kind {
            VDIR => Some(RawBulkEntry::Dir(OsStr::from_bytes(name))),
            VREG => {
                let links = if file & libc::ATTR_FILE_LINKCOUNT != 0 {
                    take_u32(&mut at)?
                } else {
                    1
                };
                let alloc = if file & libc::ATTR_FILE_ALLOCSIZE != 0 {
                    let value = read_u64(entry, at)?;
                    at += 8;
                    value
                } else {
                    0
                };
                let priv_bytes = if fork & ATTR_CMNEXT_PRIVATESIZE != 0 {
                    let raw = read_i64(entry, at)?;
                    Some(u64::try_from(raw).unwrap_or(0).min(alloc))
                } else {
                    None
                };
                Some(RawBulkEntry::File {
                    dev,
                    file_id,
                    has_id: has_dev && has_file_id,
                    links,
                    alloc,
                    priv_bytes,
                })
            }
            _ => None,
        }
    }

    fn read_dir_reclaimable(
        dir: &Path,
        use_extended: bool,
        mut each: impl FnMut(RawBulkEntry<'_>),
    ) -> io::Result<()> {
        let cpath = CString::new(dir.as_os_str().as_bytes())
            .map_err(|err| io::Error::new(ErrorKind::InvalidInput, err))?;
        // SAFETY: `cpath` is a valid NUL-terminated string.
        let fd = unsafe {
            libc::open(
                cpath.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` was just opened and nothing else owns it.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };

        let mut request = libc::attrlist {
            bitmapcount: libc::ATTR_BIT_MAP_COUNT,
            reserved: 0,
            commonattr: BULK_COMMON,
            volattr: 0,
            dirattr: 0,
            fileattr: BULK_FILE,
            forkattr: if use_extended {
                ATTR_CMNEXT_PRIVATESIZE
            } else {
                0
            },
        };
        let options = if use_extended {
            FSOPT_ATTR_CMN_EXTENDED
        } else {
            0
        };

        RECLAIM_BUFFER.with_borrow_mut(|buffer| {
            let size = buffer.len() * 8;
            loop {
                // SAFETY: `request` and `buffer` outlive the call, and `size` is the buffer's
                // length in bytes.
                let count = unsafe {
                    libc::getattrlistbulk(
                        fd.as_raw_fd(),
                        (&raw mut request).cast(),
                        buffer.as_mut_ptr().cast(),
                        size,
                        options,
                    )
                };
                if count < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(err);
                }
                if count == 0 {
                    return Ok(());
                }
                // SAFETY: the buffer is `size` initialized bytes, and `u8` has no alignment needs.
                let bytes =
                    unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), size) };
                let mut offset = 0;
                for _ in 0..count {
                    let length = read_u32(bytes, offset).unwrap_or(0) as usize;
                    let Some(end) = offset.checked_add(length) else {
                        return Err(io::Error::new(
                            ErrorKind::InvalidData,
                            "getattrlistbulk returned a malformed entry",
                        ));
                    };
                    let Some(entry) = bytes.get(offset..end).filter(|_| length > 0) else {
                        return Err(io::Error::new(
                            ErrorKind::InvalidData,
                            "getattrlistbulk returned a malformed entry",
                        ));
                    };
                    if let Some(parsed) = parse_entry(entry) {
                        each(parsed);
                    }
                    offset = end;
                }
            }
        })
    }

    struct HardlinkRecord {
        expected_links: u32,
        seen_count: u32,
        priv_bytes: u64,
    }

    enum LinkTable {
        Allocated([Mutex<HashSet<(u64, u64)>>; LINK_SHARDS]),
        Reclaimable([Mutex<HashMap<(u64, u64), HardlinkRecord>>; LINK_SHARDS]),
    }

    impl LinkTable {
        fn new(need_reclaimable: bool) -> Self {
            if need_reclaimable {
                Self::Reclaimable(std::array::from_fn(|_| Mutex::new(HashMap::new())))
            } else {
                Self::Allocated(std::array::from_fn(|_| Mutex::new(HashSet::new())))
            }
        }

        /// Record a hardlinked file and return the allocated bytes to count (only on first visit).
        fn record(&self, key: (u64, u64), links: u32, alloc: u64, priv_bytes: u64) -> u64 {
            let shard = (key.1 as usize) & (LINK_SHARDS - 1);
            match self {
                Self::Allocated(shards) => {
                    let mut set = shards[shard].lock().unwrap_or_else(PoisonError::into_inner);
                    if set.insert(key) { alloc } else { 0 }
                }
                Self::Reclaimable(shards) => {
                    let mut map = shards[shard].lock().unwrap_or_else(PoisonError::into_inner);
                    match map.entry(key) {
                        Entry::Vacant(slot) => {
                            slot.insert(HardlinkRecord {
                                expected_links: links,
                                seen_count: 1,
                                priv_bytes,
                            });
                            alloc
                        }
                        Entry::Occupied(mut slot) => {
                            let record = slot.get_mut();
                            record.seen_count = record.seen_count.saturating_add(1);
                            0
                        }
                    }
                }
            }
        }

        fn reclaimable_hardlinks(self) -> u64 {
            match self {
                Self::Allocated(_) => 0,
                Self::Reclaimable(shards) => {
                    let mut total = 0u64;
                    for shard in shards {
                        let map = shard.into_inner().unwrap_or_else(PoisonError::into_inner);
                        for record in map.into_values() {
                            if record.seen_count >= record.expected_links {
                                total = total.saturating_add(record.priv_bytes);
                            }
                        }
                    }
                    total
                }
            }
        }
    }

    #[derive(Default)]
    struct DirBatch {
        alloc: u64,
        reclaim: u64,
        links: Vec<((u64, u64), u32, u64, u64)>,
        dirs: Vec<PathBuf>,
    }

    struct SharedWalk<'a> {
        total_alloc: AtomicU64,
        total_reclaim: AtomicU64,
        links: LinkTable,
        need_reclaimable: bool,
        priv_supported: AtomicBool,
        stopped: AtomicBool,
        cancelled: &'a (dyn Fn() -> bool + Sync),
    }

    impl SharedWalk<'_> {
        fn is_cancelled(&self) -> bool {
            if self.stopped.load(Ordering::Relaxed) {
                return true;
            }
            if (self.cancelled)() {
                self.stopped.store(true, Ordering::Relaxed);
                return true;
            }
            false
        }
    }

    fn read_dir_batch(
        dir: &Path,
        use_extended: bool,
        shared: &SharedWalk<'_>,
    ) -> (DirBatch, io::Result<()>) {
        let mut batch = DirBatch::default();
        let result = read_dir_reclaimable(dir, use_extended, |entry| match entry {
            RawBulkEntry::Dir(name) => {
                if name == OsStr::new(".") || name == OsStr::new("..") {
                    return;
                }
                let child = dir.join(name);
                if !platform::is_excluded(&child) {
                    batch.dirs.push(child);
                }
            }
            RawBulkEntry::File {
                dev,
                file_id,
                has_id,
                links,
                alloc,
                priv_bytes,
            } => {
                let priv_bytes = if shared.need_reclaimable {
                    match priv_bytes {
                        Some(p) => p,
                        None => {
                            if use_extended {
                                shared.priv_supported.store(false, Ordering::Relaxed);
                            }
                            alloc
                        }
                    }
                } else {
                    0
                };
                if links <= 1 {
                    batch.alloc = batch.alloc.saturating_add(alloc);
                    if shared.need_reclaimable {
                        batch.reclaim = batch.reclaim.saturating_add(priv_bytes);
                    }
                } else if has_id {
                    batch
                        .links
                        .push(((u64::from(dev), file_id), links, alloc, priv_bytes));
                } else {
                    // Without a file id we cannot prove all hardlinks are inside this tree.
                    batch.alloc = batch.alloc.saturating_add(alloc);
                }
            }
        });
        (batch, result)
    }

    fn visit<'s>(scope: &rayon::Scope<'s>, shared: &'s SharedWalk<'s>, mut dir: PathBuf) {
        loop {
            if shared.is_cancelled() {
                return;
            }
            let use_extended =
                shared.need_reclaimable && shared.priv_supported.load(Ordering::Relaxed);
            let (mut batch, result) = read_dir_batch(&dir, use_extended, shared);
            if let Err(err) = result
                && use_extended
                && matches!(
                    err.raw_os_error(),
                    Some(libc::EINVAL | libc::ENOTSUP | libc::EOPNOTSUPP)
                )
            {
                shared.priv_supported.store(false, Ordering::Relaxed);
                batch = read_dir_batch(&dir, false, shared).0;
            }

            if shared.is_cancelled() {
                return;
            }

            let mut local_alloc = batch.alloc;
            for (key, links, alloc, priv_bytes) in batch.links {
                local_alloc =
                    local_alloc.saturating_add(shared.links.record(key, links, alloc, priv_bytes));
            }
            atomic_saturating_add(&shared.total_alloc, local_alloc);
            if shared.need_reclaimable {
                atomic_saturating_add(&shared.total_reclaim, batch.reclaim);
            }

            let mut dirs = batch.dirs.into_iter();
            let Some(first) = dirs.next() else {
                return;
            };
            for child in dirs {
                scope.spawn(move |scope| visit(scope, shared, child));
            }
            dir = first;
        }
    }

    fn walk_dir(
        path: &Path,
        need_reclaimable: bool,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Option<(u64, u64, bool)> {
        let shared = SharedWalk {
            total_alloc: AtomicU64::new(0),
            total_reclaim: AtomicU64::new(0),
            links: LinkTable::new(need_reclaimable),
            need_reclaimable,
            priv_supported: AtomicBool::new(need_reclaimable),
            stopped: AtomicBool::new(false),
            cancelled,
        };

        rayon::scope(|scope| visit(scope, &shared, path.to_path_buf()));

        if shared.stopped.into_inner() || cancelled() {
            return None;
        }

        let total_alloc = shared.total_alloc.into_inner();
        let total_reclaim = shared
            .total_reclaim
            .into_inner()
            .saturating_add(shared.links.reclaimable_hardlinks());
        let priv_supported = shared.priv_supported.into_inner();
        Some((total_alloc, total_reclaim, priv_supported))
    }

    pub(super) fn measure_reclaimable_impl(
        path: &Path,
        meta: &fs::Metadata,
        is_file: bool,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Option<(u64, ReclaimableSize)> {
        if is_file {
            return Some(single_file_reclaimable(path, meta));
        }
        let (total_alloc, total_reclaim, priv_supported) = walk_dir(path, true, cancelled)?;
        Some((
            total_alloc,
            if priv_supported {
                ReclaimableSize::AtLeast(total_reclaim)
            } else {
                ReclaimableSize::UpTo(total_reclaim)
            },
        ))
    }

    pub(super) fn measure_allocated_impl(
        path: &Path,
        meta: &fs::Metadata,
        is_file: bool,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Option<u64> {
        if is_file {
            return Some(platform::allocated_bytes(path, meta));
        }
        let (total_alloc, _, _) = walk_dir(path, false, cancelled)?;
        Some(total_alloc)
    }
}

#[cfg(windows)]
mod platform_impl {
    use std::collections::HashSet;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Mutex, PoisonError};

    use super::{LINK_SHARDS, ReclaimableSize, atomic_saturating_add};
    use crate::platform::{self, BulkEntry, FileKey};

    struct SharedWalk<'a> {
        total_alloc: AtomicU64,
        seen: [Mutex<HashSet<FileKey>>; LINK_SHARDS],
        stopped: AtomicBool,
        cancelled: &'a (dyn Fn() -> bool + Sync),
    }

    impl SharedWalk<'_> {
        fn is_cancelled(&self) -> bool {
            if self.stopped.load(Ordering::Relaxed) {
                return true;
            }
            if (self.cancelled)() {
                self.stopped.store(true, Ordering::Relaxed);
                return true;
            }
            false
        }

        fn insert_link(&self, key: FileKey) -> bool {
            let shard = (key.1 as usize) & (LINK_SHARDS - 1);
            self.seen[shard]
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(key)
        }
    }

    fn visit<'s>(scope: &rayon::Scope<'s>, shared: &'s SharedWalk<'s>, mut dir: PathBuf) {
        loop {
            if shared.is_cancelled() {
                return;
            }
            let mut local_alloc = 0u64;
            let mut keyed = Vec::new();
            let mut dirs = Vec::new();
            let _ = platform::read_dir_bulk(&dir, |entry| match entry {
                BulkEntry::Folder(name) => {
                    if name == "." || name == ".." {
                        return;
                    }
                    let child = dir.join(name);
                    if !platform::is_excluded(&child) {
                        dirs.push(child);
                    }
                }
                BulkEntry::File { bytes, key, .. } => {
                    if let Some(key) = key {
                        keyed.push((key, bytes));
                    } else {
                        local_alloc = local_alloc.saturating_add(bytes);
                    }
                }
                BulkEntry::Other | BulkEntry::Error(_) => {}
            });

            if shared.is_cancelled() {
                return;
            }

            for (key, bytes) in keyed {
                if shared.insert_link(key) {
                    local_alloc = local_alloc.saturating_add(bytes);
                }
            }
            atomic_saturating_add(&shared.total_alloc, local_alloc);

            let mut iter = dirs.into_iter();
            let Some(first) = iter.next() else {
                return;
            };
            for child in iter {
                scope.spawn(move |scope| visit(scope, shared, child));
            }
            dir = first;
        }
    }

    pub(super) fn measure_allocated_impl(
        path: &Path,
        meta: &fs::Metadata,
        is_file: bool,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Option<u64> {
        if is_file {
            return Some(platform::allocated_bytes(path, meta));
        }

        let shared = SharedWalk {
            total_alloc: AtomicU64::new(0),
            seen: std::array::from_fn(|_| Mutex::new(HashSet::new())),
            stopped: AtomicBool::new(false),
            cancelled,
        };

        rayon::scope(|scope| visit(scope, &shared, path.to_path_buf()));

        if shared.stopped.into_inner() || cancelled() {
            return None;
        }

        Some(shared.total_alloc.into_inner())
    }

    pub(super) fn measure_reclaimable_impl(
        path: &Path,
        meta: &fs::Metadata,
        is_file: bool,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Option<(u64, ReclaimableSize)> {
        measure_allocated_impl(path, meta, is_file, cancelled)
            .map(|alloc| (alloc, ReclaimableSize::UpTo(alloc)))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    fn make_test_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "storage-saver-sizing-{label}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn missing_and_cancelled_return_none() {
        let missing = Path::new("/this/path/should/not/exist/storage-saver-sizing");
        assert_eq!(measure_reclaimable(missing, &|| false), None);
        assert_eq!(measure_reclaimable(missing, &|| true), None);
        assert_eq!(measure_allocated(missing, &|| false), None);
        assert_eq!(measure_allocated(missing, &|| true), None);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_returns_zero_without_following() {
        use std::os::unix::fs::symlink;

        let dir = make_test_dir("sym");
        let target = dir.join("target.bin");
        fs::write(&target, vec![1u8; 64 * 1024]).unwrap();
        let link = dir.join("link.bin");
        symlink(&target, &link).unwrap();

        assert_eq!(
            measure_reclaimable(&link, &|| false),
            Some((0, ReclaimableSize::AtLeast(0)))
        );
        assert_eq!(measure_allocated(&link, &|| false), Some(0));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancellation_mid_walk_returns_none() {
        let dir = make_test_dir("cancel-mid");
        for i in 0..32 {
            let sub = dir.join(format!("sub-{i:02}"));
            fs::create_dir_all(&sub).unwrap();
            fs::write(sub.join("data.bin"), vec![0x42u8; 4096]).unwrap();
        }

        let checks = AtomicUsize::new(0);
        let cancel_after_two = || checks.fetch_add(1, Ordering::Relaxed) >= 2;
        assert_eq!(measure_reclaimable(&dir, &cancel_after_two), None);

        let checks = AtomicUsize::new(0);
        let cancel_after_two = || checks.fetch_add(1, Ordering::Relaxed) >= 2;
        assert_eq!(measure_allocated(&dir, &cancel_after_two), None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn measures_hardlinks_and_clones_honestly() {
        let dir = make_test_dir("hl");
        let inside = dir.join("inside");
        fs::create_dir_all(&inside).unwrap();

        // Unique file: allocated and reclaimable should match.
        let unique = inside.join("unique.bin");
        fs::write(&unique, vec![7u8; 64 * 1024]).unwrap();
        let (alloc, rec) = measure_reclaimable(&unique, &|| false).unwrap();
        assert!(alloc >= 64 * 1024);
        assert!(matches!(rec, ReclaimableSize::AtLeast(n) if n >= 64 * 1024));
        assert_eq!(measure_allocated(&unique, &|| false), Some(alloc));

        // Hardlink entirely inside `inside`: counted once in alloc and once in reclaim.
        let hl_a = inside.join("hl_a.bin");
        let hl_b = inside.join("hl_b.bin");
        fs::write(&hl_a, vec![3u8; 64 * 1024]).unwrap();
        fs::hard_link(&hl_a, &hl_b).unwrap();

        // Hardlink escaping `inside`: counted in alloc, NOT in reclaim.
        let ext_a = inside.join("ext_a.bin");
        let ext_b = dir.join("ext_b.bin");
        fs::write(&ext_a, vec![5u8; 64 * 1024]).unwrap();
        fs::hard_link(&ext_a, &ext_b).unwrap();

        let (dir_alloc, dir_rec) = measure_reclaimable(&inside, &|| false).unwrap();
        assert_eq!(measure_allocated(&inside, &|| false), Some(dir_alloc));
        let single_alloc = measure_reclaimable(&unique, &|| false).unwrap().0;
        assert!(dir_alloc >= single_alloc * 3);
        let rec_bytes = dir_rec.conservative_bytes().unwrap();
        // `unique` + `hl_{a,b}` are reclaimable, `ext_a` is not.
        assert!(rec_bytes >= single_alloc * 2);
        assert!(rec_bytes < dir_alloc);

        // Single hardlinked file reports 0 reclaimable.
        let (_ea, ext_rec) = measure_reclaimable(&ext_a, &|| false).unwrap();
        assert_eq!(ext_rec.conservative_bytes(), Some(0));

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn hardlinks_across_subdirectories_match_between_reclaimable_and_allocated() {
        let dir = make_test_dir("hl-parallel");
        let inside = dir.join("inside");
        let subdirs: Vec<PathBuf> = (0..16)
            .map(|i| {
                let sub = inside.join(format!("branch-{i:02}")).join("leaf");
                fs::create_dir_all(&sub).unwrap();
                sub
            })
            .collect();

        // 4 unique files in different branches.
        let unique_0 = subdirs[0].join("unique.bin");
        fs::write(&unique_0, vec![1u8; 64 * 1024]).unwrap();
        for &idx in &[4, 8, 12] {
            fs::write(subdirs[idx].join("unique.bin"), vec![2u8; 64 * 1024]).unwrap();
        }
        let unit = measure_reclaimable(&unique_0, &|| false).unwrap().0;

        // 2-link internal hardlink spread across branch-01 and branch-11.
        let pair_a = subdirs[1].join("pair.bin");
        fs::write(&pair_a, vec![3u8; 64 * 1024]).unwrap();
        fs::hard_link(&pair_a, subdirs[11].join("pair.bin")).unwrap();

        // 3-link internal hardlink spread across branch-02, branch-07, and branch-15.
        let triple_a = subdirs[2].join("triple.bin");
        fs::write(&triple_a, vec![4u8; 64 * 1024]).unwrap();
        fs::hard_link(&triple_a, subdirs[7].join("triple.bin")).unwrap();
        fs::hard_link(&triple_a, subdirs[15].join("triple.bin")).unwrap();

        // Escaping hardlink: 2 links inside (branch-03, branch-13) + 1 outside.
        let esc_a = subdirs[3].join("escape.bin");
        fs::write(&esc_a, vec![5u8; 64 * 1024]).unwrap();
        fs::hard_link(&esc_a, subdirs[13].join("escape.bin")).unwrap();
        fs::hard_link(&esc_a, dir.join("escape-outside.bin")).unwrap();

        // Expected: 4 unique + 1 pair + 1 triple + 1 escaping = 7 * unit allocated;
        // 4 unique + 1 pair + 1 triple = 6 * unit reclaimable.
        let (dir_alloc, dir_rec) = measure_reclaimable(&inside, &|| false).unwrap();
        let alloc_only = measure_allocated(&inside, &|| false).unwrap();

        assert_eq!(dir_alloc, unit * 7);
        assert_eq!(alloc_only, dir_alloc);
        assert_eq!(dir_rec, ReclaimableSize::AtLeast(unit * 6));

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn apfs_clones_in_subdirectories_report_allocated_and_zero_reclaimable() {
        let dir = make_test_dir("clones-parallel");
        let inside = dir.join("inside");
        let outside = dir.join("outside");
        fs::create_dir_all(&outside).unwrap();

        let subdirs: Vec<PathBuf> = (0..8)
            .map(|i| {
                let sub = inside.join(format!("dir-{i:02}"));
                fs::create_dir_all(&sub).unwrap();
                sub
            })
            .collect();

        let orig = outside.join("orig.bin");
        fs::write(&orig, vec![0xCDu8; 256 * 1024]).unwrap();

        // Try creating an APFS clone; skip gracefully if the test filesystem does not support it.
        let first_clone = subdirs[0].join("clone.bin");
        let Ok(status) = std::process::Command::new("cp")
            .args(["-c"])
            .arg(&orig)
            .arg(&first_clone)
            .status()
        else {
            let _ = fs::remove_dir_all(&dir);
            return;
        };
        if !status.success() {
            let _ = fs::remove_dir_all(&dir);
            return;
        }

        // More APFS clones in separate subdirectories.
        for sub in &subdirs[1..5] {
            let status = std::process::Command::new("cp")
                .args(["-c"])
                .arg(&orig)
                .arg(sub.join("clone.bin"))
                .status()
                .unwrap();
            assert!(status.success());
        }

        // An APFS clone hardlinked across two subdirectories inside `inside`:
        // counted once in allocated, 0 in reclaimable because extents are shared with `orig`.
        let linked_clone = subdirs[5].join("linked-clone.bin");
        let status = std::process::Command::new("cp")
            .args(["-c"])
            .arg(&orig)
            .arg(&linked_clone)
            .status()
            .unwrap();
        assert!(status.success());
        fs::hard_link(&linked_clone, subdirs[6].join("linked-clone.bin")).unwrap();

        // One genuinely unique file in subdir 7.
        let unique = subdirs[7].join("unique.bin");
        fs::write(&unique, vec![0xEFu8; 256 * 1024]).unwrap();

        let unit = measure_reclaimable(&unique, &|| false).unwrap().0;
        let (dir_alloc, dir_rec) = measure_reclaimable(&inside, &|| false).unwrap();
        let alloc_only = measure_allocated(&inside, &|| false).unwrap();

        // 5 single clones + 1 deduplicated hardlinked clone + 1 unique = 7 * unit allocated.
        assert_eq!(dir_alloc, unit * 7);
        assert_eq!(alloc_only, dir_alloc);
        // Only the unique file is reclaimable.
        assert_eq!(dir_rec, ReclaimableSize::AtLeast(unit));

        let _ = fs::remove_dir_all(&dir);
    }
}
