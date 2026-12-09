use spacetess::{clean, scan};
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};
use tempfile::tempdir;

fn python(root: &Path) -> PathBuf {
    let dir = root.join("__pycache__");
    fs::create_dir_all(&dir).unwrap();
    fs::write(root.join("app.py"), b"pass").unwrap();
    let mut header = [0; 32];
    header[2..4].copy_from_slice(b"\r\n");
    fs::write(dir.join("app.cpython-312.pyc"), header).unwrap();
    dir
}
fn cargo_cache(root: &Path) -> PathBuf {
    let target = root.join("target");
    let cache = target.join("debug/incremental");
    fs::create_dir_all(cache.join("unit")).unwrap();
    fs::write(root.join("Cargo.toml"), "[workspace]").unwrap();
    fs::write(
        target.join("CACHEDIR.TAG"),
        "Signature: 8a477f597d28d172789f06886806bc55\n",
    )
    .unwrap();
    fs::write(target.join("debug/.cargo-lock"), "").unwrap();
    fs::write(cache.join("unit/query-cache.bin"), [1; 100]).unwrap();
    cache
}
#[test]
fn parallel_scans_agree_on_sizes_ranking_and_empty_folders() {
    let t = tempdir().unwrap();
    fs::create_dir(t.path().join("empty")).unwrap();
    for i in 0..80 {
        let dir = t.path().join(format!("資料_{i}"));
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("leaf.bin"), vec![0; i]).unwrap();
    }
    let a = scan::walk(t.path(), 1).unwrap();
    let b = scan::walk(t.path(), 4).unwrap();
    assert_eq!(a.directories[0].usage, b.directories[0].usage);
    assert_eq!(a.directories.len(), 82);
    assert_eq!(a.directories[0].usage.files, 80);
    assert_eq!(a.directories[0].usage.logical_bytes, 3160);
    assert_eq!(a.largest_files.len(), 32);
    assert_eq!(a.largest_files[0].logical_bytes, 79);
    assert_eq!(a.largest_files.last().unwrap().logical_bytes, 48);
    assert_eq!(a.largest_files[0].path, b.largest_files[0].path);
}
#[test]
fn policy_applies_recency_size_goal_and_scope() {
    let t = tempdir().unwrap();
    python(t.path());
    cargo_cache(t.path());
    let index = scan::walk(t.path(), 3).unwrap();
    let both = clean::plan(&index, Duration::ZERO, 0, None);
    assert_eq!(both.logical_bytes, 132);
    assert_eq!(both.candidates.len(), 2);
    assert_eq!(
        clean::plan(&index, Duration::ZERO, 0, Some(50)).logical_bytes,
        100
    );
    assert_eq!(
        clean::plan(&index, Duration::ZERO, 50, None)
            .candidates
            .len(),
        1
    );
    assert!(
        clean::plan(&index, Duration::from_secs(3600), 0, None)
            .candidates
            .is_empty()
    );
}
#[test]
fn python_review_rejects_foreign_files_missing_sources_and_changes() {
    let t = tempdir().unwrap();
    let dir = python(t.path());
    let review = clean::Review::open(&dir).unwrap();
    review.verify().unwrap();
    fs::write(dir.join("notes.txt"), "keep").unwrap();
    assert!(review.verify().is_err());
    fs::remove_file(dir.join("notes.txt")).unwrap();
    fs::remove_file(t.path().join("app.py")).unwrap();
    assert!(clean::inspect(&dir).is_err());
}
#[test]
fn rejects_unsigned_cargo_and_foreign_incremental_directories() {
    let t = tempdir().unwrap();
    let dir = cargo_cache(t.path());
    assert_eq!(clean::inspect(&dir).unwrap().files, 1);
    fs::write(t.path().join("target/CACHEDIR.TAG"), "not a cache tag").unwrap();
    assert!(clean::inspect(&dir).is_err());
    assert!(clean::inspect(t.path()).is_err());
}

#[test]
fn a_replacement_at_the_reviewed_path_requires_a_new_preview() {
    let t = tempdir().unwrap();
    let cache = python(t.path());
    let review = clean::Review::open(&cache).unwrap();
    fs::rename(&cache, t.path().join("old-cache")).unwrap();
    python(t.path());
    assert!(review.verify().is_err());
}

#[test]
fn clean_cli_previews_and_cancels_without_changes() {
    use std::{
        io::Write,
        process::{Command, Stdio},
    };
    let t = tempdir().unwrap();
    let cache = python(t.path());
    let cli = env!("CARGO_BIN_EXE_spacetess");
    let preview = Command::new(cli).arg("clean").arg(&cache).output().unwrap();
    assert!(preview.status.success());
    let json: serde_json::Value = serde_json::from_slice(&preview.stdout).unwrap();
    assert_eq!(json["logical_bytes"], 32);
    let mut cmd = Command::new(cli)
        .arg("clean")
        .arg(&cache)
        .arg("--apply")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _ = cmd.stdin.take().unwrap().write_all(b"cancel\n");
    assert!(!cmd.wait().unwrap().success());
    assert!(cache.join("app.cpython-312.pyc").exists());
}
#[test]
fn directory_hard_links_report_logical_bytes_per_name() {
    let t = tempdir().unwrap();
    fs::write(t.path().join("one"), [0; 64]).unwrap();
    fs::hard_link(t.path().join("one"), t.path().join("two")).unwrap();
    assert_eq!(
        scan::walk(t.path(), 1).unwrap().directories[0]
            .usage
            .logical_bytes,
        128
    );
}
#[cfg(windows)]
#[test]
fn junctions_are_not_followed_or_cleaned() {
    use std::process::Command;
    let t = tempdir().unwrap();
    let real = t.path().join("real");
    fs::create_dir(&real).unwrap();
    let cache = cargo_cache(&real);
    let link = cache.join("redirected");
    let result = Command::new("cmd")
        .current_dir(&cache)
        .args(["/d", "/c", "mklink", "/J", "redirected", r"..\..\.."])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(clean::inspect(&cache).is_err());
    assert_eq!(
        scan::walk(&real, 2).unwrap().directories[0].usage.skipped,
        1
    );
    fs::remove_dir(link).unwrap();
}
