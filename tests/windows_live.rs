#![cfg(windows)]
use spacetess::{clean, volume};
use std::{env, fs};

#[test]
#[ignore = "reads the workspace NTFS volume and its change journal from an elevated terminal"]
fn persistent_index_refreshes_moved_deleted_and_resized_files() {
    let base = fs::canonicalize(env::current_dir().unwrap().join("target")).unwrap();
    let root = base.ancestors().last().unwrap();
    let fixture = tempfile::tempdir_in(&base).unwrap();
    let cache = tempfile::tempdir().unwrap();
    let path = fixture.path();
    let source = path.join("source");
    let moved = path.join("moved");
    fs::create_dir(&source).unwrap();
    let file = source.join("size");
    fs::write(&file, vec![1; 8192]).unwrap();
    fs::hard_link(&file, source.join("alias")).unwrap();
    fs::write(source.join("gone"), [1; 200]).unwrap();

    fn usage(
        index: &spacetess::scan::Index,
        path: &std::path::Path,
    ) -> Option<spacetess::scan::Usage> {
        index.directories.iter().enumerate().find_map(|(id, node)| {
            (node.name == path.file_name().unwrap() && index.path(id) == path).then_some(node.usage)
        })
    }

    let initial = volume::scan_with_snapshot(root, cache.path(), None).unwrap();
    assert_eq!(usage(&initial, &source).unwrap().logical_bytes, 8392);
    assert_eq!(usage(&initial, &source).unwrap().files, 2);
    fs::rename(&source, &moved).unwrap();
    fs::remove_file(moved.join("gone")).unwrap();
    fs::write(moved.join("size"), vec![3; 32768]).unwrap();
    fs::write(moved.join("added"), [5; 70]).unwrap();
    fs::create_dir(moved.join("empty")).unwrap();

    let refreshed = volume::scan_with_snapshot(root, cache.path(), None).unwrap();
    assert_eq!(refreshed.backend, "ntfs-usn");
    assert!(usage(&refreshed, &source).is_none());
    let resized = usage(&refreshed, &moved).unwrap();
    assert_eq!(resized.logical_bytes, 32838);
    assert_eq!(resized.files, 2);
    assert!(usage(&refreshed, &moved.join("empty")).is_some());
    let reference = volume::scan_with_workers(root, 4).unwrap();
    assert_eq!(Some(resized), usage(&reference, &moved));

    let resumed = volume::scan_with_snapshot(root, cache.path(), None).unwrap();
    assert_eq!(resumed.backend, "ntfs-usn");
    assert_eq!(Some(resized), usage(&resumed, &moved));
}

#[test]
#[ignore = "reads the full workspace NTFS volume from an elevated terminal"]
fn volume_counts_resident_nonresident_and_hard_linked_data() {
    let base = fs::canonicalize(env::current_dir().unwrap().join("target")).unwrap();
    let fixture = tempfile::tempdir_in(&base).unwrap();
    let path = fixture.path();
    fs::write(path.join("tiny"), [1; 33]).unwrap();
    fs::write(path.join("large"), vec![0; 1024 * 1024]).unwrap();
    fs::hard_link(path.join("large"), path.join("alias")).unwrap();
    let root = base.ancestors().last().unwrap();
    assert!(volume::supports_root(root).unwrap());
    let mut sequential = None;
    for (direct, workers) in [(false, 1), (false, 4), (true, 4)] {
        let index = if direct {
            volume::scan_mft(root, Some(workers)).unwrap()
        } else {
            volume::scan_with_workers(root, workers).unwrap()
        };
        let (_, node) = index
            .directories
            .iter()
            .enumerate()
            .find(|(id, node)| node.name == path.file_name().unwrap() && index.path(*id) == path)
            .unwrap();
        let usage = node.usage;
        assert_eq!(usage.logical_bytes, 1024 * 1024 + 33);
        assert_eq!(usage.files, 2);
        assert!(usage.allocated_bytes.unwrap() > 0);
        if let Some(expected) = sequential {
            assert_eq!(usage, expected);
        } else {
            sequential = Some(usage);
        }
    }
}

#[test]
#[ignore = "creates sparse and compressed temporary files and reads the workspace NTFS volume"]
fn direct_scan_matches_windows_for_sparse_and_compressed_streams() {
    use std::{
        io::{Seek, SeekFrom, Write},
        os::windows::io::AsRawHandle,
    };
    use windows_sys::Win32::System::{
        IO::DeviceIoControl,
        Ioctl::{FSCTL_SET_COMPRESSION, FSCTL_SET_SPARSE},
    };
    let base = fs::canonicalize(env::current_dir().unwrap().join("target")).unwrap();
    let fixture = tempfile::tempdir_in(&base).unwrap();
    let path = fixture.path();
    let mut sparse = fs::File::create(path.join("sparse")).unwrap();
    let mut compressed = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path.join("compressed"))
        .unwrap();
    let format = 1u16;
    let mut bytes = 0;
    assert_ne!(
        unsafe {
            DeviceIoControl(
                sparse.as_raw_handle(),
                FSCTL_SET_SPARSE,
                std::ptr::null(),
                0,
                std::ptr::null_mut(),
                0,
                &mut bytes,
                std::ptr::null_mut(),
            )
        },
        0
    );
    assert_ne!(
        unsafe {
            DeviceIoControl(
                compressed.as_raw_handle(),
                FSCTL_SET_COMPRESSION,
                (&format as *const u16).cast(),
                2,
                std::ptr::null_mut(),
                0,
                &mut bytes,
                std::ptr::null_mut(),
            )
        },
        0
    );
    sparse.seek(SeekFrom::Start(1024 * 1024)).unwrap();
    sparse.write_all(&[7; 33]).unwrap();
    compressed.write_all(&vec![7; 1024 * 1024]).unwrap();
    sparse.sync_all().unwrap();
    compressed.sync_all().unwrap();
    drop((sparse, compressed));
    // Enough long names to require filename attributes in extension records.
    let original = path.join("original");
    fs::write(&original, [1; 33]).unwrap();
    for index in 0..18 {
        fs::hard_link(
            &original,
            path.join(format!("{}_{}", "alias".repeat(30), index)),
        )
        .unwrap();
    }
    let root = base.ancestors().last().unwrap();
    let layout = volume::scan_with_workers(root, 4).unwrap();
    let direct = volume::scan_mft(root, Some(4)).unwrap();
    let usage = |index: &spacetess::scan::Index| {
        index
            .directories
            .iter()
            .enumerate()
            .find(|(id, node)| node.name == path.file_name().unwrap() && index.path(*id) == path)
            .unwrap()
            .1
            .usage
    };
    assert_eq!(usage(&layout), usage(&direct));
    assert_eq!(usage(&direct).files, 3);
    assert_eq!(usage(&direct).logical_bytes, 2 * 1024 * 1024 + 66);
}

#[test]
#[ignore = "sends a generated test cache to the Windows Recycle Bin"]
fn recycle_only_the_reviewed_fixture() {
    let fixture = tempfile::tempdir().unwrap();
    let source = fixture.path().join("fixture.py");
    fs::write(&source, "pass").unwrap();
    let cache = fixture.path().join("__pycache__");
    fs::create_dir(&cache).unwrap();
    let mut header = [0; 16];
    header[2..4].copy_from_slice(b"\r\n");
    fs::write(cache.join("fixture.cpython-312.pyc"), header).unwrap();
    let review = clean::Review::open(&cache).unwrap();
    review.recycle().unwrap();
    assert!(!cache.exists());
    assert!(source.is_file());
}
