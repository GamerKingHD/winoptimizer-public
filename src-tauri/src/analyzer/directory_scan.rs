//! Batched Windows directory fallback for non-volume and non-elevated scans.
//!
//! `FileIdExtdDirectoryInfo` supplies names, file IDs, logical sizes,
//! allocation sizes, and attributes in one call.  This avoids the old
//! per-file metadata round trip while preserving the no-follow-reparse rule.

use super::disk_usage::{
    should_skip_directory, DiskCacheSource, DiskDiagnostics, DiskReconciliation, DiskScanSource,
    ScanStatus, StorageTier, TreeDiskNode, NODE_FLAG_COMPRESSED, NODE_FLAG_REPARSE,
    NODE_FLAG_SPARSE,
};
use rayon::prelude::*;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use windows::core::{HRESULT, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, ERROR_NO_MORE_FILES};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FileIdBothDirectoryInfo, FileIdBothDirectoryRestartInfo, FileIdExtdDirectoryInfo,
    FileIdExtdDirectoryRestartInfo, GetFileInformationByHandleEx, FILE_ATTRIBUTE_COMPRESSED,
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SPARSE_FILE,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_BOTH_DIR_INFO,
    FILE_ID_EXTD_DIR_INFO, FILE_LIST_DIRECTORY, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, OPEN_EXISTING,
};
const DIRECTORY_BUFFER_SIZE: usize = 8 * 1024;

#[derive(Debug, Default)]
struct Counters {
    read_ahead: Option<ReadAhead>,
    skipped: AtomicU64,
    inaccessible: AtomicU64,
    reparse: AtomicU64,
    depth_limited: AtomicU64,
}

// Cold directory opens can each fault a different MFT page. Sample the
// first directories and ask NTFS for a sequential read only if many more
// opens are pending in a compact record range. Never use USN data as results.
#[derive(Debug)]
struct ReadAhead {
    drive: char,
    started: std::time::Instant,
    opened: AtomicU64,
    pending: AtomicU64,
    first: AtomicU64,
    last: AtomicU64,
}

impl ReadAhead {
    fn new(root: &Path, tier: StorageTier) -> Option<Self> {
        if !matches!(tier, StorageTier::SSD | StorageTier::NVMe) {
            return None;
        }
        let std::path::Component::Prefix(prefix) = root.components().next()? else {
            return None;
        };
        let std::path::Prefix::Disk(drive) = prefix.kind() else {
            return None;
        };
        Some(Self {
            drive: drive as char,
            started: std::time::Instant::now(),
            opened: 0.into(),
            pending: 0.into(),
            first: u64::MAX.into(),
            last: 0.into(),
        })
    }
    fn observe(&self, children: &[TreeDiskNode], cancel: &AtomicBool) {
        let n = self.opened.fetch_add(1, Ordering::Relaxed);
        if n >= 256 {
            return;
        }
        let mut count = 0;
        let mut first = u64::MAX;
        let mut last = 0;
        for child in children {
            if child.is_directory && child.flags & NODE_FLAG_REPARSE == 0 && !child.is_truncated {
                let id = child.file_id & 0x0000_ffff_ffff_ffff;
                first = first.min(id);
                last = last.max(id);
                count += 1;
            }
        }
        if count > 0 {
            self.first.fetch_min(first, Ordering::Relaxed);
            self.last.fetch_max(last, Ordering::Relaxed);
            self.pending.fetch_add(count, Ordering::Relaxed);
        }
        if n == 255
            && self.started.elapsed().as_millis() >= 10
            && self.pending.load(Ordering::Relaxed) >= 512
        {
            let first = self.first.load(Ordering::Relaxed);
            let last = self.last.load(Ordering::Relaxed);
            if last.saturating_sub(first) <= 65536 {
                super::usn_journal::read_ahead(self.drive, first, last, cancel);
            }
        }
    }
}

