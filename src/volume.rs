//! Windows NTFS volume scanning. Use the raw MFT reader on non-seeking devices
//! and retain the Windows layout iterator for compatibility and reconciliation.
mod raw;
mod snapshot;
use crate::scan::{Directory, FileSize, Index, Usage, checked_root};
pub use snapshot::scan_with_snapshot;
use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap},
    ffi::OsString,
    fs::{File, OpenOptions},
    io,
    mem::size_of,
    os::windows::{ffi::OsStringExt, fs::OpenOptionsExt, io::AsRawHandle},
    path::{Component, Path, Prefix},
    sync::atomic::{AtomicU64, Ordering},
};
use windows_sys::Win32::{
    Foundation::*,
    Storage::FileSystem::*,
    System::{IO::DeviceIoControl, Ioctl::*},
};

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Invalid NTFS file-layout response",
    )
}
fn word<const N: usize>(b: &[u8], n: usize) -> io::Result<[u8; N]> {
    b.get(n..)
        .and_then(|s| s.get(..N))
        .and_then(|s| s.try_into().ok())
        .ok_or_else(invalid)
}
fn u32_at(b: &[u8], n: usize) -> io::Result<u32> {
    Ok(u32::from_le_bytes(word(b, n)?))
}
fn u64_at(b: &[u8], n: usize) -> io::Result<u64> {
    Ok(u64::from_le_bytes(word(b, n)?))
}
fn tail(b: &[u8], offset: usize, header: usize) -> io::Result<&[u8]> {
    if offset < header || offset >= b.len() {
        return Err(invalid());
    }
    Ok(&b[offset..])
}
fn utf16_bytes(b: &[u8], at: usize, length: u32) -> io::Result<&[u8]> {
    if !length.is_multiple_of(2) {
        return Err(invalid());
    }
    b.get(at..)
        .and_then(|s| s.get(..length as usize))
        .ok_or_else(invalid)
}
fn os_name(bytes: &[u8]) -> OsString {
    // NTFS stores UTF-16LE and Windows targets are little endian. Most names
    // already have two-byte alignment in the native buffers and index records.
    // All bit patterns are valid u16 values.
    let (prefix, units, suffix) = unsafe { bytes.align_to::<u16>() };
    if prefix.is_empty() && suffix.is_empty() {
        return OsString::from_wide(units);
    }
    let units: Vec<_> = bytes
        .chunks_exact(2)
        .map(|p| u16::from_le_bytes([p[0], p[1]]))
        .collect();
    OsString::from_wide(&units)
}

#[derive(Default)]
struct ReferenceHasher(u64);

impl std::hash::Hasher for ReferenceHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write_u64(&mut self, reference: u64) {
        // Diffuse the sequence bits as well as the low MFT slot bits.
        let mixed = (reference ^ (reference >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        let mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        self.0 = mixed ^ (mixed >> 31);
    }

    fn write(&mut self, bytes: &[u8]) {
        let mut value = 0u64;
        for &byte in bytes {
            value = value.wrapping_mul(257).wrapping_add(u64::from(byte));
        }
        self.write_u64(value);
    }
}

type ReferenceMap<T> = HashMap<u64, T, std::hash::BuildHasherDefault<ReferenceHasher>>;

#[derive(Default)]
struct DirectoryGroup {
    usage: Usage,
    first_child: usize,
    last_child: usize,
}

struct Child {
    id: u64,
    name: OsString,
    next: usize,
}

impl DirectoryGroup {
    // One-based links let every parent share a contiguous child store.
    fn append(&mut self, first: usize, last: usize, children: &mut [Child]) {
        if self.last_child == 0 {
            self.first_child = first;
        } else {
            children[self.last_child - 1].next = first;
        }
        self.last_child = last;
    }
}

#[derive(Default)]
struct Layout {
    groups: ReferenceMap<DirectoryGroup>,
    children: Vec<Child>,
    largest: BinaryHeap<Reverse<(u64, u64, OsString)>>,
    root: Option<u64>,
    records: Option<Vec<u8>>,
}

const RECORD_MASK: u64 = (1 << 48) - 1;

impl Layout {
    fn capturing(enabled: bool) -> Self {
        Self {
            records: enabled.then(Vec::new),
            ..Self::default()
        }
    }

