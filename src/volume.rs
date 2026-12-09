//! NTFS owns the MFT parser. Request names and stream lengths together through
//! its volume layout iterator instead of opening each file to discover its size.
use crate::scan::{Directory, FileSize, Index, Usage, checked_root};
use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap},
    ffi::OsString,
    fs::{File, OpenOptions},
    io,
    mem::size_of,
    os::windows::{ffi::OsStringExt, fs::OpenOptionsExt, io::AsRawHandle},
    path::{Component, Path, Prefix},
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
    let units: Vec<_> = bytes
        .chunks_exact(2)
        .map(|p| u16::from_le_bytes([p[0], p[1]]))
        .collect();
    OsString::from_wide(&units)
}

#[derive(Default)]
struct Layout {
    range: Option<FILE_REFERENCE_RANGE>,
    children: HashMap<u64, Vec<(u64, OsString)>>,
    direct: HashMap<u64, Usage>,
    largest: BinaryHeap<Reverse<(u64, u64, OsString)>>,
    root: Option<u64>,
}

const RECORD_MASK: u64 = (1 << 48) - 1;

impl Layout {
    fn merge(&mut self, other: Self) {
        self.root = self.root.or(other.root);
        for (parent, mut children) in other.children {
            self.children
                .entry(parent)
                .or_default()
                .append(&mut children);
        }
        for (parent, usage) in other.direct {
            self.direct.entry(parent).or_default().merge(usage);
        }
        self.largest.extend(other.largest);
        while self.largest.len() > 32 {
            self.largest.pop();
        }
    }