#[derive(Debug)]
pub(crate) struct DirectoryEntry {
    pub(crate) name: String,
    pub(crate) file_id: u64,
    pub(crate) logical_size: u64,
    pub(crate) allocated_size: u64,
    pub(crate) attributes: u32,
}
pub(crate) fn scan(
    root: &Path,
    max_depth: u32,
    cancel_flag: &AtomicBool,
    progress: &AtomicU64,
    tier: StorageTier,
) -> (TreeDiskNode, ScanStatus, DiskDiagnostics) {
    let counters = Counters {
        read_ahead: ReadAhead::new(root, tier),
        ..Counters::default()
    };
    let root_name = root
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| root.to_string_lossy().to_string());
    let walk = |parallel| {
        scan_directory(
            root.to_path_buf(),
            root_name,
            1,
            max_depth,
            cancel_flag,
            progress,
            &counters,
            parallel,
        )
    };
    // A private pool bounds outstanding I/O without occupying the global Rayon pool.
    // Unprivileged volume probes often return Unknown, even for local NVMe.
    let workers = match tier {
        StorageTier::HDD => 1,
        StorageTier::SSD => tier.max_concurrency(),
        StorageTier::Unknown | StorageTier::NVMe => {
            std::thread::available_parallelism().map_or(4, |n| n.get().min(12))
        }
    };
    let pool = if workers > 1 {
        rayon::ThreadPoolBuilder::new()
            .num_threads(workers)
            .build()
            .ok()
    } else {
        None
    };
    let tree = match pool {
        Some(pool) => pool.install(|| walk(true)),
        None => walk(false),
    };
    let cancelled = cancel_flag.load(Ordering::Relaxed);
    let partial = cancelled
        || counters.skipped.load(Ordering::Relaxed) > 0
        || counters.inaccessible.load(Ordering::Relaxed) > 0
        || counters.reparse.load(Ordering::Relaxed) > 0
        || counters.depth_limited.load(Ordering::Relaxed) > 0;
    let status = if cancelled {
        ScanStatus::Cancelled
    } else if partial {
        ScanStatus::Partial
    } else {
        ScanStatus::Complete
    };
    let inaccessible = counters.inaccessible.load(Ordering::Relaxed);
    let mut messages = Vec::new();
    if inaccessible > 0 {
        messages.push(format!(
            "{} directory batches could not be read",
            inaccessible
        ));
    }
    if counters.depth_limited.load(Ordering::Relaxed) > 0 {
        messages.push("The selected depth left some directories unexplored".into());
    }
    let diagnostics = DiskDiagnostics {
        source: DiskScanSource::Win32,
        cache_source: DiskCacheSource::Fresh,
        reconciliation: DiskReconciliation::Unavailable,
        elapsed_ms: 0,
        partial_scan: partial,
        access_denied: inaccessible > 0,
        skipped_records: counters
            .skipped
            .load(Ordering::Relaxed)
            .saturating_add(counters.depth_limited.load(Ordering::Relaxed)),
        reparse_points: counters.reparse.load(Ordering::Relaxed),
        messages,
    };
    (tree, status, diagnostics)
}

