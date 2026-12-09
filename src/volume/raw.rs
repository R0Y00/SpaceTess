//! Read the unnamed $MFT stream by volume extent. Resolve ambiguous records
//! through NTFS so both scan paths use the same size and hard-link policies.
use super::*;
use std::os::windows::fs::FileExt;

const CHUNK_BYTES: usize = 4 * 1024 * 1024;
const ALIGNMENT: usize = 4096;
const STANDARD_INFORMATION: u32 = 0x10;
const ATTRIBUTE_LIST: u32 = 0x20;
const FILE_NAME: u32 = 0x30;
const DATA: u32 = 0x80;
const IN_USE: u16 = 1;
const HAS_DIRECTORY_INDEX: u16 = 2;
const UPDATE_SEQUENCE_STRIDE: usize = 512;
const DATA_COMPRESSED_OR_SPARSE: u16 = 0x8001;

fn u16_at(bytes: &[u8], offset: usize) -> io::Result<u16> {
    Ok(u16::from_le_bytes(word(bytes, offset)?))
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ReadJob {
    disk_offset: u64,
    first_record: u64,
    bytes: usize,
}

fn read_jobs(device: &str, volume: &NTFS_VOLUME_DATA_BUFFER) -> io::Result<Vec<ReadJob>> {
    let mft = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES | SYNCHRONIZE)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_NO_BUFFERING)
        .open(format!(r"{device}\$MFT::$DATA"))?;
    let first_vcn = 0i64;
    // The output contains an aligned header followed by NextVcn/LCN pairs.
    let mut response = vec![0u64; 66];
    let bytes = loop {
        let mut returned = 0;
        let ok = unsafe {
            DeviceIoControl(
                mft.as_raw_handle(),
                FSCTL_GET_RETRIEVAL_POINTERS,
                (&first_vcn as *const i64).cast(),
                8,
                response.as_mut_ptr().cast(),
                (response.len() * 8) as u32,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if ok != 0 {
            if returned as usize > response.len() * 8 {
                return Err(invalid());
            }
            break unsafe {
                std::slice::from_raw_parts(response.as_ptr().cast::<u8>(), returned as usize)
            };
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_MORE_DATA as i32) || response.len() >= 131_072 {
            return Err(error);
        }
        response.resize(response.len() * 2, 0);
    };

    let cluster = u64::from(volume.BytesPerCluster);
    let record = u64::from(volume.BytesPerFileRecordSegment);
    let sector = u64::from(volume.BytesPerSector);
    let length = volume.MftValidDataLength as u64;
    let clusters = u64::try_from(volume.TotalClusters).map_err(|_| invalid())?;
    if !cluster.is_power_of_two()
        || !record.is_power_of_two()
        || record < UPDATE_SEQUENCE_STRIDE as u64
        || !sector.is_power_of_two()
        || sector > ALIGNMENT as u64
        || !record.is_multiple_of(sector)
        || !(CHUNK_BYTES as u64).is_multiple_of(record)
        || !length.is_multiple_of(record)
    {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Unsupported NTFS geometry for direct MFT reads",
        ));
    }

    let count = u32_at(bytes, 0)? as usize;
    let mut vcn = u64_at(bytes, 8)?;
    if vcn != 0 || count > bytes.len().saturating_sub(16) / 16 {
        return Err(invalid());
    }
    let mut jobs = Vec::new();
    for extent in bytes[16..].chunks_exact(16).take(count) {
        let next = u64_at(extent, 0)?;
        let lcn = u64_at(extent, 8)?;
        let clusters_in_extent = next
            .checked_sub(vcn)
            .filter(|n| *n != 0)
            .ok_or_else(invalid)?;
        if lcn >= clusters || clusters_in_extent > clusters - lcn {
            return Err(invalid());
        }
        let logical = vcn.checked_mul(cluster).ok_or_else(invalid)?;
        let disk = lcn.checked_mul(cluster).ok_or_else(invalid)?;
        let end = next.checked_mul(cluster).ok_or_else(invalid)?.min(length);
        if logical >= length {
            break;
        }
        if !logical.is_multiple_of(record)
            || !end.is_multiple_of(record)
            || !disk.is_multiple_of(sector)
        {
            return Err(invalid());
        }
        let span = end - logical;
        disk.checked_add(span).ok_or_else(invalid)?;
        for consumed in (0..span).step_by(CHUNK_BYTES) {
            jobs.push(ReadJob {
                disk_offset: disk + consumed,
                first_record: (logical + consumed) / record,
                bytes: (span - consumed).min(CHUNK_BYTES as u64) as usize,
            });
        }
        if end == length {
            return Ok(jobs);
        }
        vcn = next;
    }
    Err(invalid())
}

