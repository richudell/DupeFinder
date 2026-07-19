//! Duplicate detection pipeline. Strictly read-only: files are only ever
//! opened with `File::open` (read access); nothing is created, modified,
//! or deleted anywhere in this module.
//!
//! Pipeline: walk -> group by size -> hash first 16 KiB -> full BLAKE3 hash.
//! Only files that still collide after each stage move on to the next, so
//! most files are never fully read.

use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use globset::GlobSet;
use rayon::prelude::*;
use walkdir::WalkDir;

/// Files whose first PREFIX_LEN bytes match get a full-content hash.
const PREFIX_LEN: u64 = 16 * 1024;
/// Buffer size for full-file streaming reads.
const READ_BUF: usize = 1024 * 1024;

/// Windows attribute bits marking cloud placeholder files (OneDrive etc.)
/// whose contents are not fully present on disk: FILE_ATTRIBUTE_OFFLINE,
/// FILE_ATTRIBUTE_RECALL_ON_OPEN, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS.
/// Hashing one forces its contents to be downloaded, so they are skipped
/// unless the user opts in.
const CLOUD_ATTRS: u32 = 0x1000 | 0x0004_0000 | 0x0040_0000;

fn is_cloud_placeholder(attributes: u32) -> bool {
    attributes & CLOUD_ATTRS != 0
}

#[cfg(windows)]
fn file_attributes(meta: &std::fs::Metadata) -> u32 {
    use std::os::windows::fs::MetadataExt;
    meta.file_attributes()
}

#[cfg(not(windows))]
fn file_attributes(_meta: &std::fs::Metadata) -> u32 {
    0
}

/// (volume, file index, number of hard links) — two paths with the same
/// volume + index are names for the same physical file.
#[cfg(windows)]
fn file_identity(path: &Path) -> Option<(u64, u64, u32)> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle, OPEN_EXISTING,
    };

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // dwDesiredAccess = 0 grants attribute-only access: the file's contents
    // are never read (and a cloud placeholder is never hydrated).
    unsafe {
        let handle = CreateFileW(
            wide.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            std::ptr::null_mut(),
        );
        if handle == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut info: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
        let ok = GetFileInformationByHandle(handle, &mut info);
        CloseHandle(handle);
        if ok == 0 {
            return None;
        }
        Some((
            info.dwVolumeSerialNumber as u64,
            (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
            info.nNumberOfLinks,
        ))
    }
}

#[cfg(not(windows))]
fn file_identity(path: &Path) -> Option<(u64, u64, u32)> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.dev(), meta.ino(), meta.nlink() as u32))
}

#[derive(Debug, Clone)]
pub struct ScanOptions {
    /// Files smaller than this are skipped. Empty files are always skipped.
    pub min_size: u64,
    pub follow_symlinks: bool,
    /// Hash cloud-only placeholder files too, forcing their download.
    pub scan_cloud: bool,
    /// Paths or file names matching any of these globs are skipped; matching
    /// directories are not descended into. Takes precedence over `includes`.
    pub excludes: GlobSet,
    /// When non-empty, only files matching at least one glob are considered.
    /// Applies to files only; directories are always traversed.
    pub includes: GlobSet,
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self {
            min_size: 1,
            follow_symlinks: false,
            scan_cloud: false,
            excludes: GlobSet::empty(),
            includes: GlobSet::empty(),
        }
    }
}

/// Match against the forward-slash form of the full path so patterns like
/// `**/target/**` work on Windows, and against the bare file name so plain
/// `node_modules` or `*.tmp` work too.
fn glob_matches(set: &GlobSet, path: &Path) -> bool {
    let full = path.to_string_lossy().replace('\\', "/");
    if set.is_match(&full) {
        return true;
    }
    path.file_name()
        .is_some_and(|name| set.is_match(Path::new(name)))
}

impl ScanOptions {
    fn excluded(&self, path: &Path) -> bool {
        !self.excludes.is_empty() && glob_matches(&self.excludes, path)
    }

    fn included(&self, path: &Path) -> bool {
        self.includes.is_empty() || glob_matches(&self.includes, path)
    }
}

#[derive(Debug, Clone)]
pub struct DupeGroup {
    /// Size of each file in the group, in bytes.
    pub size: u64,
    pub files: Vec<PathBuf>,
}