#[expect(
    clippy::too_many_arguments,
    reason = "Keep the recursive walk's shared state borrowed and its scheduling mode explicit"
)]
fn scan_directory(
    path: PathBuf,
    name: String,
    depth: u32,
    max_depth: u32,
    cancel_flag: &AtomicBool,
    progress: &AtomicU64,
    counters: &Counters,
    parallel: bool,
) -> TreeDiskNode {
    let mut node = TreeDiskNode {
        // Win32 snapshots reconstruct paths from parent IDs on demand.
        path: String::new(),
        name,
        size_bytes: 0,
        allocated_size_bytes: 0,
        file_id: 0,
        file_count: 0,
        is_directory: true,
        is_truncated: false,
        flags: 0,
        detail: None,
        children: Vec::new(),
    };
    if cancel_flag.load(Ordering::Relaxed) {
        return node;
    }

    let entries = match enumerate_directory(&path, cancel_flag) {
        Ok(entries) => entries,
        Err(_) => {
            counters.inaccessible.fetch_add(1, Ordering::Relaxed);
            return node;
        }
    };
    node.children.reserve(entries.len());
    let mut local_files = 0;
    let mut descend = false;
    for entry in entries {
        if cancel_flag.load(Ordering::Relaxed) {
            node.is_truncated = true;
            break;
        }
        let is_directory = entry.attributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0;
        let is_reparse = entry.attributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0;
        if is_directory && should_skip_directory(&entry.name) {
            counters.skipped.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        if is_reparse {
            counters.reparse.fetch_add(1, Ordering::Relaxed);
        }

        let flags = if is_reparse { NODE_FLAG_REPARSE } else { 0 }
            | if entry.attributes & FILE_ATTRIBUTE_SPARSE_FILE.0 != 0 {
                NODE_FLAG_SPARSE
            } else {
                0
            }
            | if entry.attributes & FILE_ATTRIBUTE_COMPRESSED.0 != 0 {
                NODE_FLAG_COMPRESSED
            } else {
                0
            };

        let mut child = TreeDiskNode {
            path: String::new(),
            name: entry.name,
            size_bytes: entry.logical_size,
            allocated_size_bytes: entry.allocated_size,
            file_id: entry.file_id,
            file_count: if is_directory { 0 } else { 1 },
            is_directory,
            is_truncated: false,
            flags,
            detail: None,
            children: Vec::new(),
        };

        if !is_directory {
            local_files += 1;
        } else if !is_reparse {
            if depth >= max_depth {
                counters.depth_limited.fetch_add(1, Ordering::Relaxed);
                child.is_truncated = true;
            } else {
                descend = true;
            }
        }
        node.children.push(child);
    }

    if let Some(hint) = &counters.read_ahead {
        hint.observe(&node.children, cancel_flag);
    }
    if local_files != 0 {
        progress.fetch_add(local_files, Ordering::Relaxed);
    }
    // Each task writes its original slot. Stable sorting then preserves the
    // serial traversal order for equal keys and hence hard-link ownership.
    if descend {
        let visit = |child: &mut TreeDiskNode| {
            if child.is_directory
                && child.flags & NODE_FLAG_REPARSE == 0
                && !cancel_flag.load(Ordering::Relaxed)
            {
                *child = scan_directory(
                    path.join(&child.name),
                    std::mem::take(&mut child.name),
                    depth + 1,
                    max_depth,
                    cancel_flag,
                    progress,
                    counters,
                    parallel,
                );
            }
        };
        if node.children.len() == 1 || !parallel {
            node.children.iter_mut().for_each(visit);
        } else {
            node.children.par_iter_mut().for_each(visit);
        }
    }
    if node.children.len() > 1 {
        node.children.sort_by_cached_key(|child| {
            (
                std::cmp::Reverse(child.allocated_size_bytes),
                child.name.to_lowercase(),
            )
        });
    }
    for child in &node.children {
        node.size_bytes = node.size_bytes.saturating_add(child.size_bytes);
        node.allocated_size_bytes = node
            .allocated_size_bytes
            .saturating_add(child.allocated_size_bytes);
        node.file_count = node.file_count.saturating_add(child.file_count);
    }
    node
}

fn enumerate_directory(path: &Path, cancel: &AtomicBool) -> Result<Vec<DirectoryEntry>, String> {
    let handle = open_directory(path)?;
    // The borrow ends before recursion, so each worker only needs one buffer.
    #[repr(align(8))]
    struct DirectoryBuffer([u8; DIRECTORY_BUFFER_SIZE]);
    thread_local! {
        static BUFFER: std::cell::RefCell<DirectoryBuffer> = const { std::cell::RefCell::new(DirectoryBuffer([0; DIRECTORY_BUFFER_SIZE])) };
    }
    let result =
        BUFFER.with_borrow_mut(|buffer| enumerate_with_handle(handle, &mut buffer.0, cancel));
    unsafe {
        let _ = CloseHandle(handle);
    }
    result
}
fn open_directory(path: &Path) -> Result<windows::Win32::Foundation::HANDLE, String> {
    use std::os::windows::ffi::OsStrExt;

    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.push(0);
    unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_LIST_DIRECTORY.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )
    }
    .map_err(|error| format!("unable to open directory {}: {}", path.display(), error))
}

