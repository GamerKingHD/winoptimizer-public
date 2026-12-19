# WinOptimizer Free changelog

## v1.0.0-rc.5 · 2026-12-19

Disk Analyzer scanned a Windows system drive with **1.24 million files in 3.55 seconds**, down from 25.75 seconds. For developers, rerunning `build.bat` with no source changes took **about 5 seconds**, down from more than a minute.

| Benchmark | Before | After | Speedup |
|---|---:|---:|---:|
| Disk Analyzer · C drive | 25.75 s | 3.55 s | **7.3×** |
| Disk Analyzer · G drive | 933 ms | 117 ms | **8.0×** |
| Local rebuild · unchanged inputs | 66.40 s | 4.99 s | **13.3×** |

### Disk Analyzer

Folder scans and drive scans without administrator access now process independent directories in parallel. The scanner uses up to 12 workers and keeps reads sequential on drives identified as spinning disks.

- Each worker reuses an 8 KiB buffer to read file names, IDs, and sizes in batches.
- The scanner sorts each directory using precomputed keys and transfers names directly into the results. It builds full paths on demand when you browse the scan.
- Large directories now check for cancellation between batches. If a batch fails midway, the scanner reports an incomplete scan.

The scanner remains read-only. It skips junction targets and counts hard-linked data once in the unique size total. The original and updated scanners returned identical results for all **40,909 entries** in two test folders.

### Disk Analyzer with administrator access

On the live C drive, a fresh scan of the NTFS Master File Table (MFT) took **3.81 seconds** for about **1.39 million files**, down from 8.39 seconds.

| Elevated benchmark | Before | After | Speedup |
|---|---:|---:|---:|
| Cold folder scan · Win32 | 464 ms | 278 ms | **1.67×** |
| Cold volume scan · MFT | 159 ms | 73 ms | **2.18×** |
| `C:\Windows` · Win32 | 2,518 ms | 752 ms | **3.35×** |
| Full C drive · MFT | 8,391 ms | 3,807 ms | **2.20×** |

- Folder scans skip DOS short names when supported. On slow scans with many nearby directory records, the scanner reads NTFS metadata ahead in batches.
- On SSDs, up to four workers read the MFT in parallel. The scanner uses the NTFS allocation bitmap to skip unused record ranges and builds the snapshot without copying the entire directory tree.

### Repeat scans on hard drives

With or without administrator access, Disk Analyzer can reuse an in-memory index when you rescan the same HDD root at the same depth in the same session. The index is eligible for up to 60 seconds from the start of the scan. Windows change notifications invalidate it. For elevated NTFS scans, Disk Analyzer also verifies the change journal. Partial results retain their access warnings.

On D: and E:, median lookup times ranged from **0.052 to 0.103 ms** across both access modes. These timings cover unchanged drives only. A fresh scan still reads the drive.

### Where performance varied

One fresh, elevated D: scan took **20.93 s**, up from **16.58 s** (26% longer). In the same check, E: went from 533 ms to 372 ms. Standard scans went from 684 to 597 ms on D: and 5 to 4 ms on E:. Each comparison used a single pair around the HDD changes. All four reports matched apart from elapsed time and scan ID. More paired runs are needed to distinguish a regression from normal drive variability.

One unchanged D: lookup took 29 ms. A temporary access denial can also remain visible in a reused result until the index expires or a change invalidates it.

### Local builds

On first use, `build.bat` can download missing tools and run `npm ci`, which replaces `node_modules`. Installing Microsoft C++ Build Tools may require elevation and a restart. See the [build instructions](README.md#build-from-a-clean-clone).

The default `build.bat` workflow now reuses more work between builds. Run it without flags and keep the build cache between runs.

- Vite builds into a temporary directory. When the output is byte-for-byte identical, the build leaves the embedded frontend untouched so Cargo can reuse it.
- The `release-fast` profile enables incremental Rust compilation for the application. Splitting application setup from launch also reduces how much code needs to be rebuilt after edits.
- The fully optimized `build.bat --release` profile keeps its existing optimization settings.

### How we measured

Both tables show median times from repeated local Windows runs. Each row compares builds from before and after the relevant optimization. The baselines vary by row. These measurements do not represent a single head-to-head run of the RC4 and RC5 tags.

**Disk scans in the tables** ran at depth 64 and bypassed saved WinOptimizer snapshots. Timings include scanning and snapshot creation and exclude UI rendering. The first table shows scans without administrator access using a warm Windows filesystem cache.

**HDD rescans** used five lookups per drive and access mode at depth 64. Timings include path validation, drive detection and index lookup. They exclude UI rendering and communication with the frontend.

**Elevated scans** used five paired runs for the cold folder scan and three for each other benchmark. For each cold run, we remounted the same read-only NTFS virtual disk. The host cache was left intact. Both versions returned identical results on the test volume, including hard links and alternate data streams. The live C drive changed between runs. Both versions reported the same access restrictions in `C:\Windows`.

**Local builds** used three runs per version on a Ryzen 9 5950X with Rust 1.94, dependencies installed, and a warm build cache. All three optimized runs produced the same executable hash. The 13.3× figure applies only to unchanged local rebuilds. Clean builds, builds after edits, and full release builds have different costs.
