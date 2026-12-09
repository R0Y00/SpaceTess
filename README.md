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
| `volume` | Reads names, parent references and stream lengths in batches through the Windows NTFS volume-layout iterator. This opens one read-only volume handle and requests resident streams as well as nonresident streams. | Attributes each file once to a long-name parent. Reports logical and allocated bytes for the unnamed data stream. |
| `directory` | Uses a worker pool and large-fetch Win32 directory enumeration. On Windows, enumeration supplies names, lengths and write times without opening every file. | Counts logical bytes per directory entry. Hard links can contribute more than once. Allocated bytes are reported as null. |

`auto` selects the volume backend for local NTFS drive roots and directory enumeration for other paths. A denied volume open returns an error. Use `--backend directory` to explicitly choose enumeration on an NTFS drive root. Directory worker count defaults to the available CPU count capped at eight. Try fewer workers on a rotating or network drive.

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

## License

SpaceTess is licensed under [GPL-3.0-only](LICENSE).