    fn merge(&mut self, other: Self) {
        self.root = self.root.or(other.root);
        let offset = self.children.len();
        self.children
            .extend(other.children.into_iter().map(|mut child| {
                if child.next != 0 {
                    child.next += offset;
                }
                child
            }));
        for (parent, incoming) in other.groups {
            let group = self.groups.entry(parent).or_default();
            group.usage.merge(incoming.usage);
            if incoming.first_child != 0 {
                group.append(
                    incoming.first_child + offset,
                    incoming.last_child + offset,
                    &mut self.children,
                );
            }
        }
        self.largest.extend(other.largest);
        while self.largest.len() > 32 {
            self.largest.pop();
        }
        if let (Some(records), Some(mut incoming)) = (&mut self.records, other.records) {
            if records.is_empty() {
                *records = incoming;
            } else {
                records.append(&mut incoming);
            }
        }
    }

    fn file(&mut self, file: &[u8], ranges: &[FILE_REFERENCE_RANGE]) -> io::Result<()> {
        let id = u64_at(file, 16)?;
        let record = id & RECORD_MASK;
        let matching = match ranges {
            [] => true,
            [range] => {
                record >= range.StartingFileReferenceNumber
                    && record <= range.EndingFileReferenceNumber
            }
            ranges => {
                let i = ranges.partition_point(|range| range.EndingFileReferenceNumber < record);
                ranges
                    .get(i)
                    .is_some_and(|range| range.StartingFileReferenceNumber <= record)
            }
        };
        if !matching {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "NTFS returned a record outside the requested range",
            ));
        }
        if id & RECORD_MASK == 5 {
            self.root = Some(id);
        }
        if id & RECORD_MASK < 16 {
            return Ok(());
        }
        let attr = u32_at(file, 12)?;
        let mut offset = u32_at(file, 24)? as usize;
        if offset == 0 {
            return Ok(());
        }
        let mut name = tail(file, offset, 40)?;
        let mut chosen = None;
        loop {
            let flags = u32_at(name, 4)?;
            if flags != FILE_LAYOUT_NAME_ENTRY_DOS
                && (chosen.is_none() || flags & FILE_LAYOUT_NAME_ENTRY_PRIMARY != 0)
            {
                chosen = Some((u64_at(name, 8)?, utf16_bytes(name, 24, u32_at(name, 16)?)?));
                if flags & FILE_LAYOUT_NAME_ENTRY_PRIMARY != 0 {
                    break;
                }
            }
            offset = u32_at(name, 0)? as usize;
            if offset == 0 {
                break;
            }
            name = tail(name, offset, 24)?;
        }
        let Some((parent, bytes)) = chosen else {
            return Ok(());
        };
        if attr & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY) != 0 {
            self.add(id, parent, bytes, attr, 0, 0);
            return Ok(());
        }
        let mut size = 0;
        let mut allocated = 0;
        offset = u32_at(file, 28)? as usize;
        if offset != 0 {
            let mut stream = tail(file, offset, 40)?;
            loop {
                let identifier = utf16_bytes(stream, 48, u32_at(stream, 44)?)?;
                if identifier.is_empty() || identifier == b":\0:\0$\0D\0A\0T\0A\0" {
                    size = u64_at(stream, 24)?;
                    allocated = u64_at(stream, 16)?;
                    break;
                }
                offset = u32_at(stream, 4)? as usize;
                if offset == 0 {
                    break;
                }
                stream = tail(stream, offset, 48)?;
            }
        }
        self.add(id, parent, bytes, attr, size, allocated);
        Ok(())
    }

    fn add(&mut self, id: u64, parent: u64, name: &[u8], attrs: u32, size: u64, allocated: u64) {
        if let Some(records) = &mut self.records {
            records.extend_from_slice(&id.to_le_bytes());
            records.extend_from_slice(&parent.to_le_bytes());
            records.extend_from_slice(&size.to_le_bytes());
            records.extend_from_slice(&allocated.to_le_bytes());
            records.extend_from_slice(&attrs.to_le_bytes());
            records.extend_from_slice(&(name.len() as u16).to_le_bytes());
            records.extend_from_slice(name);
        }
        let group = self.groups.entry(parent).or_default();
        if attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            group.usage.skipped += 1;
            return;
        }
        if attrs & FILE_ATTRIBUTE_DIRECTORY != 0 {
            self.children.push(Child {
                id,
                name: os_name(name),
                next: 0,
            });
            let child = self.children.len();
            group.append(child, child, &mut self.children);
            return;
        }
        let usage = &mut group.usage;
        usage.files += 1;
        usage.allocated_bytes = Some(
            usage
                .allocated_bytes
                .unwrap_or_default()
                .saturating_add(allocated),
        );
        usage.logical_bytes = usage.logical_bytes.saturating_add(size);
        if self.largest.len() < 32 || size >= self.largest.peek().unwrap().0.0 {
            self.largest.push(Reverse((size, parent, os_name(name))));
            if self.largest.len() > 32 {
                self.largest.pop();
            }
        }
    }

    fn batch(&mut self, b: &[u8], ranges: &[FILE_REFERENCE_RANGE]) -> io::Result<()> {
        let count = u32_at(b, 0)?;
        if count == 0 {
            return Err(invalid());
        }
        let mut row = tail(b, u32_at(b, 4)? as usize, 16)?;
        for i in 0..count {
            let next = u32_at(row, 4)? as usize;
            if next == 0 {
                if i + 1 != count {
                    return Err(invalid());
                }
                return self.file(row, ranges);
            }
            if next < 40 || next > row.len() {
                return Err(invalid());
            }
            self.file(&row[..next], ranges)?;
            row = &row[next..];
        }
        Err(invalid())
    }

    fn finish(mut self, mut index: Index) -> io::Result<Index> {
        let root = self
            .root
            .or_else(|| self.groups.keys().find(|k| *k & RECORD_MASK == 5).copied())
            .ok_or_else(invalid)?;
        let mut by_id = ReferenceMap::default();
        by_id.reserve(self.children.len() + 1);
        index.directories.reserve(self.children.len());
        by_id.insert(root, 0usize);
        let mut stack = vec![(root, 0)];
        while let Some((parent, parent_index)) = stack.pop() {
            let group = self.groups.remove(&parent).unwrap_or_default();
            index.directories[parent_index].usage = group.usage;
            index.directories[parent_index]
                .usage
                .allocated_bytes
                .get_or_insert(0);
            let mut next = group.first_child;
            while next != 0 {
                let child = &mut self.children[next - 1];
                let id = child.id;
                next = child.next;
                let child_index = index.directories.len();
                if by_id.insert(id, child_index).is_some() {
                    return Err(invalid());
                }
                index.directories.push(Directory {
                    parent: Some(parent_index),
                    name: std::mem::take(&mut child.name),
                    usage: Usage::default(),
                });
                stack.push((id, child_index));
            }
        }
        if !self.groups.is_empty() {
            index.warnings.push(format!(
                "Unattached or metadata-only directory groups: {} totals, {} child lists",
                self.groups.len(),
                self.groups
                    .values()
                    .filter(|group| group.first_child != 0)
                    .count()
            ));
        }
        for Reverse((logical_bytes, parent, name)) in self.largest.into_sorted_vec() {
            if let Some(&id) = by_id.get(&parent) {
                index.largest_files.push(FileSize {
                    path: index.path(id).join(name),
                    logical_bytes,
                });
            }
        }
        index.roll_up();
        Ok(index)
    }
}