fn fixup(record: &mut [u8]) -> io::Result<()> {
    let offset = usize::from(u16_at(record, 4)?);
    let count = usize::from(u16_at(record, 6)?);
    let first_attribute = usize::from(u16_at(record, 20)?);
    if count != record.len() / UPDATE_SEQUENCE_STRIDE + 1
        || offset < 42
        || !offset.is_multiple_of(2)
        || offset + count * 2 > UPDATE_SEQUENCE_STRIDE - 2
        || first_attribute < offset + count * 2
    {
        return Err(invalid());
    }
    let marker = word::<2>(record, offset)?;
    for sector in 1..count {
        let end = sector * UPDATE_SEQUENCE_STRIDE - 2;
        if word::<2>(record, end)? != marker {
            return Err(invalid());
        }
        let replacement = word::<2>(record, offset + sector * 2)?;
        record[end..end + 2].copy_from_slice(&replacement);
    }
    Ok(())
}

fn resident(attr: &[u8]) -> io::Result<&[u8]> {
    let start = usize::from(u16_at(attr, 20)?);
    let length = u32_at(attr, 16)? as usize;
    if start < 24 {
        return Err(invalid());
    }
    attr.get(start..)
        .and_then(|bytes| bytes.get(..length))
        .ok_or_else(invalid)
}

#[derive(Default)]
struct Partition {
    layout: Layout,
    deferred: Vec<u64>,
}

impl Partition {
    // The fallback receives base records whose attributes cannot be resolved
    // from this segment alone.
    fn decode(&mut self, number: u64, record: &mut [u8]) -> io::Result<()> {
        if number < 16 && number != 5 {
            return Ok(());
        }
        if !record.starts_with(b"FILE") {
            if record.iter().any(|&byte| byte != 0) {
                self.deferred.push(number);
            }
            return Ok(());
        }
        let flags = u16_at(record, 22)?;
        if flags & IN_USE == 0 {
            return Ok(());
        }
        let sequence = u64::from(u16_at(record, 16)?);
        let id = number | (sequence << 48);
        if number == 5 {
            self.layout.root = Some(id);
            return Ok(());
        }
        // Extension attributes are reconciled at their base record.
        let base = u64_at(record, 32)? & RECORD_MASK;
        if base != 0 {
            return Ok(());
        }
        if self.decode_base(id, record, flags).is_err() {
            self.deferred.push(number);
        }
        Ok(())
    }

