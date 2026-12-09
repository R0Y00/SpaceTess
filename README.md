# SpaceTess

SpaceTess is a Windows-first disk usage and cleanup engine written in Rust. The first version ships a library and a JSON-producing CLI. It scans local NTFS volumes from an elevated terminal and identifies rebuildable caches by their contents and project context.

## Build and run

Install the stable Rust MSVC toolchain and Visual Studio C++ Build Tools, then run `cargo build --release --locked`. Open an elevated PowerShell terminal for whole-volume NTFS scans.

```powershell
.\target\release\spacetess.exe scan D:\
.\target\release\spacetess.exe scan D:\ --index "$env:LOCALAPPDATA\SpaceTess\indexes\D"
.\target\release\spacetess.exe scan D:\Projects --workers 8
.\target\release\spacetess.exe plan D:\ --min-days 14 --min-mib 32 --goal-mib 2048
.\target\release\spacetess.exe clean D:\Projects\Example\target\debug\incremental
```

`scan` returns totals, up to 32 large files, the largest immediate subdirectories, elapsed scan time, skipped entries and warnings. `plan` returns paths, supporting evidence and logical sizes. The default policy requires seven days since the newest observed write. Use `--min-days 0` to include active caches in a preview.

`clean PATH` previews one recognized cache. Add `--apply` on Windows to review that specific directory and type `RECYCLE` to request a Shell Recycle Bin operation. The command rechecks the rule, directory identity, entry names, sizes and modification times. Close the application or build that owns the cache before applying. The file system remains live during verification and the Shell operation. Recycled items can continue to occupy disk space until the bin is emptied.

## Scanning

| Backend | How it works | Accounting |
| --- | --- | --- |
| `mft` | Reads MFT extents through the volume handle in aligned 2 MiB chunks. Parallel readers decode records locally. The scanner resolves resident attribute lists against the captured record segments and asks Windows for records it cannot resolve with confidence. | Shares the logical-size, allocated-size and hard-link accounting used by `volume`. |
| `volume` | Reads names, parent references and stream lengths in batches through NTFS volume-layout iterators. On a large SSD, independent readers handle disjoint ranges of MFT record numbers and merge directory totals and the largest files. | Attributes each file once to a long-name parent. Reports logical and allocated bytes for the unnamed data stream. |
| `directory` | Uses a worker pool and large-fetch Win32 directory enumeration. On Windows, enumeration supplies names, lengths and write times without opening every file. | Counts logical bytes per directory entry. Hard links can contribute more than once. Allocated bytes are reported as null. |

`auto` selects direct MFT reads for supported local NTFS SSD volumes. If direct reading fails, it uses Windows volume-layout enumeration and includes the reason in the report. Use `--backend volume` to select Windows volume-layout enumeration explicitly, `--backend mft` to require direct MFT reads, or `--backend directory` to walk the file tree. Directory enumeration is the default for other paths, with up to eight workers. A denied volume open returns an error.

For automatic whole-volume scans, SpaceTess queries the device's seek penalty. Rotating and unknown devices use one sequential Windows layout iterator. Direct MFT scans default to at most four readers. Parallel layout enumeration scales with the MFT size and available CPUs, up to 16 readers. Readers take more work as they finish. Use `--workers 1` with the volume backend for sequential enumeration. If Windows does not support layout range filters, SpaceTess retries the full sequential iterator. The scan report includes the effective worker count. The direct reader uses the on-disk MFT. Recent writes that Windows has yet to persist can appear on the next scan.

The index retains one node per directory and a bounded set of large files. Full paths are reconstructed from parent links. Directory totals are rolled up once. Both backends skip reparse points. NTFS metadata records, alternate streams and unreachable directory groups are outside the reported user-file totals. Concurrent changes can affect a live scan. Inspect warnings and error counts when comparing results.

### Persistent NTFS index

