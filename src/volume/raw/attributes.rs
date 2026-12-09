//! Decode attributes shared by ordinary records and resident attribute lists.
use super::*;

const HAS_DIRECTORY_INDEX: u16 = 2;
const RETAIN_BYTES_PER_READER: usize = 8 * 1024 * 1024;

pub(super) struct Attributes<'a>(&'a [u8]);

impl<'a> Attributes<'a> {
    pub(super) fn new(record: &'a [u8]) -> io::Result<Self> {
        let start = usize::from(u16_at(record, 20)?);
        let used = u32_at(record, 24)? as usize;
        Ok(Self(record.get(start..used).ok_or_else(invalid)?))
    }

    pub(super) fn next(&mut self) -> io::Result<Option<(u32, &'a [u8])>> {
        let kind = u32_at(self.0, 0)?;
        if kind == u32::MAX {
            return Ok(None);
        }
        let length = u32_at(self.0, 4)? as usize;
        if length < 24 || !length.is_multiple_of(8) {
            return Err(invalid());
        }
        let (attr, rest) = self.0.split_at_checked(length).ok_or_else(invalid)?;
        self.0 = rest;
        Ok(Some((kind, attr)))
    }

    fn first_of_kind(mut self, desired: u32) -> io::Result<&'a [u8]> {
        while let Some((kind, attr)) = self.next()? {
            if kind == desired {
                return Ok(attr);
            }
        }
        Err(invalid())
    }

    fn find(mut self, desired: u32, instance: u16) -> io::Result<&'a [u8]> {
        while let Some((kind, attr)) = self.next()? {
            if kind == desired && u16_at(attr, 14)? == instance {
                return Ok(attr);
            }
        }
        Err(invalid())
    }
}

#[derive(Default)]
pub(super) struct FileMetadata<'a> {
    attrs: Option<u32>,
    name: Option<(u64, &'a [u8])>,
    primary_name: bool,
    ambiguous_name: bool,
    sizes: Option<(u64, u64)>,
}

