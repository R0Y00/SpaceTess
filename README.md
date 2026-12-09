# SpaceTess

SpaceTess is a Windows-first disk usage and cleanup engine written in Rust. The first version ships a library and a JSON-producing CLI. It scans local NTFS volumes from an elevated terminal and identifies rebuildable caches by their contents and project context.

## Build and run

Install the stable Rust MSVC toolchain and Visual Studio C++ Build Tools, then run `cargo build --release --locked`. Open an elevated PowerShell terminal for whole-volume NTFS scans.

```powershell
.\target\release\spacetess.exe scan D:\
.\target\release\spacetess.exe scan D:\Projects --workers 8
.\target\release\spacetess.exe plan D:\ --min-days 14 --min-mib 32 --goal-mib 2048
.\target\release\spacetess.exe clean D:\Projects\Example\target\debug\incremental
```

`scan` returns totals, up to 32 large files, the largest immediate subdirectories, elapsed scan time, skipped entries and warnings. `plan` returns paths, supporting evidence and logical sizes. The default policy requires seven days since the newest observed write. Use `--min-days 0` to include active caches in a preview.

`clean PATH` previews one recognized cache. Add `--apply` on Windows to review that specific directory and type `RECYCLE` to request a Shell Recycle Bin operation. The command rechecks the rule, directory identity, entry names, sizes and modification times. Close the application or build that owns the cache before applying. The file system remains live during verification and the Shell operation. Recycled items can continue to occupy disk space until the bin is emptied.

## Scanning

| Backend | How it works | Accounting |
| --- | --- | --- |
| `volume` | Reads names, parent references and stream lengths in batches through NTFS volume-layout iterators. On a large SSD, independent readers handle disjoint ranges of MFT record numbers and merge directory totals and the largest files. | Attributes each file once to a long-name parent. Reports logical and allocated bytes for the unnamed data stream. |
| `directory` | Uses a worker pool and large-fetch Win32 directory enumeration. On Windows, enumeration supplies names, lengths and write times without opening every file. | Counts logical bytes per directory entry. Hard links can contribute more than once. Allocated bytes are reported as null. |

`auto` selects the volume backend for local NTFS drive roots and directory enumeration for other paths. A denied volume open returns an error. Use `--backend directory` to explicitly choose enumeration on an NTFS drive root. Directory worker count defaults to the available CPU count capped at eight. Try fewer workers on a rotating or network drive.

For whole-volume scans, SpaceTess queries the device's seek penalty. Rotating and unknown devices use one sequential iterator. On non-seeking devices the default scales with the MFT size and available CPUs, up to eight readers. Use `--workers 1` for the sequential path or set a worker count explicitly to tune a particular drive. If Windows does not support file-ID range filters, SpaceTess retries the full sequential iterator. The scan report includes the effective worker count. Ranges cover the MFT length sampled at startup; records created beyond that length during a scan can appear on the next scan.

The index retains one node per directory and a bounded set of large files. Full paths are reconstructed from parent links. Directory totals are rolled up once. Both backends skip reparse points. NTFS metadata records, alternate streams and unreachable directory groups are outside the reported user-file totals. Concurrent changes can affect a live scan. Inspect warnings and error counts when comparing results.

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

The Windows junction test creates a temporary directory junction. Two opt-in integration tests exercise the native volume API and Shell recycling. The first reads the entire NTFS volume containing the workspace. The second recycles a generated cache in the system temporary directory.

```powershell
cargo test --release --locked --test windows_live -- --ignored --test-threads=1
```

The whole-volume approach draws on NTFS scanning in [wimlib](https://github.com/ebiggers/wimlib/blob/master/src/win32_capture.c) and the [Windows volume layout API](https://learn.microsoft.com/en-us/windows-hardware/drivers/ifs/fsctl-query-file-layout). Cache identification follows the [Cargo build cache layout](https://doc.rust-lang.org/cargo/reference/build-cache.html) and the [cache directory tag specification](https://bford.info/cachedir/).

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

## License

SpaceTess is licensed under [GPL-3.0-only](LICENSE).