Pass `--index DIRECTORY` to `scan` or `plan` for an elevated scan of a local NTFS drive root. Use a separate index directory for each drive. The first run saves packed NTFS records and the journal position from the start of the scan. Later runs use the [NTFS change journal](https://learn.microsoft.com/en-us/windows/win32/api/winioctl/ni-winioctl-fsctl_read_usn_journal) to identify changed MFT slots and query Windows for just those records. SpaceTess saves the updates atomically and rebuilds directory totals and the large-file ranking from the saved records and updates. The report identifies a successful refresh as `ntfs-usn`.

SpaceTess rebuilds the index when it cannot resume from a saved journal position, or when the overlay exceeds 100,000 changed MFT slots. With the journal unavailable, it runs a full scan without saving a new index. The index files contain local file and directory names. Place them in a directory accessible only to the intended account.

## Cleanup rules

| Rule | Required evidence | Effect |
| --- | --- | --- |
| Cargo incremental build cache | A standard `target/debug/incremental` or `target/release/incremental` directory, a sibling profile lock marker, a valid `CACHEDIR.TAG` signature and a project manifest. | Rust rebuilds incremental compilation state. Project sources and final build artifacts remain in their own directories. |
| CPython bytecode cache | A flat `__pycache__` containing recognized CPython bytecode filenames and header markers, with an existing source file for each entry. | Python can regenerate bytecode from the adjacent sources. Mixed-content folders are rejected. |

The planner uses indexed sizes and write times to narrow its search, verifies shortlisted directories, removes overlapping selections and ranks eligible caches by size. The size goal is measured in logical bytes. File age uses the newest write in a cache, including its directory entries. Explicit `clean PATH` previews bypass the planner's age and size preferences.

## Validation

```powershell
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
```

The Windows junction test creates a temporary directory junction. The opt-in volume tests compare Windows layout results and direct MFT results for temporary files on the NTFS volume containing the workspace. The opt-in Shell test recycles a generated cache in the system temporary directory.

```powershell
cargo test --release --locked --test windows_live -- --ignored --test-threads=1
```

The whole-volume approaches use the [Windows volume layout API](https://learn.microsoft.com/en-us/windows-hardware/drivers/ifs/fsctl-query-file-layout) and [volume extent mapping](https://learn.microsoft.com/en-us/windows-hardware/drivers/ifs/fsctl-get-retrieval-pointers). [wimlib](https://github.com/ebiggers/wimlib/blob/master/src/win32_capture.c) and [WinDirStat](https://github.com/windirstat/windirstat/blob/master/windirstat/FinderNtfs.cpp) provide examples of the two approaches. Cache identification follows the [Cargo build cache layout](https://doc.rust-lang.org/cargo/reference/build-cache.html) and the [cache directory tag specification](https://bford.info/cachedir/).

### Compare whole-volume performance

Save a baseline Release executable before rebuilding the candidate. This Python 3 script runs both builds and an installed WizTree 4.31 or later from an elevated Windows terminal.

```powershell
python scripts/benchmark_ntfs.py D: --baseline target/baseline.exe --candidate target/release/spacetess.exe --wiztree "C:\Program Files\WizTree\WizTree64.exe"
```

Each tool gets one warm-up. Three timed rounds rotate the starting tool and report median process wall time. WizTree scans the full drive and exports a depth-one folder CSV to a temporary directory; the script checks the NTFS root record number. SpaceTess emits its standard scan report. Both timings include startup, indexing, report generation and exit. File counts can differ because the tools account for hard links, reparse points and filesystem metadata differently.

On December 9, 2026, an elevated run on a 1 TB Kingston NV2 NVMe drive gave the following results. Both SpaceTess builds used Rust 1.93.1 in Release mode. The optimized build automatically selected eight readers. Values are seconds from process launch to exit.

| Tool | Round 1 | Round 2 | Round 3 | Median |
| --- | ---: | ---: | ---: | ---: |
| SpaceTess baseline (`451d052`, one reader) | 9.995 | 9.422 | 9.307 | 9.422 |
| SpaceTess with partitioned NTFS reads | 7.427 | 7.889 | 7.045 | 7.427 |
| WizTree 4.31 (64-bit) | 14.688 | 14.824 | 14.354 | 14.688 |

The optimized build finished 21.2% sooner than the baseline. Both SpaceTess builds reported 3,135,477 files and 457,662 directories in all three rounds. WizTree reported 3,290,079 files and 458,271 directories. These warm-cache numbers compare the two CLI workflows on this drive. The benchmark did not isolate cold-start performance or attribute every counting difference. In a separate diagnostic run, WizTree logged about 14 seconds from scanner initialization to scan completion, with timestamps recorded to the nearest second.

A later cold-cache comparison on the same SSD cleared the Windows system file cache and standby list before each launch. The drive recorded 4.076–4.096 GB of physical reads per trial. All three tools ran from an elevated terminal in rotating order, with the same reports as above.

| Tool | Round 1 | Round 2 | Round 3 | Median |
| --- | ---: | ---: | ---: | ---: |
| SpaceTess `4e62b18` (8 readers, one range each) | 8.889 | 8.945 | 9.107 | 8.945 |
| SpaceTess (16 readers, dynamic ranges) | 8.303 | 8.249 | 8.465 | 8.303 |
| WizTree 4.34 (64-bit) | 8.129 | 8.116 | 8.079 | 8.116 |

The direct MFT reader was then tested with the same cold-cache procedure. SpaceTess automatically chose four direct readers on this drive. Both SpaceTess backends reported 3,135,595 files and 457,745 directories in every round.

| Tool | Round 1 | Round 2 | Round 3 | Median |
| --- | ---: | ---: | ---: | ---: |
| SpaceTess Windows layout enumeration | 8.658 | 8.259 | 8.509 | 8.509 |
| SpaceTess direct MFT reader | 6.752 | 6.753 | 6.805 | 6.753 |
| WizTree 4.34 (64-bit) | 8.273 | 8.259 | 8.266 | 8.266 |

Resolving resident attribute lists locally reduced the number of record ranges passed to Windows layout queries. A second cold-cache comparison used the committed direct reader as the baseline.

| Tool | Round 1 | Round 2 | Round 3 | Median |
| --- | ---: | ---: | ---: | ---: |
| SpaceTess direct reader (`83fa96e`) | 6.857 | 6.861 | 6.807 | 6.857 |
| SpaceTess with local attribute-list resolution | 6.290 | 6.278 | 6.194 | 6.278 |
| WizTree 4.34 (64-bit) | 8.302 | 8.220 | 8.299 | 8.299 |

Skipping empty MFT blocks based on the allocation bitmap reduced reads on this volume by up to 250 MB in exploratory runs. The timed scans were slower with those read plans, so this build reads the original extents.

The next comparison used the same D: SSD with about 3.59 million files and directories. SpaceTess reduced CPU work in NTFS name decoding, file-reference lookup and the parallel merge. Each row includes process startup, a cold whole-volume scan and report generation. The tools report different totals because they account for filesystem entries differently.

| Tool | Round 1 | Round 2 | Round 3 | Median |
| --- | ---: | ---: | ---: | ---: |
| SpaceTess `cf96c6c` | 6.214 | 6.122 | 6.185 | 6.185 |
| SpaceTess current, without a saved index | 6.083 | 6.074 | 6.100 | 6.083 |
| WizTree 4.34 (64-bit) | 8.167 | 8.220 | 8.318 | 8.220 |

The cold persistent-index test used the same D: volume and stored the 269 MB base index on a separate physical drive. File cache and standby pages were cleared before every run. The first build took 6.332 seconds. The next three runs without fixture changes took 0.413, 0.419 and 0.404 seconds. They read less than 1 MB from the scanned physical drive and about 269–272 MB from the index drive. In individual change-load runs, adding 1,000 small files took 0.412 seconds to refresh, adding a further 10,000 took 0.598 seconds, and deleting those 10,000 took 0.579 seconds. These refresh timings include reading the index and recomputing totals.

### First scan without a saved index

A contiguous child store and one lookup per parent reduced the work of merging MFT partitions. The two SpaceTess builds reported the same file and directory counts in all three rounds. Each trial used a cleared Windows file cache and standby list on D: and started without a SpaceTess index.

| Tool | Round 1 | Round 2 | Round 3 | Median |
| --- | ---: | ---: | ---: | ---: |
| SpaceTess `2a92ce2` | 6.230 | 6.132 | 6.212 | 6.212 |
| SpaceTess with contiguous directory links | 6.164 | 6.032 | 5.998 | 6.032 |
| WizTree 4.34 (64-bit) | 8.483 | 8.406 | 8.317 | 8.406 |

Read-only probes on this volume covered the 4.07 GB MFT. Reading the extents in physical order with 2 MiB requests took 5.635 seconds without decoding records. Coalescing adjacent requests up to 16 MiB took 5.745 seconds. Omitting unallocated pages reduced the requested data by up to 336 MB while increasing the request count. The four sparse plans took 6.026–6.210 seconds. An end-to-end comparison of MFT order and physical-offset order gave median in-process scan times of 5.981 and 5.984 seconds over four rounds. SpaceTess kept MFT order.

## License

SpaceTess is licensed under [GPL-3.0-only](LICENSE).