    fn decode_base(&mut self, id: u64, record: &mut [u8], flags: u16) -> io::Result<()> {
        fixup(record)?;
        let start = usize::from(u16_at(record, 20)?);
        let used = u32_at(record, 24)? as usize;
        let mut attrs = record.get(start..used).ok_or_else(invalid)?;
        let mut file_attrs = None;
        let mut name = None;
        let mut primary_name = false;
        let mut sizes = None;
        loop {
            let kind = u32_at(attrs, 0)?;
            if kind == u32::MAX {
                break;
            }
            let length = u32_at(attrs, 4)? as usize;
            if length < 24 || !length.is_multiple_of(8) {
                return Err(invalid());
            }
            let attr = attrs.get(..length).ok_or_else(invalid)?;
            attrs = &attrs[length..];
            match kind {
                STANDARD_INFORMATION if attr[8] == 0 => {
                    file_attrs = Some(u32_at(resident(attr)?, 32)?);
                }
                ATTRIBUTE_LIST => return Err(invalid()),
                FILE_NAME if attr[8] == 0 => {
                    let value = resident(attr)?;
                    let characters = *value.get(64).ok_or_else(invalid)?;
                    let namespace = *value.get(65).ok_or_else(invalid)?;
                    if namespace > 3 || characters == 0 {
                        return Err(invalid());
                    }
                    if namespace != 2 && !primary_name {
                        primary_name = namespace & 1 != 0;
                        if name.is_none() || primary_name {
                            name = Some((
                                u64_at(value, 0)?,
                                utf16_bytes(value, 66, u32::from(characters) * 2)?,
                            ));
                        }
                    }
                }
                DATA if attr[9] == 0 => {
                    if sizes.is_some() {
                        return Err(invalid());
                    }
                    sizes = Some(match attr[8] {
                        0 => {
                            let length = resident(attr)?.len() as u64;
                            (length, length.next_multiple_of(8))
                        }
                        1 if u64_at(attr, 16)? == 0 => {
                            let compressed_or_sparse =
                                u16_at(attr, 12)? & DATA_COMPRESSED_OR_SPARSE != 0;
                            let allocated_offset = if compressed_or_sparse { 64 } else { 40 };
                            (u64_at(attr, 48)?, u64_at(attr, allocated_offset)?)
                        }
                        _ => return Err(invalid()),
                    });
                }
                _ => (),
            }
        }
        let mut file_attrs = file_attrs.ok_or_else(invalid)?;
        if flags & HAS_DIRECTORY_INDEX != 0 {
            file_attrs |= FILE_ATTRIBUTE_DIRECTORY;
        }
        let (parent, bytes) = name.ok_or_else(invalid)?;
        let (size, allocated) = match sizes {
            Some(value) => value,
            None if file_attrs & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT) != 0 => {
                (0, 0)
            }
            None => return Err(invalid()),
        };
        self.layout
            .add(id, parent, bytes, file_attrs, size, allocated);
        Ok(())
    }
}

struct AlignedBuffer(std::ptr::NonNull<u8>);

impl AlignedBuffer {
    const LAYOUT: std::alloc::Layout =
        match std::alloc::Layout::from_size_align(CHUNK_BYTES, ALIGNMENT) {
            Ok(layout) => layout,
            Err(_) => panic!("Invalid read buffer layout"),
        };

    fn new() -> io::Result<Self> {
        // Windows unbuffered I/O requires an aligned, initialized buffer.
        std::ptr::NonNull::new(unsafe { std::alloc::alloc_zeroed(Self::LAYOUT) })
            .map(Self)
            .ok_or_else(|| io::Error::from(io::ErrorKind::OutOfMemory))
    }

    fn bytes(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.0.as_ptr(), CHUNK_BYTES) }
    }
}

impl Drop for AlignedBuffer {
    fn drop(&mut self) {
        unsafe { std::alloc::dealloc(self.0.as_ptr(), Self::LAYOUT) }
    }
}

fn ranges(mut records: Vec<u64>) -> Vec<FILE_REFERENCE_RANGE> {
    records.sort_unstable();
    let mut ranges: Vec<FILE_REFERENCE_RANGE> = Vec::new();
    for number in records {
        if let Some(prior) = ranges.last_mut()
            && number <= prior.EndingFileReferenceNumber + 1
        {
            prior.EndingFileReferenceNumber = number;
        } else {
            ranges.push(FILE_REFERENCE_RANGE {
                StartingFileReferenceNumber: number,
                EndingFileReferenceNumber: number,
            });
        }
    }
    ranges
}