pub fn supports_root(path: &Path) -> io::Result<bool> {
    use std::os::windows::ffi::OsStrExt;
    if path.parent().is_some()
        || !matches!(path.components().next(),
        Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
    {
        return Ok(false);
    }
    let wide: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut name = [0u16; 32];
    let ok = unsafe {
        GetVolumeInformationW(
            wide.as_ptr(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            name.as_mut_ptr(),
            name.len() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(
        String::from_utf16_lossy(&name[..name.iter().position(|&u| u == 0).unwrap_or(name.len())])
            .eq_ignore_ascii_case("NTFS"),
    )
}

fn open_volume(root: &Path) -> io::Result<File> {
    let device = volume_device(root)?;
    OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .open(device)
        .map_err(|e| {
            io::Error::new(
                e.kind(),
                format!("Open the NTFS volume from an elevated terminal: {e}"),
            )
        })
}

fn volume_device(root: &Path) -> io::Result<String> {
    let disk = match root.components().next() {
        Some(Component::Prefix(p)) if root.parent().is_none() => match p.kind() {
            Prefix::VerbatimDisk(c) | Prefix::Disk(c) => Some(c),
            _ => None,
        },
        _ => None,
    }
    .ok_or_else(|| io::Error::other("Volume scanning requires a local drive root such as D:\\"))?;
    Ok(format!(r"\\.\{}:", disk as char))
}

fn volume_data(handle: &File) -> io::Result<NTFS_VOLUME_DATA_BUFFER> {
    let mut data = NTFS_VOLUME_DATA_BUFFER::default();
    let mut returned = 0;
    let ok = unsafe {
        DeviceIoControl(
            handle.as_raw_handle(),
            FSCTL_GET_NTFS_VOLUME_DATA,
            std::ptr::null(),
            0,
            (&mut data as *mut NTFS_VOLUME_DATA_BUFFER).cast(),
            size_of::<NTFS_VOLUME_DATA_BUFFER>() as u32,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    if returned < size_of::<NTFS_VOLUME_DATA_BUFFER>() as u32
        || data.BytesPerFileRecordSegment == 0
        || data.MftValidDataLength <= 0
    {
        return Err(invalid());
    }
    Ok(data)
}

fn record_count(handle: &File) -> io::Result<u64> {
    let data = volume_data(handle)?;
    Ok((data.MftValidDataLength as u64).div_ceil(u64::from(data.BytesPerFileRecordSegment)))
}

fn enumerate(
    handle: &File,
    ranges: &[FILE_REFERENCE_RANGE],
    buffer: &mut Vec<u64>,
    layout: &mut Layout,
) -> io::Result<()> {
    let flags = QUERY_FILE_LAYOUT_RESTART
        | QUERY_FILE_LAYOUT_INCLUDE_NAMES
        | QUERY_FILE_LAYOUT_INCLUDE_STREAMS
        | QUERY_FILE_LAYOUT_INCLUDE_STREAMS_WITH_NO_CLUSTERS_ALLOCATED;
    // The Windows ABI has a 16-byte input header followed by an inline range array.
    let mut input = Vec::with_capacity(2 + 2 * ranges.len().max(1));
    input.push((u64::from(flags) << 32) | ranges.len() as u64);
    input.push(if ranges.is_empty() {
        0
    } else {
        QUERY_FILE_LAYOUT_FILTER_TYPE_FILEID as u64
    });
    for range in ranges {
        input.extend([
            range.StartingFileReferenceNumber,
            range.EndingFileReferenceNumber,
        ]);
    }
    if ranges.is_empty() {
        input.extend([0, 0]);
    }
    loop {
        let mut returned = 0;
        let capacity = buffer.len() * 8;
        // Both buffers stay aligned and alive through this synchronous call.
        let ok = unsafe {
            DeviceIoControl(
                handle.as_raw_handle(),
                FSCTL_QUERY_FILE_LAYOUT,
                input.as_ptr().cast(),
                (input.len() * 8) as u32,
                buffer.as_mut_ptr().cast(),
                capacity as u32,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            let e = io::Error::last_os_error();
            match e.raw_os_error().map(|n| n as u32) {
                Some(ERROR_HANDLE_EOF) => break,
                Some(ERROR_INSUFFICIENT_BUFFER) if capacity < 64 * 1024 * 1024 => {
                    buffer.resize(buffer.len() * 2, 0);
                    continue;
                }
                _ => return Err(e),
            }
        }
        if returned as usize > capacity {
            return Err(invalid());
        }
        let bytes =
            unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), returned as usize) };
        layout.batch(bytes, ranges)?;
        input[0] &= !(u64::from(QUERY_FILE_LAYOUT_RESTART) << 32);
    }
    Ok(())
}

fn buffer() -> Vec<u64> {
    vec![0; 256 * 1024]
}

fn sequential(handle: &File) -> io::Result<Layout> {
    let mut layout = Layout::default();
    enumerate(handle, &[], &mut buffer(), &mut layout)?;
    Ok(layout)
}

pub fn scan(path: &Path) -> io::Result<Index> {
    scan_auto(path, None)
}

pub fn scan_auto(path: &Path, workers: Option<usize>) -> io::Result<Index> {
    check_workers(workers)?;
    let root = checked_root(path)?;
    let handle = open_volume(&root)?;
    if automatic_workers(&handle) == 1 || workers == Some(1) {
        return scan_layout(&root, workers);
    }
    match raw::scan(&root, workers) {
        Ok(index) => Ok(index),
        Err(error) => {
            let mut index = scan_layout(&root, workers)?;
            index.warnings.push(format!(
                "Direct MFT scan failed. Used Windows layout enumeration. {error}"
            ));
            Ok(index)
        }
    }
}

pub fn scan_with_workers(path: &Path, workers: usize) -> io::Result<Index> {
    scan_layout(path, Some(workers))
}

pub fn scan_mft(path: &Path, workers: Option<usize>) -> io::Result<Index> {
    check_workers(workers)?;
    raw::scan(path, workers)
}

fn check_workers(workers: Option<usize>) -> io::Result<()> {
    if workers.is_some_and(|n| !(1..=64).contains(&n)) {
        return Err(io::Error::other("Use 1 to 64 workers"));
    }
    Ok(())
}

fn automatic_workers(handle: &File) -> usize {
    let query = STORAGE_PROPERTY_QUERY {
        PropertyId: StorageDeviceSeekPenaltyProperty,
        ..Default::default()
    };
    let mut descriptor = DEVICE_SEEK_PENALTY_DESCRIPTOR::default();
    let mut returned = 0;
    let ok = unsafe {
        DeviceIoControl(
            handle.as_raw_handle(),
            IOCTL_STORAGE_QUERY_PROPERTY,
            (&query as *const STORAGE_PROPERTY_QUERY).cast(),
            size_of::<STORAGE_PROPERTY_QUERY>() as u32,
            (&mut descriptor as *mut DEVICE_SEEK_PENALTY_DESCRIPTOR).cast(),
            size_of::<DEVICE_SEEK_PENALTY_DESCRIPTOR>() as u32,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0
        || returned < size_of::<DEVICE_SEEK_PENALTY_DESCRIPTOR>() as u32
        || descriptor.IncursSeekPenalty
    {
        return 1;
    }
    std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(16)
}

pub fn scan_layout(path: &Path, requested: Option<usize>) -> io::Result<Index> {
    check_workers(requested)?;
    let root = checked_root(path)?;
    let handle = open_volume(&root)?;
    let mut workers = requested.unwrap_or_else(|| automatic_workers(&handle));
    let count = if workers > 1 {
        record_count(&handle)?
    } else {
        0
    };
    if requested.is_none() && workers > 1 {
        workers = (workers as u64).min(count.div_ceil(65_536)) as usize;
    }
    let layout = if workers == 1 {
        sequential(&handle)?
    } else {
        // Equal record counts can contain very different numbers of live files.
        // Give each reader more ranges as it finishes to reduce the tail latency.
        let width = count.div_ceil(workers as u64 * 4).max(16_384);
        workers = (workers as u64).min(count.div_ceil(width)) as usize;
        let next = AtomicU64::new(0);
        let result = std::thread::scope(|scope| -> io::Result<Layout> {
            let mut handles = Vec::new();
            for _ in 0..workers {
                let next = &next;
                let reader = open_volume(&root)?;
                handles.push(scope.spawn(move || -> io::Result<Layout> {
                    let mut layout = Layout::default();
                    let mut buffer = buffer();
                    loop {
                        let first = next.fetch_add(width, Ordering::Relaxed);
                        if first >= count {
                            break;
                        }
                        let range = FILE_REFERENCE_RANGE {
                            StartingFileReferenceNumber: first,
                            EndingFileReferenceNumber: (first + width).min(count) - 1,
                        };
                        enumerate(&reader, &[range], &mut buffer, &mut layout)?;
                    }
                    Ok(layout)
                }));
            }
            let mut partials = handles.into_iter().map(|t| {
                t.join()
                    .map_err(|_| io::Error::other("NTFS scan worker panicked"))?
            });
            let mut layout = partials.next().ok_or_else(invalid)??;
            for partial in partials {
                layout.merge(partial?);
            }
            Ok(layout)
        });
        match result {
            Err(ref err)
                if err.kind() == io::ErrorKind::Unsupported
                    || matches!(
                        err.raw_os_error().map(|n| n as u32),
                        Some(
                            ERROR_INVALID_FUNCTION | ERROR_NOT_SUPPORTED | ERROR_INVALID_PARAMETER
                        )
                    ) =>
            {
                workers = 1;
                sequential(&handle)?
            }
            other => other?,
        }
    };
    let mut index = Index::new(root, "ntfs-layout");
    index.workers = workers;
    layout.finish(index)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn batch() -> Vec<u8> {
        let mut buffer = vec![0; 16 + 40 + 32 + 48];
        buffer[..4].copy_from_slice(&1u32.to_le_bytes());
        buffer[4..8].copy_from_slice(&16u32.to_le_bytes());
        let file = &mut buffer[16..];
        file[16..24].copy_from_slice(&42u64.to_le_bytes());
        file[24..28].copy_from_slice(&40u32.to_le_bytes());
        file[28..32].copy_from_slice(&72u32.to_le_bytes());
        let name = &mut file[40..72];
        name[8..16].copy_from_slice(&5u64.to_le_bytes());
        name[16..20].copy_from_slice(&2u32.to_le_bytes());
        name[24..26].copy_from_slice(&u16::from(b'x').to_le_bytes());
        let stream = &mut file[72..];
        stream[16..24].copy_from_slice(&4096u64.to_le_bytes());
        stream[24..32].copy_from_slice(&7u64.to_le_bytes());
        buffer
    }
    #[test]
    fn parses_unnamed_stream_and_keeps_logical_and_allocated_separate() {
        let mut layout = Layout::default();
        layout.batch(&batch(), &[]).unwrap();
        let index = layout.finish(Index::new("D:\\".into(), "test")).unwrap();
        assert_eq!(index.directories[0].usage.logical_bytes, 7);
        assert_eq!(index.directories[0].usage.allocated_bytes, Some(4096));
        assert_eq!(index.largest_files[0].path, Path::new(r"D:\x"));
    }
    #[test]
    fn rejects_truncated_records_and_bad_offsets() {
        let bytes = batch();
        for end in 0..bytes.len() {
            assert!(Layout::default().batch(&bytes[..end], &[]).is_err());
        }
        let mut bad = bytes;
        bad[16 + 24..16 + 28].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(Layout::default().batch(&bad, &[]).is_err());
    }

    #[test]
    fn partition_filters_use_record_numbers_without_the_sequence_bits() {
        let mut bytes = batch();
        bytes[32..40].copy_from_slice(&((7u64 << 48) | 42).to_le_bytes());
        let mut layout = Layout::default();
        let ranges = [
            FILE_REFERENCE_RANGE {
                StartingFileReferenceNumber: 24,
                EndingFileReferenceNumber: 30,
            },
            FILE_REFERENCE_RANGE {
                StartingFileReferenceNumber: 42,
                EndingFileReferenceNumber: 42,
            },
        ];
        layout.batch(&bytes, &ranges).unwrap();
        bytes[32..40].copy_from_slice(&43u64.to_le_bytes());
        assert_eq!(
            layout.batch(&bytes, &ranges).unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
    }

    #[test]
    fn merging_shards_preserves_cross_partition_parents_and_top_files() {
        let mut parent = Layout {
            root: Some(5),
            ..Default::default()
        };
        parent.add(42, 5, b"f\0o\0l\0d\0e\0r\0", FILE_ATTRIBUTE_DIRECTORY, 0, 0);
        let mut child = Layout::default();
        child.add(
            83,
            5,
            b"s\0i\0b\0l\0i\0n\0g\0",
            FILE_ATTRIBUTE_DIRECTORY,
            0,
            0,
        );
        child.add(
            84,
            83,
            b"n\0e\0s\0t\0e\0d\0",
            FILE_ATTRIBUTE_DIRECTORY,
            0,
            0,
        );
        for n in 1u64..=40 {
            let mut bytes = batch();
            let file = &mut bytes[16..];
            file[16..24].copy_from_slice(&(42 + n).to_le_bytes());
            file[48..56].copy_from_slice(&42u64.to_le_bytes());
            file[96..104].copy_from_slice(&n.to_le_bytes());
            if n % 2 == 0 {
                parent.batch(&bytes, &[]).unwrap();
            } else {
                child.batch(&bytes, &[]).unwrap();
            }
        }
        parent.merge(child);
        let index = parent.finish(Index::new("D:\\".into(), "test")).unwrap();
        assert_eq!(index.directories[0].usage.files, 40);
        assert_eq!(index.directories[1].usage.logical_bytes, 820);
        assert_eq!(index.directories.len(), 4);
        assert_eq!(index.path(3), Path::new(r"D:\sibling\nested"));
        assert_eq!(index.directories[0].usage.allocated_bytes, Some(40 * 4096));
        assert_eq!(index.largest_files.len(), 32);
        assert_eq!(index.largest_files[0].logical_bytes, 40);
        assert_eq!(index.largest_files[31].logical_bytes, 9);
    }
}
