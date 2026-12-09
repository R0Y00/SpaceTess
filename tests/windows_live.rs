#![cfg(windows)]
use spacetess::{clean, volume};
use std::{env, fs};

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
    for workers in [1, 4] {
        let index = volume::scan_with_workers(root, workers).unwrap();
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