pub(super) fn scan(path: &Path, requested: Option<usize>) -> io::Result<Index> {
    let root = checked_root(path)?;
    let volume = open_volume(&root)?;
    let geometry = volume_data(&volume)?;
    let device = volume_device(&root)?;
    let jobs = read_jobs(&device, &geometry)?;
    let parallel = automatic_workers(&volume);
    let workers = requested.unwrap_or(parallel.min(4)).min(jobs.len());
    if workers == 0 {
        return Err(invalid());
    }
    let record_size = geometry.BytesPerFileRecordSegment as usize;
    let next = std::sync::atomic::AtomicUsize::new(0);
    let mut combined = std::thread::scope(|scope| -> io::Result<Partition> {
        let mut readers = Vec::with_capacity(workers);
        for _ in 0..workers {
            let reader = OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
                .custom_flags(FILE_FLAG_NO_BUFFERING)
                .open(&device)?;
            let (jobs, next) = (jobs.as_slice(), &next);
            readers.push(scope.spawn(move || -> io::Result<Partition> {
                let mut buffer = AlignedBuffer::new()?;
                let mut partition = Partition::default();
                while let Some(job) = jobs.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let bytes = &mut buffer.bytes()[..job.bytes];
                    if reader.seek_read(bytes, job.disk_offset)? != bytes.len() {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "Short MFT volume read",
                        ));
                    }
                    for (index, entry) in bytes.chunks_exact_mut(record_size).enumerate() {
                        partition.decode(job.first_record + index as u64, entry)?;
                    }
                }
                Ok(partition)
            }));
        }
        let mut combined = Partition::default();
        for reader in readers {
            let mut partial = reader
                .join()
                .map_err(|_| io::Error::other("MFT scan worker panicked"))??;
            combined.layout.merge(partial.layout);
            combined.deferred.append(&mut partial.deferred);
        }
        Ok(combined)
    })?;
    if read_jobs(&device, &geometry)? != jobs {
        return Err(io::Error::other(
            "MFT extent mapping changed during the scan",
        ));
    }
    let ranges = ranges(combined.deferred);
    if !ranges.is_empty() {
        // Group sparse exceptions after the sequential reads so both access
        // patterns do not compete for the same device.
        let readers = workers.min(ranges.len().div_ceil(512));
        std::thread::scope(|scope| -> io::Result<()> {
            let mut threads = Vec::with_capacity(readers);
            for shard in ranges.chunks(ranges.len().div_ceil(readers)) {
                let handle = open_volume(&root)?;
                threads.push(scope.spawn(move || -> io::Result<Layout> {
                    let mut layout = Layout::default();
                    let mut buffer = buffer();
                    for pending in shard.chunks(2048) {
                        enumerate(&handle, pending, &mut buffer, &mut layout)?;
                    }
                    Ok(layout)
                }));
            }
            for thread in threads {
                let partial = thread
                    .join()
                    .map_err(|_| io::Error::other("MFT reconciliation worker panicked"))??;
                combined.layout.merge(partial);
            }
            Ok(())
        })?;
    }
    let mut index = Index::new(root, "ntfs-mft");
    index.workers = workers;
    combined.layout.finish(index)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixup_restores_sector_tails_and_rejects_a_torn_record() {
        let mut record = [0u8; 1024];
        record[4..6].copy_from_slice(&48u16.to_le_bytes());
        record[6..8].copy_from_slice(&3u16.to_le_bytes());
        record[20..22].copy_from_slice(&56u16.to_le_bytes());
        record[48..54].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
        record[510..512].copy_from_slice(&[1, 2]);
        assert!(fixup(&mut record).is_err());

        record[510..512].copy_from_slice(&[1, 2]);
        record[1022..1024].copy_from_slice(&[1, 2]);
        fixup(&mut record).unwrap();
        assert_eq!(record[510..512], [3, 4]);
        assert_eq!(record[1022..1024], [5, 6]);
    }
}