fn enumerate_with_handle(
    handle: windows::Win32::Foundation::HANDLE,
    buffer: &mut [u8],
    cancel: &AtomicBool,
) -> Result<Vec<DirectoryEntry>, String> {
    let mut entries = Vec::new();
    // Avoid requesting DOS short names. Restart using the original layout
    // on older providers or when a 128-bit ID cannot fit our snapshot.
    let mut extended = true;
    let mut restart = true;
    'batch: while !cancel.load(Ordering::Relaxed) {
        let information_class = match (extended, restart) {
            (true, true) => FileIdExtdDirectoryRestartInfo,
            (true, false) => FileIdExtdDirectoryInfo,
            (false, true) => FileIdBothDirectoryRestartInfo,
            (false, false) => FileIdBothDirectoryInfo,
        };
        let result = unsafe {
            GetFileInformationByHandleEx(
                handle,
                information_class,
                buffer.as_mut_ptr() as *mut c_void,
                u32::try_from(buffer.len()).map_err(|_| "directory buffer is too large")?,
            )
        };
        if let Err(error) = result {
            if !restart && error.code() == HRESULT::from_win32(ERROR_NO_MORE_FILES.0) {
                break;
            }
            if extended && restart {
                extended = false;
                continue;
            }
            return Err(format!("directory batch enumeration failed: {}", error));
        }
        let mut offset = 0usize;

        loop {
            // Both layouts have the same fixed prefix through EaSize.
            let (id_offset, name_offset) = if extended {
                (
                    std::mem::offset_of!(FILE_ID_EXTD_DIR_INFO, FileId),
                    std::mem::offset_of!(FILE_ID_EXTD_DIR_INFO, FileName),
                )
            } else {
                (
                    std::mem::offset_of!(FILE_ID_BOTH_DIR_INFO, FileId),
                    std::mem::offset_of!(FILE_ID_BOTH_DIR_INFO, FileName),
                )
            };
            if offset + name_offset > buffer.len()
                || offset + std::mem::size_of::<FILE_ID_EXTD_DIR_INFO>() > buffer.len()
            {
                return Err("directory batch record header is truncated".into());
            }
            let record = unsafe {
                std::ptr::read_unaligned(buffer.as_ptr().add(offset) as *const FILE_ID_EXTD_DIR_INFO)
            };
            if extended && record.FileId.Identifier[8..].iter().any(|&b| b != 0) {
                extended = false;
                restart = true;
                entries.clear();
                continue 'batch;
            }
            let id_start = offset + id_offset;
            let file_id = u64::from_le_bytes(buffer[id_start..id_start + 8].try_into().unwrap());
            let name_length = usize::try_from(record.FileNameLength)
                .map_err(|_| "directory entry name length is invalid")?;
            if name_length % 2 != 0 {
                return Err("directory entry name is not UTF-16 aligned".into());
            }
            let name_end = offset
                .checked_add(name_offset)
                .and_then(|start| start.checked_add(name_length))
                .ok_or_else(|| "directory entry name length overflowed".to_string())?;
            if name_end > buffer.len() {
                return Err("directory entry name is outside its batch".into());
            }
            if !offset.is_multiple_of(2) {
                return Err("misaligned directory entry".into());
            }
            let name_units = unsafe {
                let name_ptr = buffer.as_ptr().add(offset + name_offset) as *const u16;
                std::slice::from_raw_parts(name_ptr, name_length / 2)
            };
            if !matches!(name_units, [46] | [46, 46]) {
                // Skip . and .. before allocating.
                entries.push(DirectoryEntry {
                    name: String::from_utf16_lossy(name_units),
                    file_id,
                    logical_size: u64::try_from(record.EndOfFile.max(0)).unwrap_or(0),
                    allocated_size: u64::try_from(record.AllocationSize.max(0)).unwrap_or(0),
                    attributes: record.FileAttributes,
                });
            }

            if record.NextEntryOffset == 0 {
                break;
            }
            let next = usize::try_from(record.NextEntryOffset)
                .map_err(|_| "directory batch offset is invalid")?;
            offset = offset
                .checked_add(next)
                .ok_or_else(|| "directory batch offset overflowed".to_string())?;
            if offset >= buffer.len() {
                return Err("directory batch next offset is outside its buffer".into());
            }
        }
        restart = false;
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicU64};
    use std::sync::Arc;
    #[test]
    fn directory_batch_buffer_is_bounded() {
        assert_eq!(super::DIRECTORY_BUFFER_SIZE, 8 * 1024);
    }

    #[test]
    fn batches_report_file_ids_and_allocation_sizes() {
        let directory = tempfile::tempdir().unwrap();
        let file_path = directory.path().join("fixture.bin");
        std::fs::write(&file_path, [5; 8192]).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(AtomicU64::new(0));
        let (tree, status, diagnostics) = super::scan(
            directory.path(),
            2,
            &cancel,
            &progress,
            super::StorageTier::Unknown,
        );
        assert_eq!(status, super::ScanStatus::Complete);
        assert!(!diagnostics.access_denied);
        let file = tree
            .children
            .iter()
            .find(|child| child.name == "fixture.bin")
            .unwrap();
        assert!(file.file_id != 0);
        assert_eq!(file.size_bytes, 8192);
        assert!(file.allocated_size_bytes >= file.size_bytes);
    }

    #[test]
    fn parallel_walk_matches_serial_across_batches_and_hard_links() {
        use super::super::disk_usage::scan_fresh;
        use super::StorageTier;
        use std::sync::atomic::Ordering;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for name in ["Zeta", "Alfa", "șir"] {
            std::fs::create_dir(root.join(name)).unwrap();
        }
        let original = root.join("Zeta/data.bin");
        std::fs::write(&original, [3; 8192]).unwrap();
        std::fs::hard_link(&original, root.join("Alfa/data.bin")).unwrap();
        for i in 0..320 {
            std::fs::write(root.join(format!("șir/{i:03}.txt")), []).unwrap();
        }
        let run = |tier| {
            let progress = Arc::new(AtomicU64::new(0));
            let out = scan_fresh(
                root,
                64,
                Arc::new(AtomicBool::new(false)),
                progress.clone(),
                tier,
            )
            .unwrap();
            assert_eq!(out.result.status, super::ScanStatus::Complete);
            assert_eq!(progress.load(Ordering::Relaxed), 322);
            let summary = &out.result.summary;
            assert_eq!(summary.file_count, 322);
            assert_eq!(summary.directory_count, 4);
            assert_eq!(summary.logical_size_bytes, 16384);
            assert_eq!(
                summary.allocated_size_bytes,
                2 * summary.unique_allocated_size_bytes
            );
            let nodes = out.snapshot.nodes;
            assert_eq!(nodes.len(), 326);
            assert_eq!(nodes[1].name, "Alfa");
            assert!(!nodes[2].shared_alias);
            assert!(nodes[4].shared_alias);
            for (i, node) in nodes[6..].iter().enumerate() {
                assert_eq!(node.name, format!("{i:03}.txt"));
                assert_eq!(node.parent_id, Some(5));
            }
            serde_json::to_value(nodes).unwrap()
        };
        assert_eq!(run(StorageTier::HDD), run(StorageTier::NVMe));
    }

    #[test]
    fn cancelled_walk_never_reports_complete() {
        let dir = tempfile::tempdir().unwrap();
        let cancel = Arc::new(AtomicBool::new(true));
        let progress = Arc::new(AtomicU64::new(0));
        let (tree, status, diagnostics) =
            super::scan(dir.path(), 64, &cancel, &progress, super::StorageTier::NVMe);
        assert!(tree.children.is_empty());
        assert_eq!(status, super::ScanStatus::Cancelled);
        assert!(diagnostics.partial_scan);
    }
}