    fn file(&mut self, file: &[u8]) -> io::Result<()> {
        let id = u64_at(file, 16)?;
        let record = id & RECORD_MASK;
        if self.range.is_some_and(|r| {
            record < r.StartingFileReferenceNumber || record > r.EndingFileReferenceNumber
        }) {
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
        let usage = self.direct.entry(parent).or_default();
        if attr & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            usage.skipped += 1;
            return Ok(());
        }
        if attr & FILE_ATTRIBUTE_DIRECTORY != 0 {
            self.children
                .entry(parent)
                .or_default()
                .push((id, os_name(bytes)));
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
        usage.files += 1;
        usage.allocated_bytes = Some(
            usage
                .allocated_bytes
                .unwrap_or_default()
                .saturating_add(allocated),
        );
        usage.logical_bytes = usage.logical_bytes.saturating_add(size);
        if self.largest.len() < 32 || size >= self.largest.peek().unwrap().0.0 {
            self.largest.push(Reverse((size, parent, os_name(bytes))));
            if self.largest.len() > 32 {
                self.largest.pop();
            }
        }
        Ok(())
    }

    fn batch(&mut self, b: &[u8]) -> io::Result<()> {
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
                return self.file(row);
            }
            if next < 40 || next > row.len() {
                return Err(invalid());
            }
            self.file(&row[..next])?;
            row = &row[next..];
        }
        Err(invalid())
    }

    fn finish(mut self, mut index: Index) -> io::Result<Index> {
        let root = self
            .root
            .or_else(|| {
                self.direct
                    .keys()
                    .chain(self.children.keys())
                    .find(|k| *k & RECORD_MASK == 5)
                    .copied()
            })
            .ok_or_else(invalid)?;
        let mut by_id = HashMap::from([(root, 0usize)]);
        let mut stack = vec![root];
        while let Some(parent) = stack.pop() {
            let parent_index = by_id[&parent];
            index.directories[parent_index].usage = self.direct.remove(&parent).unwrap_or_default();
            index.directories[parent_index]
                .usage
                .allocated_bytes
                .get_or_insert(0);
            for (id, name) in self.children.remove(&parent).unwrap_or_default() {
                if by_id.insert(id, index.directories.len()).is_some() {
                    return Err(invalid());
                }
                index.directories.push(Directory {
                    parent: Some(parent_index),
                    name,
                    usage: Usage::default(),
                });
                stack.push(id);
            }
        }
        if !self.direct.is_empty() || !self.children.is_empty() {
            index.warnings.push(format!(
                "Unattached or metadata-only directory groups: {} totals, {} child lists",
                self.direct.len(),
                self.children.len()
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
    let disk = match root.components().next() {
        Some(Component::Prefix(p)) if root.parent().is_none() => match p.kind() {
            Prefix::VerbatimDisk(c) | Prefix::Disk(c) => Some(c),
            _ => None,
        },
        _ => None,
    }
    .ok_or_else(|| io::Error::other("Volume scanning requires a local drive root such as D:\\"))?;
    let device = format!(r"\\.\{}:", disk as char);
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

fn record_count(handle: &File) -> io::Result<u64> {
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
    Ok((data.MftValidDataLength as u64).div_ceil(u64::from(data.BytesPerFileRecordSegment)))
}

fn enumerate(handle: File, range: Option<FILE_REFERENCE_RANGE>) -> io::Result<Layout> {
    let mut input = QUERY_FILE_LAYOUT_INPUT {
        Flags: QUERY_FILE_LAYOUT_RESTART
            | QUERY_FILE_LAYOUT_INCLUDE_NAMES
            | QUERY_FILE_LAYOUT_INCLUDE_STREAMS
            | QUERY_FILE_LAYOUT_INCLUDE_STREAMS_WITH_NO_CLUSTERS_ALLOCATED,
        ..Default::default()
    };
    if let Some(range) = range {
        input.Anonymous.FilterEntryCount = 1;
        input.FilterType = QUERY_FILE_LAYOUT_FILTER_TYPE_FILEID;
        input.Filter.FileReferenceRanges = [range];
    }
    let mut buffer = vec![0u64; 256 * 1024];
    let mut layout = Layout {
        range,
        ..Layout::default()
    };
    loop {
        let mut returned = 0;
        let capacity = buffer.len() * 8;
        // Both buffers stay aligned and alive through this synchronous call.
        let ok = unsafe {
            DeviceIoControl(
                handle.as_raw_handle(),
                FSCTL_QUERY_FILE_LAYOUT,
                (&input as *const QUERY_FILE_LAYOUT_INPUT).cast(),
                size_of::<QUERY_FILE_LAYOUT_INPUT>() as u32,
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
        layout.batch(bytes)?;
        input.Flags &= !QUERY_FILE_LAYOUT_RESTART;
    }
    Ok(layout)
}

pub fn scan(path: &Path) -> io::Result<Index> {
    scan_impl(path, None)
}

pub fn scan_with_workers(path: &Path, workers: usize) -> io::Result<Index> {
    if !(1..=64).contains(&workers) {
        return Err(io::Error::other("Use 1 to 64 workers"));
    }
    scan_impl(path, Some(workers))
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
        .min(8)
}

fn scan_impl(path: &Path, requested: Option<usize>) -> io::Result<Index> {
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
        enumerate(handle, None)?
    } else {
        let width = count.div_ceil(workers as u64);
        workers = count.div_ceil(width) as usize;
        let result = std::thread::scope(|scope| -> io::Result<Layout> {
            let mut handles = Vec::new();
            for partition in 0..workers {
                let first = partition as u64 * width;
                let reader = open_volume(&root)?;
                let range = FILE_REFERENCE_RANGE {
                    StartingFileReferenceNumber: first,
                    EndingFileReferenceNumber: (first + width).min(count) - 1,
                };
                handles.push(scope.spawn(move || enumerate(reader, Some(range))));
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
                enumerate(handle, None)?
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
        layout.batch(&batch()).unwrap();
        let index = layout.finish(Index::new("D:\\".into(), "test")).unwrap();
        assert_eq!(index.directories[0].usage.logical_bytes, 7);
        assert_eq!(index.directories[0].usage.allocated_bytes, Some(4096));
        assert_eq!(index.largest_files[0].path, Path::new(r"D:\x"));
    }
    #[test]
    fn rejects_truncated_records_and_bad_offsets() {
        let bytes = batch();
        for end in 0..bytes.len() {
            assert!(Layout::default().batch(&bytes[..end]).is_err());
        }
        let mut bad = bytes;
        bad[16 + 24..16 + 28].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(Layout::default().batch(&bad).is_err());
    }

    #[test]
    fn partition_filters_use_record_numbers_without_the_sequence_bits() {
        let mut bytes = batch();
        bytes[32..40].copy_from_slice(&((7u64 << 48) | 42).to_le_bytes());
        let mut layout = Layout {
            range: Some(FILE_REFERENCE_RANGE {
                StartingFileReferenceNumber: 42,
                EndingFileReferenceNumber: 42,
            }),
            ..Default::default()
        };
        layout.batch(&bytes).unwrap();
        bytes[32..40].copy_from_slice(&43u64.to_le_bytes());
        assert_eq!(
            layout.batch(&bytes).unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
    }

    #[test]
    fn merging_shards_preserves_cross_partition_parents_and_top_files() {
        let mut parent = Layout {
            root: Some(5),
            ..Default::default()
        };
        parent.children.insert(5, vec![(42, "folder".into())]);
        let mut child = Layout::default();
        for n in 1u64..=40 {
            let mut bytes = batch();
            let file = &mut bytes[16..];
            file[16..24].copy_from_slice(&(42 + n).to_le_bytes());
            file[48..56].copy_from_slice(&42u64.to_le_bytes());
            file[96..104].copy_from_slice(&n.to_le_bytes());
            if n % 2 == 0 {
                parent.batch(&bytes).unwrap();
            } else {
                child.batch(&bytes).unwrap();
            }
        }
        parent.merge(child);
        let index = parent.finish(Index::new("D:\\".into(), "test")).unwrap();
        assert_eq!(index.directories[0].usage.files, 40);
        assert_eq!(index.directories[1].usage.logical_bytes, 820);
        assert_eq!(index.directories[0].usage.allocated_bytes, Some(40 * 4096));
        assert_eq!(index.largest_files.len(), 32);
        assert_eq!(index.largest_files[0].logical_bytes, 40);
        assert_eq!(index.largest_files[31].logical_bytes, 9);
    }
}