impl DupeGroup {
    /// Bytes that could be reclaimed by keeping one copy.
    pub fn wasted(&self) -> u64 {
        self.size * (self.files.len() as u64 - 1)
    }
}

#[derive(Debug, Clone, Default)]
pub struct ScanStats {
    pub files_seen: u64,
    pub candidates: u64,
    pub bytes_hashed: u64,
    pub errors: u64,
    /// Cloud-only placeholder files skipped (would require downloading).
    pub cloud_skipped: u64,
    /// Extra hard-link names for the same physical file, dropped so a
    /// group never counts the same on-disk bytes twice.
    pub hardlinks_collapsed: u64,
    pub elapsed: Duration,
}

pub enum ScanEvent {
    Walking {
        files_seen: u64,
        current: String,
    },
    Hashing {
        /// 1 = prefix hash, 2 = full hash
        phase: u8,
        done: u64,
        total: u64,
        current: String,
    },
    Done {
        groups: Vec<DupeGroup>,
        stats: ScanStats,
    },
    Error(String),
}

pub fn spawn_scan(
    root: PathBuf,
    options: ScanOptions,
    tx: Sender<ScanEvent>,
    cancel: Arc<AtomicBool>,
) {
    std::thread::spawn(move || match scan(&root, &options, &tx, &cancel) {
        Ok(Some((groups, stats))) => {
            let _ = tx.send(ScanEvent::Done { groups, stats });
        }
        Ok(None) => {} // cancelled; app is shutting down
        Err(msg) => {
            let _ = tx.send(ScanEvent::Error(msg));
        }
    });
}

