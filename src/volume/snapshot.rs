//! Persistent NTFS records and a journal overlay for subsequent scans.
use super::*;
use std::{
    collections::HashSet,
    fs,
    io::{BufWriter, Write},
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

const BASE_MAGIC: &[u8; 8] = b"STXIDX01";
const DELTA_MAGIC: &[u8; 8] = b"STXDLT01";
const BASE_HEADER: usize = 56;
const DELTA_HEADER: usize = 40;
const RECORD: usize = 38;
const MAX_DELTA_SLOTS: usize = 100_000;

#[derive(Clone, Copy)]
struct Checkpoint {
    id: u64,
    first: u64,
    next: u64,
}

fn checkpoint(volume: &File) -> io::Result<Checkpoint> {
    let mut output = [0u64; 12];
    let mut returned = 0;
    // Provide room for the extended versions of the journal header.
    let ok = unsafe {
        DeviceIoControl(
            volume.as_raw_handle(),
            FSCTL_QUERY_USN_JOURNAL,
            std::ptr::null(),
            0,
            output.as_mut_ptr().cast(),
            size_of::<[u64; 12]>() as u32,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let first = output[1].max(output[3]);
    let next = output[2];
    if returned < 56 || first > next || next > i64::MAX as u64 {
        return Err(invalid());
    }
    Ok(Checkpoint {
        id: output[0],
        first,
        next,
    })
}

impl Checkpoint {
    fn permits(self, journal: u64, cursor: u64) -> bool {
        self.id == journal && (self.first..=self.next).contains(&cursor)
    }
}

fn changed(volume: &File, mut cursor: u64, through: Checkpoint) -> io::Result<HashSet<u64>> {
    if !through.permits(through.id, cursor) {
        return Err(invalid());
    }
    let mut slots = HashSet::new();
    if cursor == through.next {
        return Ok(slots);
    }
    let mut buffer = vec![0u64; 128 * 1024];
    // READ_USN_JOURNAL_DATA_V1, with V2 records for 64-bit NTFS references.
    let mut input = [cursor, u64::from(u32::MAX), 0, 0, through.id, 2 | (2 << 16)];
    while cursor < through.next {
        input[0] = cursor;
        let mut returned = 0;
        let ok = unsafe {
            DeviceIoControl(
                volume.as_raw_handle(),
                FSCTL_READ_USN_JOURNAL,
                input.as_ptr().cast(),
                size_of::<[u64; 6]>() as u32,
                buffer.as_mut_ptr().cast(),
                (buffer.len() * 8) as u32,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        if !(8..=buffer.len() * 8).contains(&(returned as usize)) {
            return Err(invalid());
        }
        let bytes =
            unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), returned as usize) };
        cursor = journal_batch(bytes, cursor, through.next, &mut slots)?;
        if slots.len() > MAX_DELTA_SLOTS {
            return Err(io::Error::other(
                "The journal delta exceeds the index refresh budget",
            ));
        }
    }
    Ok(slots)
}

fn journal_batch(
    bytes: &[u8],
    previous: u64,
    until: u64,
    slots: &mut HashSet<u64>,
) -> io::Result<u64> {
    let next = u64_at(bytes, 0)?;
    if next <= previous {
        return Err(invalid());
    }
    let mut rows = &bytes[8..];
    while !rows.is_empty() {
        let len = u32_at(rows, 0)? as usize;
        if len < 60 || !len.is_multiple_of(8) || word::<2>(rows, 4)? != 2u16.to_le_bytes() {
            return Err(invalid());
        }
        let (row, tail) = rows.split_at_checked(len).ok_or_else(invalid)?;
        let usn = u64_at(row, 24)?;
        if usn >= until {
            break;
        }
        if usn < previous {
            return Err(invalid());
        }
        let slot = u64_at(row, 8)? & RECORD_MASK;
        if slot >= 16 {
            slots.insert(slot);
        }
        rows = tail;
    }
    Ok(next)
}

struct Record<'a> {
    id: u64,
    parent: u64,
    logical: u64,
    allocated: u64,
    attrs: u32,
    name: &'a [u8],
    packed: &'a [u8],
}

fn records(mut bytes: &[u8], mut emit: impl FnMut(Record<'_>) -> io::Result<()>) -> io::Result<()> {
    while !bytes.is_empty() {
        let length = usize::from(u16::from_le_bytes(word(bytes, 36)?));
        if length == 0 || length > 510 || !length.is_multiple_of(2) {
            return Err(invalid());
        }
        let (packed, next) = bytes
            .split_at_checked(RECORD + length)
            .ok_or_else(invalid)?;
        emit(Record {
            id: u64_at(packed, 0)?,
            parent: u64_at(packed, 8)?,
            logical: u64_at(packed, 16)?,
            allocated: u64_at(packed, 24)?,
            attrs: u32_at(packed, 32)?,
            name: &packed[RECORD..],
            packed,
        })?;
        bytes = next;
    }
    Ok(())
}

struct Base<'a> {
    serial: u64,
    journal: u64,
    cursor: u64,
    root: u64,
    generation: u64,
    records: &'a [u8],
}

impl<'a> Base<'a> {
    fn read(bytes: &'a [u8]) -> io::Result<Self> {
        if !bytes.starts_with(BASE_MAGIC) {
            return Err(invalid());
        }
        let records = payload(bytes, BASE_HEADER, 48)?;
        Ok(Self {
            serial: u64_at(bytes, 8)?,
            journal: u64_at(bytes, 16)?,
            cursor: u64_at(bytes, 24)?,
            root: u64_at(bytes, 32)?,
            generation: u64_at(bytes, 40)?,
            records,
        })
    }

    fn write(&self, path: &Path) -> io::Result<()> {
        persist(path, BASE_MAGIC, |out| {
            for value in [
                self.serial,
                self.journal,
                self.cursor,
                self.root,
                self.generation,
                self.records.len() as u64,
            ] {
                out.write_all(&value.to_le_bytes())?;
            }
            out.write_all(self.records)
        })
    }
}

fn payload(bytes: &[u8], start: usize, length_offset: usize) -> io::Result<&[u8]> {
    let rows = bytes.get(start..).ok_or_else(invalid)?;
    if rows.len() as u64 != u64_at(bytes, length_offset)? {
        return Err(invalid());
    }
    Ok(rows)
}

struct Delta {
    cursor: u64,
    slots: HashSet<u64>,
    records: Vec<u8>,
}

impl Delta {
    fn empty(cursor: u64) -> Self {
        Self {
            cursor,
            slots: HashSet::new(),
            records: Vec::new(),
        }
    }

    fn read(bytes: &[u8], base: &Base<'_>) -> io::Result<Self> {
        if !bytes.starts_with(DELTA_MAGIC) || u64_at(bytes, 8)? != base.generation {
            return Err(invalid());
        }
        let mut result = Self::empty(u64_at(bytes, 16)?);
        let count = usize::try_from(u64_at(bytes, 24)?).map_err(|_| invalid())?;
        if count > MAX_DELTA_SLOTS || result.cursor < base.cursor {
            return Err(invalid());
        }
        let (slots, rows) = payload(bytes, DELTA_HEADER, 32)?
            .split_at_checked(count * 8)
            .ok_or_else(invalid)?;
        for slot in slots.chunks_exact(8) {
            let slot = u64_at(slot, 0)?;
            if !(16..=RECORD_MASK).contains(&slot) || !result.slots.insert(slot) {
                return Err(invalid());
            }
        }
        result.records.extend_from_slice(rows);
        Ok(result)
    }

    fn write(&self, path: &Path, generation: u64) -> io::Result<()> {
        persist(path, DELTA_MAGIC, |out| {
            for value in [
                generation,
                self.cursor,
                self.slots.len() as u64,
                (self.slots.len() * 8 + self.records.len()) as u64,
            ] {
                out.write_all(&value.to_le_bytes())?;
            }
            for slot in &self.slots {
                out.write_all(&slot.to_le_bytes())?;
            }
            out.write_all(&self.records)
        })
    }

    fn refresh(&mut self, volume: &File, through: Checkpoint) -> io::Result<bool> {
        if through.next == self.cursor {
            return Ok(false);
        }
        let touched = changed(volume, self.cursor, through)?;
        if !touched.is_empty() {
            let mut new_records = Vec::new();
            records(&self.records, |row| {
                if !touched.contains(&(row.id & RECORD_MASK)) {
                    new_records.extend_from_slice(row.packed);
                }
                Ok(())
            })?;
            let groups = raw::ranges(touched.iter().copied().collect());
            let mut layout = Layout::capturing(true);
            let mut buffer = buffer();
            for batch in groups.chunks(2048) {
                enumerate(volume, batch, &mut buffer, &mut layout)?;
            }
            new_records.extend(layout.records.take().expect("record capture enabled"));
            self.records = new_records;
            self.slots.extend(touched);
            if self.slots.len() > MAX_DELTA_SLOTS {
                return Err(io::Error::other(
                    "The journal overlay needs a new base index",
                ));
            }
        }
        self.cursor = through.next;
        Ok(true)
    }

    fn summarize(&self, base: &Base<'_>, root: PathBuf) -> io::Result<Index> {
        if base.root & RECORD_MASK != 5 {
            return Err(invalid());
        }
        let mut layout = Layout {
            root: Some(base.root),
            ..Layout::default()
        };
        let bitmap = self
            .slots
            .iter()
            .copied()
            .max()
            .filter(|&max| max < 64 * 1024 * 1024)
            .map(|max| {
                let mut bitmap = vec![0u64; max as usize / 64 + 1];
                for &slot in &self.slots {
                    bitmap[slot as usize / 64] |= 1 << (slot % 64);
                }
                bitmap
            });
        records(base.records, |row| {
            let slot = row.id & RECORD_MASK;
            let replaced = match &bitmap {
                Some(bits) => usize::try_from(slot / 64)
                    .ok()
                    .and_then(|block| bits.get(block))
                    .is_some_and(|word| word & (1 << (slot % 64)) != 0),
                None => self.slots.contains(&slot),
            };
            if !replaced {
                layout.add(
                    row.id,
                    row.parent,
                    row.name,
                    row.attrs,
                    row.logical,
                    row.allocated,
                );
            }
            Ok(())
        })?;
        records(&self.records, |row| {
            if !self.slots.contains(&(row.id & RECORD_MASK)) {
                return Err(invalid());
            }
            layout.add(
                row.id,
                row.parent,
                row.name,
                row.attrs,
                row.logical,
                row.allocated,
            );
            Ok(())
        })?;
        layout.finish(Index::new(root, "ntfs-usn"))
    }
}

fn persist(
    path: &Path,
    magic: &[u8; 8],
    write: impl FnOnce(&mut BufWriter<&mut File>) -> io::Result<()>,
) -> io::Result<()> {
    // Replace only files owned by this format. A failed or interrupted save
    // leaves the previous checkpoint usable.
    match File::open(path) {
        Ok(mut existing) => {
            use std::io::Read;
            let mut header = [0; 8];
            existing.read_exact(&mut header)?;
            if &header != magic {
                return Err(io::Error::other("The index filename is already in use"));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error),
    }
    let mut temporary = tempfile::NamedTempFile::new_in(path.parent().ok_or_else(invalid)?)?;
    {
        let mut out = BufWriter::with_capacity(1024 * 1024, temporary.as_file_mut());
        out.write_all(magic)?;
        write(&mut out)?;
        out.flush()?;
    }
    temporary.as_file().sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(())
}

pub fn scan_with_snapshot(
    path: &Path,
    directory: &Path,
    workers: Option<usize>,
) -> io::Result<Index> {
    check_workers(workers)?;
    let root = checked_root(path)?;
    let handle = open_volume(&root)?;
    let serial = volume_data(&handle)?.VolumeSerialNumber as u64;
    let before = match checkpoint(&handle) {
        Ok(before) => before,
        Err(error) => {
            let mut index = scan_auto(&root, workers)?;
            index
                .warnings
                .push(format!("The NTFS change journal is unavailable. {error}"));
            return Ok(index);
        }
    };
    fs::create_dir_all(directory)?;
    let base_path = directory.join("spacetess-base.bin");
    let delta_path = directory.join("spacetess-delta.bin");
    if let Ok(contents) = fs::read(&base_path)
        && let Ok(base) = Base::read(&contents)
        && base.serial == serial
        && before.id == base.journal
    {
        let mut delta = fs::read(&delta_path)
            .ok()
            .and_then(|bytes| Delta::read(&bytes, &base).ok())
            .filter(|delta| before.permits(base.journal, delta.cursor))
            .unwrap_or_else(|| Delta::empty(base.cursor));
        if let Ok(updated) = delta.refresh(&handle, before)
            && let Ok(mut index) = delta.summarize(&base, root.clone())
        {
            if updated && let Err(error) = delta.write(&delta_path, base.generation) {
                index
                    .warnings
                    .push(format!("Could not save the journal overlay. {error}"));
            }
            return Ok(index);
        }
    }

    let (mut layout, effective, backend) = match raw::scan_records(&root, workers, true) {
        Ok((layout, readers)) => (layout, readers, "ntfs-mft"),
        Err(_) => {
            let mut layout = Layout::capturing(true);
            enumerate(&handle, &[], &mut buffer(), &mut layout)?;
            (layout, 1, "ntfs-layout")
        }
    };
    let records = layout.records.take().expect("record capture enabled");
    let root_id = layout.root;
    let mut index = Index::new(root, backend);
    index.workers = effective;
    let mut index = layout.finish(index)?;
    if let Some(root) = root_id
        && checkpoint(&handle).is_ok_and(|after| after.permits(before.id, before.next))
    {
        let generation = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64
            ^ u64::from(std::process::id());
        let base = Base {
            serial,
            journal: before.id,
            cursor: before.next,
            root,
            generation,
            records: &records,
        };
        if let Err(error) = base.write(&base_path) {
            index
                .warnings
                .push(format!("Could not save the NTFS base index. {error}"));
        }
    } else {
        index.warnings.push(
            "The journal checkpoint expired during the full scan. The index was not saved.".into(),
        );
    }
    Ok(index)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_batch_coalesces_reused_slots_and_honors_the_checkpoint() {
        let mut batch = 800u64.to_le_bytes().to_vec();
        for (slot, sequence, usn) in [(42, 1, 100u64), (42, 2, 164), (50, 1, 228)] {
            let mut record = [0u8; 64];
            record[..4].copy_from_slice(&64u32.to_le_bytes());
            record[4..6].copy_from_slice(&2u16.to_le_bytes());
            let reference = slot | (sequence << 48);
            record[8..16].copy_from_slice(&u64::to_le_bytes(reference));
            record[24..32].copy_from_slice(&usn.to_le_bytes());
            batch.extend_from_slice(&record);
        }
        let mut slots = HashSet::new();
        assert_eq!(journal_batch(&batch, 100, 228, &mut slots).unwrap(), 800);
        assert_eq!(slots, HashSet::from([42]));
        assert!(journal_batch(&batch, 100, 900, &mut HashSet::new()).is_ok());
        batch.pop();
        assert!(journal_batch(&batch, 100, 900, &mut HashSet::new()).is_err());
    }

    #[test]
    fn snapshot_rejects_incomplete_payloads_and_unrelated_overlays() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("base");
        let base = Base {
            serial: 10,
            journal: 20,
            cursor: 100,
            root: 5,
            generation: 30,
            records: b"stored records",
        };
        base.write(&path).unwrap();
        let mut bytes = fs::read(path).unwrap();
        assert_eq!(Base::read(&bytes).unwrap().records, base.records);
        bytes.pop();
        assert!(Base::read(&bytes).is_err());

        let path = directory.path().join("delta");
        let mut delta = Delta::empty(400);
        delta.slots.insert(42);
        delta.write(&path, base.generation).unwrap();
        let mut bytes = fs::read(path).unwrap();
        let decoded = Delta::read(&bytes, &base).unwrap();
        let live = Checkpoint {
            id: 20,
            first: 300,
            next: 500,
        };
        assert!(!live.permits(base.journal, base.cursor));
        assert!(live.permits(base.journal, decoded.cursor));
        assert_eq!(decoded.slots, delta.slots);
        assert!(
            Delta::read(
                &bytes,
                &Base {
                    generation: 40,
                    ..base
                }
            )
            .is_err()
        );
        bytes.pop();
        assert!(Delta::read(&bytes, &base).is_err());
    }
}
