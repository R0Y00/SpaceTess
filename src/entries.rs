use std::{ffi::OsString, fs, io, path::Path};

pub(crate) struct Entry {
    pub name: OsString,
    pub directory: bool,
    pub skip: bool,
    pub bytes: u64,
    // Nanoseconds since the Unix epoch. Keep subsecond precision for revalidation.
    pub modified_ns: u64,
}

pub(crate) fn linked(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    meta.is_symlink()
}

pub(crate) fn timestamp(time: std::time::SystemTime) -> u64 {
    time.duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        .min(u64::MAX as u128) as u64
}

#[cfg(windows)]
pub(crate) fn visit(path: &Path, mut emit: impl FnMut(Entry) -> bool) -> io::Result<()> {
    use std::mem::MaybeUninit;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows_sys::Win32::{Foundation::*, Storage::FileSystem::*};

    struct Search(HANDLE);
    impl Drop for Search {
        fn drop(&mut self) {
            unsafe {
                FindClose(self.0);
            }
        }
    }
    let pattern: Vec<u16> = path
        .join("*")
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect();
    let mut data = MaybeUninit::<WIN32_FIND_DATAW>::uninit();
    let mut open = |flags| unsafe {
        FindFirstFileExW(
            pattern.as_ptr(),
            FindExInfoBasic,
            data.as_mut_ptr().cast(),
            FindExSearchNameMatch,
            std::ptr::null(),
            flags,
        )
    };
    let mut handle = open(FIND_FIRST_EX_LARGE_FETCH);
    if handle == INVALID_HANDLE_VALUE
        && io::Error::last_os_error().raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32)
    {
        handle = open(0);
    }
    if handle == INVALID_HANDLE_VALUE {
        let error = io::Error::last_os_error();
        return if error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) {
            Ok(())
        } else {
            Err(error)
        };
    }
    let search = Search(handle);
    loop {
        // A successful FindFirst/FindNext initializes this fixed-size record.
        let row = unsafe { data.assume_init_ref() };
        let end = row
            .cFileName
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(row.cFileName.len());
        let name = &row.cFileName[..end];
        if name != [46] && name != [46, 46] {
            let ticks = (u64::from(row.ftLastWriteTime.dwHighDateTime) << 32)
                | u64::from(row.ftLastWriteTime.dwLowDateTime);
            if !emit(Entry {
                name: OsString::from_wide(name),
                directory: row.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0,
                skip: row.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0,
                bytes: (u64::from(row.nFileSizeHigh) << 32) | u64::from(row.nFileSizeLow),
                modified_ns: ticks.saturating_sub(116444736000000000).saturating_mul(100),
            }) {
                return Ok(());
            }
        }
        if unsafe { FindNextFileW(search.0, data.as_mut_ptr()) } == 0 {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                Ok(())
            } else {
                Err(error)
            };
        }
    }
}

#[cfg(not(windows))]
pub(crate) fn visit(path: &Path, mut emit: impl FnMut(Entry) -> bool) -> io::Result<()> {
    for item in fs::read_dir(path)? {
        let item = item?;
        let meta = item.metadata()?;
        if !emit(Entry {
            name: item.file_name(),
            directory: meta.is_dir(),
            skip: linked(&meta) || !(meta.is_dir() || meta.is_file()),
            bytes: meta.len(),
            modified_ns: timestamp(meta.modified()?),
        }) {
            break;
        }
    }
    Ok(())
}