/// Runs the full pipeline. Returns `Ok(None)` if cancelled.
pub fn scan(
    root: &Path,
    options: &ScanOptions,
    tx: &Sender<ScanEvent>,
    cancel: &AtomicBool,
) -> Result<Option<(Vec<DupeGroup>, ScanStats)>, String> {
    let started = Instant::now();
    let meta = std::fs::metadata(root)
        .map_err(|e| format!("cannot access {}: {e}", root.display()))?;
    if !meta.is_dir() {
        return Err(format!("{} is not a directory", root.display()));
    }

    let mut stats = ScanStats::default();

    // ---- Phase 0: walk the tree, collect (path, size) ----
    // Empty files are all trivially identical; not useful to report.
    let min_size = options.min_size.max(1);
    let mut by_size: HashMap<u64, Vec<PathBuf>> = HashMap::new();
    let mut last_sent = Instant::now();
    let walker = WalkDir::new(root)
        .follow_links(options.follow_symlinks)
        .into_iter()
        .filter_entry(|e| e.depth() == 0 || !options.excluded(e.path()));
    for entry in walker {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let entry = match entry {
            Ok(e) => e,
            Err(_) => {
                stats.errors += 1;
                continue;
            }
        };
        if !entry.file_type().is_file() {
            continue;
        }
        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(_) => {
                stats.errors += 1;
                continue;
            }
        };
        stats.files_seen += 1;
        if last_sent.elapsed() > Duration::from_millis(100) {
            last_sent = Instant::now();
            let _ = tx.send(ScanEvent::Walking {
                files_seen: stats.files_seen,
                current: entry.path().display().to_string(),
            });
        }
        if !options.scan_cloud && is_cloud_placeholder(file_attributes(&meta)) {
            stats.cloud_skipped += 1;
            continue;
        }
        let size = meta.len();
        if size >= min_size && options.included(entry.path()) {
            by_size.entry(size).or_default().push(entry.into_path());
        }
    }

    let candidates: Vec<(u64, PathBuf)> = by_size
        .into_iter()
        .filter(|(_, v)| v.len() > 1)
        .flat_map(|(size, v)| v.into_iter().map(move |p| (size, p)))
        .collect();
    let candidates = collapse_hardlinks(candidates, &mut stats.hardlinks_collapsed);
    stats.candidates = candidates.len() as u64;

    let bytes_hashed = AtomicU64::new(0);
    let errors = AtomicU64::new(0);

    // ---- Phase 1: hash the first PREFIX_LEN bytes of every candidate ----
    let prefix_results = par_hash(&candidates, cancel, tx, 1, |path| {
        let mut f = File::open(path)?;
        let mut buf = vec![0u8; PREFIX_LEN as usize];
        let mut filled = 0;
        while filled < buf.len() {
            let n = f.read(&mut buf[filled..])?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        bytes_hashed.fetch_add(filled as u64, Ordering::Relaxed);
        Ok(*blake3::hash(&buf[..filled]).as_bytes())
    });
    let Some(prefix_results) = prefix_results else {
        return Ok(None);
    };

    let mut by_prefix: HashMap<(u64, [u8; 32]), Vec<PathBuf>> = HashMap::new();
    for res in prefix_results {
        match res {
            Some((size, hash, path)) => by_prefix.entry((size, hash)).or_default().push(path),
            None => {
                errors.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    // Files fully covered by the prefix hash are final; larger ones need a
    // full-content hash to confirm.
    let mut groups: Vec<DupeGroup> = Vec::new();
    let mut full_candidates: Vec<(u64, PathBuf)> = Vec::new();
    for ((size, _), files) in by_prefix {
        if files.len() < 2 {
            continue;
        }
        if size <= PREFIX_LEN {
            groups.push(DupeGroup { size, files });
        } else {
            full_candidates.extend(files.into_iter().map(|p| (size, p)));
        }
    }

    // ---- Phase 2: full-content hash ----
    let full_results = par_hash(&full_candidates, cancel, tx, 2, |path| {
        let mut f = File::open(path)?;
        let mut hasher = blake3::Hasher::new();
        let mut buf = vec![0u8; READ_BUF];
        loop {
            if cancel.load(Ordering::Relaxed) {
                // Report as an error to abandon this file quickly; the
                // whole scan is being torn down anyway.
                return Err(std::io::Error::other("cancelled"));
            }
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            bytes_hashed.fetch_add(n as u64, Ordering::Relaxed);
            hasher.update(&buf[..n]);
        }
        Ok(*hasher.finalize().as_bytes())
    });
    let Some(full_results) = full_results else {
        return Ok(None);
    };

    let mut by_full: HashMap<(u64, [u8; 32]), Vec<PathBuf>> = HashMap::new();
    for res in full_results {
        match res {
            Some((size, hash, path)) => by_full.entry((size, hash)).or_default().push(path),
            None => {
                errors.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    groups.extend(
        by_full
            .into_iter()
            .filter(|(_, files)| files.len() > 1)
            .map(|((size, _), files)| DupeGroup { size, files }),
    );

    for g in &mut groups {
        g.files.sort();
    }
    groups.sort_by_key(|g| std::cmp::Reverse(g.wasted()));

    stats.bytes_hashed = bytes_hashed.load(Ordering::Relaxed);
    stats.errors += errors.load(Ordering::Relaxed);
    stats.elapsed = started.elapsed();
    Ok(Some((groups, stats)))
}

/// Drop candidate paths that are extra hard-link names for a physical file
/// already in the list, so duplicate groups only ever contain distinct
/// on-disk copies and "reclaimable" stays honest. Files whose identity can't
/// be read are kept and treated as unique.
fn collapse_hardlinks(
    candidates: Vec<(u64, PathBuf)>,
    collapsed: &mut u64,
) -> Vec<(u64, PathBuf)> {
    let identities: Vec<Option<(u64, u64, u32)>> = candidates
        .par_iter()
        .map(|(_, path)| file_identity(path))
        .collect();
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(candidates.len());
    for (candidate, identity) in candidates.into_iter().zip(identities) {
        if let Some((volume, index, nlinks)) = identity
            && nlinks > 1
            && !seen.insert((volume, index))
        {
            *collapsed += 1;
            continue;
        }
        out.push(candidate);
    }
    out
}

/// A successfully hashed candidate: (file size, content hash, path).
type HashedFile = (u64, [u8; 32], PathBuf);

/// Hash `items` in parallel with rayon, sending throttled progress events.
/// Returns `None` if the scan was cancelled. Per-file failures come back as
/// `None` entries so the caller can count them without aborting the scan.
fn par_hash(
    items: &[(u64, PathBuf)],
    cancel: &AtomicBool,
    tx: &Sender<ScanEvent>,
    phase: u8,
    hash_one: impl Fn(&PathBuf) -> std::io::Result<[u8; 32]> + Sync,
) -> Option<Vec<Option<HashedFile>>> {
    let total = items.len() as u64;
    let done = AtomicU64::new(0);
    let last_sent = std::sync::Mutex::new(Instant::now());

    let results: Vec<Option<HashedFile>> = items
        .par_iter()
        .map(|(size, path)| {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            let out = hash_one(path)
                .ok()
                .map(|hash| (*size, hash, path.clone()));
            let n = done.fetch_add(1, Ordering::Relaxed) + 1;
            if let Ok(mut last) = last_sent.try_lock()
                && last.elapsed() > Duration::from_millis(100)
            {
                *last = Instant::now();
                let _ = tx.send(ScanEvent::Hashing {
                    phase,
                    done: n,
                    total,
                    current: path.display().to_string(),
                });
            }
            out
        })
        .collect();

    if cancel.load(Ordering::Relaxed) {
        None
    } else {
        Some(results)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    struct TempTree(PathBuf);
    impl Drop for TempTree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn write(root: &std::path::Path, name: &str, contents: &[u8]) {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    fn scan_with(root: &Path, options: &ScanOptions) -> (Vec<DupeGroup>, ScanStats) {
        let (tx, _rx) = channel();
        let cancel = AtomicBool::new(false);
        scan(root, options, &tx, &cancel).unwrap().unwrap()
    }

    fn make_tree(tag: &str) -> TempTree {
        let root = std::env::temp_dir().join(format!("dupefinder-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        TempTree(root)
    }

    #[test]
    fn finds_duplicates_and_skips_non_dupes() {
        let tree = make_tree("basic");
        let root = tree.0.clone();

        // Small duplicates (prefix hash is the full hash).
        write(&root, "a1.txt", b"hello world");
        write(&root, "sub/a2.txt", b"hello world");
        // Same size, different content -> not duplicates.
        write(&root, "c1.txt", b"aaaaaaaa");
        write(&root, "c2.txt", b"bbbbbbbb");
        // Unique file.
        write(&root, "b.txt", b"unique contents");
        // Large duplicates spanning the prefix boundary (3 copies).
        let big: Vec<u8> = (0..40_000u32).flat_map(|i| i.to_le_bytes()).collect();
        write(&root, "big1.bin", &big);
        write(&root, "sub/big2.bin", &big);
        write(&root, "sub/deep/big3.bin", &big);
        // Large file matching in the first 16 KiB but not overall.
        let mut near = big.clone();
        let last = near.len() - 1;
        near[last] ^= 0xFF;
        write(&root, "near.bin", &near);
        // Empty files are ignored.
        write(&root, "e1.txt", b"");
        write(&root, "e2.txt", b"");

        let (groups, stats) = scan_with(&tree.0, &ScanOptions::default());

        assert_eq!(groups.len(), 2, "groups: {groups:?}");
        // Sorted by wasted space: the big group (2 extra copies) first.
        assert_eq!(groups[0].files.len(), 3);
        assert_eq!(groups[0].size, 160_000);
        assert_eq!(groups[0].wasted(), 320_000);
        assert_eq!(groups[1].files.len(), 2);
        assert_eq!(groups[1].size, 11);
        assert_eq!(stats.files_seen, 11);
        assert_eq!(stats.errors, 0);
    }

    #[test]
    fn hardlinked_names_are_collapsed() {
        let tree = make_tree("hardlink");
        let root = &tree.0;
        write(root, "orig.dat", b"hardlink me hardlink me");
        write(root, "copy.dat", b"hardlink me hardlink me");
        std::fs::hard_link(root.join("orig.dat"), root.join("link.dat")).unwrap();

        let (groups, stats) = scan_with(root, &ScanOptions::default());
        assert_eq!(stats.hardlinks_collapsed, 1);
        assert_eq!(groups.len(), 1, "groups: {groups:?}");
        // orig+link are one physical file; the group is that file plus copy.
        assert_eq!(groups[0].files.len(), 2);
        assert_eq!(groups[0].wasted(), 23);
    }

    #[test]
    fn cloud_placeholder_attribute_mask() {
        assert!(is_cloud_placeholder(0x0040_0000)); // RECALL_ON_DATA_ACCESS
        assert!(is_cloud_placeholder(0x0004_0000)); // RECALL_ON_OPEN
        assert!(is_cloud_placeholder(0x1000)); // OFFLINE
        assert!(!is_cloud_placeholder(0x20)); // ARCHIVE
        assert!(!is_cloud_placeholder(0x80)); // NORMAL
        // FILE_ATTRIBUTE_PINNED (locally available OneDrive file) is fine.
        assert!(!is_cloud_placeholder(0x8_0000));
    }

    #[test]
    fn rejects_missing_and_non_dir_roots() {
        let (tx, _rx) = channel();
        let cancel = AtomicBool::new(false);
        assert!(
            scan(
                Path::new("Z:/definitely/not/here"),
                &ScanOptions::default(),
                &tx,
                &cancel
            )
            .is_err()
        );
    }

    fn options_tree(tag: &str) -> TempTree {
        let tree = make_tree(tag);
        let root = &tree.0;
        write(root, "small1.txt", b"tiny dupe");
        write(root, "small2.txt", b"tiny dupe");
        let big = vec![0xABu8; 50_000];
        write(root, "big1.bin", &big);
        write(root, "skipme/big2.bin", &big);
        write(root, "keep/big3.bin", &big);
        tree
    }

    #[test]
    fn min_size_skips_small_files() {
        let tree = options_tree("minsize");
        let options = ScanOptions {
            min_size: 1000,
            ..Default::default()
        };
        let (groups, _) = scan_with(&tree.0, &options);
        assert_eq!(groups.len(), 1, "groups: {groups:?}");
        assert_eq!(groups[0].files.len(), 3);
        assert_eq!(groups[0].size, 50_000);
    }

    #[test]
    fn exclude_prunes_directories_by_name() {
        let tree = options_tree("exclude-dir");
        let mut builder = globset::GlobSetBuilder::new();
        builder.add(globset::Glob::new("skipme").unwrap());
        let options = ScanOptions {
            excludes: builder.build().unwrap(),
            ..Default::default()
        };
        let (groups, stats) = scan_with(&tree.0, &options);
        // big2.bin was never even walked, so the big group has 2 files left.
        assert_eq!(stats.files_seen, 4);
        let big = groups.iter().find(|g| g.size == 50_000).unwrap();
        assert_eq!(big.files.len(), 2);
        assert!(big.files.iter().all(|p| !p.components().any(
            |c| c.as_os_str() == "skipme"
        )));
    }

    #[test]
    fn include_limits_to_matching_files() {
        let tree = options_tree("include");
        let mut builder = globset::GlobSetBuilder::new();
        builder.add(globset::Glob::new("*.bin").unwrap());
        let options = ScanOptions {
            includes: builder.build().unwrap(),
            ..Default::default()
        };
        let (groups, _) = scan_with(&tree.0, &options);
        // Only the .bin dupes qualify; the .txt dupes are filtered out, but
        // subdirectories were still traversed to find skipme/big2.bin.
        assert_eq!(groups.len(), 1, "groups: {groups:?}");
        assert_eq!(groups[0].size, 50_000);
        assert_eq!(groups[0].files.len(), 3);
    }

    #[test]
    fn exclude_overrides_include() {
        let tree = options_tree("include-exclude");
        let mut includes = globset::GlobSetBuilder::new();
        includes.add(globset::Glob::new("*.bin").unwrap());
        let mut excludes = globset::GlobSetBuilder::new();
        excludes.add(globset::Glob::new("skipme").unwrap());
        let options = ScanOptions {
            includes: includes.build().unwrap(),
            excludes: excludes.build().unwrap(),
            ..Default::default()
        };
        let (groups, _) = scan_with(&tree.0, &options);
        assert_eq!(groups.len(), 1, "groups: {groups:?}");
        assert_eq!(groups[0].files.len(), 2); // skipme/big2.bin pruned
    }

    #[test]
    fn exclude_matches_file_globs() {
        let tree = options_tree("exclude-glob");
        let mut builder = globset::GlobSetBuilder::new();
        builder.add(globset::Glob::new("*.bin").unwrap());
        let options = ScanOptions {
            excludes: builder.build().unwrap(),
            ..Default::default()
        };
        let (groups, _) = scan_with(&tree.0, &options);
        assert_eq!(groups.len(), 1, "groups: {groups:?}");
        assert_eq!(groups[0].size, 9); // only the small text dupes remain
    }
}