impl<'a> FileMetadata<'a> {
    pub(super) fn add_attribute(
        &mut self,
        kind: u32,
        attr: &'a [u8],
        check_ambiguity: bool,
    ) -> io::Result<()> {
        match kind {
            STANDARD_INFORMATION if attr[8] == 0 => {
                self.attrs = Some(u32_at(resident(attr)?, 32)?);
            }
            FILE_NAME if attr[8] == 0 => {
                let value = resident(attr)?;
                let characters = *value.get(64).ok_or_else(invalid)?;
                let namespace = *value.get(65).ok_or_else(invalid)?;
                if namespace > 3 || characters == 0 {
                    return Err(invalid());
                }
                let primary = namespace & 1 != 0;
                if namespace != 2 {
                    if self.name.is_none() || (!self.primary_name && primary) {
                        self.name = Some((
                            u64_at(value, 0)?,
                            utf16_bytes(value, 66, u32::from(characters) * 2)?,
                        ));
                        self.primary_name = primary;
                        self.ambiguous_name = false;
                    } else if check_ambiguity && self.primary_name == primary {
                        self.ambiguous_name = true;
                    }
                }
            }
            DATA if attr[9] == 0 => {
                if self.sizes.is_some() {
                    return Err(invalid());
                }
                self.sizes = Some(match attr[8] {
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
        Ok(())
    }

    pub(super) fn add_to(self, layout: &mut Layout, id: u64, flags: u16) -> io::Result<()> {
        if self.ambiguous_name {
            return Err(invalid());
        }
        let mut attrs = self.attrs.ok_or_else(invalid)?;
        if flags & HAS_DIRECTORY_INDEX != 0 {
            attrs |= FILE_ATTRIBUTE_DIRECTORY;
        }
        let (parent, name) = self.name.ok_or_else(invalid)?;
        let (size, allocated) = match self.sizes {
            Some(value) => value,
            None if attrs & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT) != 0 => {
                (0, 0)
            }
            None => return Err(invalid()),
        };
        layout.add(id, parent, name, attrs, size, allocated);
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Segments {
    records: HashMap<u64, Box<[u8]>>,
    bases: Vec<u64>,
}

impl Segments {
    pub(super) fn can_retain(&self, record: &[u8]) -> bool {
        self.records.len() < RETAIN_BYTES_PER_READER / record.len()
    }

    pub(super) fn retain(&mut self, id: u64, record: &[u8]) {
        self.records.insert(id, record.into());
    }

    pub(super) fn retain_list(&mut self, id: u64, record: &[u8]) {
        self.retain(id, record);
        self.bases.push(id);
    }

    pub(super) fn merge(&mut self, other: Self) {
        self.records.extend(other.records);
        self.bases.extend(other.bases);
    }

    pub(super) fn resolve(self, layout: &mut Layout, deferred: &mut Vec<u64>) {
        for &base in &self.bases {
            if self.resolve_list(base, layout).is_err() {
                deferred.push(base & RECORD_MASK);
            }
        }
    }

    fn resolve_list(&self, base: u64, layout: &mut Layout) -> io::Result<()> {
        let base_record = self.records.get(&base).ok_or_else(invalid)?;
        let flags = u16_at(base_record, 22)?;
        let list = Attributes::new(base_record)?.first_of_kind(ATTRIBUTE_LIST)?;
        let mut entries = resident(list)?;
        let mut metadata = FileMetadata::default();
        while !entries.is_empty() {
            let kind = u32_at(entries, 0)?;
            let len = usize::from(u16_at(entries, 4)?);
            if len < 26 || !len.is_multiple_of(8) {
                return Err(invalid());
            }
            let (entry, rest) = entries.split_at_checked(len).ok_or_else(invalid)?;
            entries = rest;
            if !matches!(kind, STANDARD_INFORMATION | FILE_NAME | DATA)
                || entry[6] != 0
                || u64_at(entry, 8)? != 0
            {
                continue;
            }
            let reference = u64_at(entry, 16)?;
            let record = self.records.get(&reference).ok_or_else(invalid)?;
            if reference != base && u64_at(record, 32)? != base {
                return Err(invalid());
            }
            let attr = Attributes::new(record)?.find(kind, u16_at(entry, 24)?)?;
            if attr[9] != 0 {
                return Err(invalid());
            }
            metadata.add_attribute(kind, attr, true)?;
        }
        metadata.add_to(layout, base, flags)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attribute(kind: u32, instance: u16, value: &[u8]) -> Vec<u8> {
        let length = (24 + value.len()).next_multiple_of(8);
        let mut attr = vec![0; length];
        attr[..4].copy_from_slice(&kind.to_le_bytes());
        attr[4..8].copy_from_slice(&(length as u32).to_le_bytes());
        attr[14..16].copy_from_slice(&instance.to_le_bytes());
        attr[16..20].copy_from_slice(&(value.len() as u32).to_le_bytes());
        attr[20..22].copy_from_slice(&24u16.to_le_bytes());
        attr[24..24 + value.len()].copy_from_slice(value);
        attr
    }

    fn segment(owner: u64, attrs: &[Vec<u8>]) -> Vec<u8> {
        let mut record = vec![0; 56];
        record[20..22].copy_from_slice(&56u16.to_le_bytes());
        record[32..40].copy_from_slice(&owner.to_le_bytes());
        for attr in attrs {
            record.extend(attr);
        }
        record.extend(u32::MAX.to_le_bytes());
        let used = record.len() as u32;
        record[24..28].copy_from_slice(&used.to_le_bytes());
        record
    }

    #[test]
    fn resolves_extension_names_and_sizes_only_for_the_matching_base_sequence() {
        let base = (2u64 << 48) | 21;
        let extension = (3u64 << 48) | 42;
        let mut list = Vec::new();
        for (kind, reference, instance) in [
            (STANDARD_INFORMATION, base, 0u16),
            (FILE_NAME, extension, 1u16),
            (DATA, extension, 2u16),
        ] {
            let mut entry = [0; 32];
            entry[..4].copy_from_slice(&kind.to_le_bytes());
            entry[4..6].copy_from_slice(&32u16.to_le_bytes());
            entry[16..24].copy_from_slice(&reference.to_le_bytes());
            entry[24..26].copy_from_slice(&instance.to_le_bytes());
            list.extend(entry);
        }
        let base_record = segment(
            0,
            &[
                attribute(STANDARD_INFORMATION, 0, &[0; 36]),
                attribute(ATTRIBUTE_LIST, 3, &list),
            ],
        );
        let mut name = [0; 68];
        name[..8].copy_from_slice(&5u64.to_le_bytes());
        name[64..].copy_from_slice(&[1, 3, b'x', 0]);
        let extension_attrs = [attribute(FILE_NAME, 1, &name), attribute(DATA, 2, &[7; 9])];
        let mut segments = Segments::default();
        segments.retain_list(base, &base_record);
        let mut layout = Layout::default();
        segments.retain(extension, &segment(base ^ (1 << 48), &extension_attrs));
        assert!(segments.resolve_list(base, &mut layout).is_err());
        assert!(layout.groups.is_empty());
        segments.retain(extension, &segment(base, &extension_attrs));
        segments.resolve_list(base, &mut layout).unwrap();
        assert_eq!(layout.groups[&5].usage.logical_bytes, 9);
        assert_eq!(layout.groups[&5].usage.allocated_bytes, Some(16));
        assert_eq!(layout.groups[&5].usage.files, 1);
    }
}
