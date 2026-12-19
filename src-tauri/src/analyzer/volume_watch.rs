//! A one-shot subtree watch belongs to the in-memory navigation index only.
//! Arm it before enumeration so changes during a scan also invalidate reuse.
use super::disk_usage::{DiskCacheSource, DiskScanResult, DiskScanSource, ScanEngine, ScanStatus};
use super::snapshot::DiskSnapshot;
use std::time::{Duration, Instant};
use windows::core::HSTRING;
use windows::Win32::Foundation::{HANDLE, WAIT_TIMEOUT};
use windows::Win32::Storage::FileSystem::{
    FindCloseChangeNotification, FindFirstChangeNotificationW, FILE_NOTIFY_CHANGE_ATTRIBUTES,
    FILE_NOTIFY_CHANGE_CREATION, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
    FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SECURITY, FILE_NOTIFY_CHANGE_SIZE,
};
use windows::Win32::System::Threading::WaitForSingleObject;

#[derive(Debug)]
pub(crate) struct VolumeWatch {
    // Owned kernel handle, shared only for nonblocking waits. The final index
    // owner must use FindCloseChangeNotification instead of CloseHandle.
    handle: isize,
    drive: char,
    depth: u32,
    started: Instant,
}

impl Drop for VolumeWatch {
    fn drop(&mut self) {
        unsafe {
            let _ = FindCloseChangeNotification(HANDLE(self.handle as _));
        }
    }
}

impl VolumeWatch {
    pub(crate) fn open(path: &str, drive: char, depth: u32) -> Option<Self> {
        let filter = FILE_NOTIFY_CHANGE_FILE_NAME
            | FILE_NOTIFY_CHANGE_DIR_NAME
            | FILE_NOTIFY_CHANGE_SIZE
            | FILE_NOTIFY_CHANGE_LAST_WRITE
            | FILE_NOTIFY_CHANGE_ATTRIBUTES
            | FILE_NOTIFY_CHANGE_CREATION
            | FILE_NOTIFY_CHANGE_SECURITY;
        let handle =
            unsafe { FindFirstChangeNotificationW(&HSTRING::from(path), true, filter) }.ok()?;
        Some(Self {
            handle: handle.0 as isize,
            drive,
            depth,
            started: Instant::now(),
        })
    }

    pub(crate) fn lookup(
        &self,
        snapshot: &DiskSnapshot,
        path: &str,
        depth: u32,
    ) -> Option<DiskScanResult> {
        let meta = &snapshot.metadata;
        if depth != self.depth
            || !meta.root.eq_ignore_ascii_case(path)
            || !matches!(meta.status, ScanStatus::Complete | ScanStatus::Partial)
            || self.started.elapsed() > Duration::from_secs(60)
        {
            return None;
        }
        match meta.engine {
            ScanEngine::NtfsMft => {
                let identity = &meta.identity;
                if !meta.complete
                    || super::usn_journal::journal_state(self.drive).ok()?
                        != (identity.journal_id?, identity.last_usn?)
                {
                    return None;
                }
            }
            // Never reuse a fallback in an elevated process: raw access may
            // have recovered. Keep partial results partial, including denials.
            ScanEngine::Win32Fallback if crate::core::elevation::is_elevated() => return None,
            _ => {}
        }
        if unsafe { WaitForSingleObject(HANDLE(self.handle as _), 0) } != WAIT_TIMEOUT {
            return None;
        }
        let mut result = snapshot.result();
        result.source = DiskScanSource::Snapshot;
        result.diagnostics.source = result.source;
        result.diagnostics.cache_source = DiskCacheSource::Snapshot;
        Some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::super::disk_usage::StorageTier;
    use super::*;
    use std::sync::{
        atomic::{AtomicBool, AtomicU64},
        Arc,
    };

    #[test]
    fn nested_change_invalidates_watch() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("child");
        std::fs::create_dir(&sub).unwrap();
        let watch = VolumeWatch::open(dir.path().to_str().unwrap(), 'X', 64).unwrap();
        let handle = HANDLE(watch.handle as _);
        assert_eq!(unsafe { WaitForSingleObject(handle, 0) }, WAIT_TIMEOUT);
        std::fs::write(sub.join("changed"), b"new").unwrap();
        assert_eq!(
            unsafe { WaitForSingleObject(handle, 2000) },
            windows::Win32::Foundation::WAIT_OBJECT_0
        );
    }

    #[test]
    #[ignore = "read-only full drive benchmark; set WINOPTIMIZER_TEST_VOLUME"]
    fn measure_hdd_rescan() {
        let path = std::env::var("WINOPTIMIZER_TEST_VOLUME").unwrap();
        let tier = StorageTier::from_mount_point(&path);
        let watch = VolumeWatch::open(&path, tier.watched_drive(&path).unwrap(), 64).unwrap();
        let start = Instant::now();
        let output = super::super::disk_usage::scan_fresh(
            &path,
            64,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicU64::new(0)),
            tier,
        )
        .unwrap();
        let index = super::super::snapshot::DiskSnapshotIndex::new(output.snapshot);
        let first = start.elapsed();
        assert!(watch.lookup(&index.snapshot, &path, 1).is_none());
        let mut times = Vec::new();
        for _ in 0..5 {
            let start = Instant::now();
            super::super::disk_usage::validate_directory(&path).unwrap();
            assert_eq!(
                StorageTier::from_mount_point(&path).watched_drive(&path),
                Some(watch.drive)
            );
            let result = watch.lookup(&index.snapshot, &path, 64).unwrap();
            times.push(start.elapsed());
            assert_eq!(result.snapshot_id, output.result.snapshot_id);
            assert_eq!(result.status, output.result.status);
            assert_eq!(result.source, DiskScanSource::Snapshot);
            assert_eq!(
                serde_json::to_value(result.summary).unwrap(),
                serde_json::to_value(&output.result.summary).unwrap()
            );
        }
        println!(
            "{path} {:?} {:?} first {first:?}, reuse {times:?}",
            output.result.engine, output.result.status
        );
    }
}
