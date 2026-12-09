use crate::{entries, scan::Index};
use same_file::Handle;
use serde::Serialize;
use std::{
    collections::hash_map::DefaultHasher,
    fs,
    hash::{Hash, Hasher},
    io::{self, Read},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

const TAG: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";

#[derive(Debug, Copy, Clone, Eq, PartialEq, Serialize)]
pub enum Rule {
    CargoIncremental,
    PythonBytecode,
}

#[derive(Debug, Serialize)]
pub struct Candidate {
    #[serde(serialize_with = "crate::display_path")]
    pub path: PathBuf,
    pub rule: Rule,
    pub evidence: &'static str,
    pub files: u64,
    pub logical_bytes: u64,
    pub latest_write_ns: u64,
    #[serde(skip)]
    signature: u64,
}

fn ordinary_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && !entries::linked(&m))
}

fn has_tag(path: &Path) -> bool {
    if !ordinary_file(path) {
        return false;
    }
    let mut header = [0; 43];
    fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut header))
        .is_ok()
        && header == TAG
}

fn rule(path: &Path) -> Option<(Rule, &'static str)> {
    let name = path.file_name()?;
    if name == "__pycache__" {
        return Some((
            Rule::PythonBytecode,
            "CPython bytecode names, bytecode headers and matching source files",
        ));
    }
    if name != "incremental" {
        return None;
    }
    let profile = path.parent()?;
    let target = profile.parent()?;
    if !(profile.ends_with("debug") || profile.ends_with("release"))
        || !target.ends_with("target")
        || !ordinary_file(&target.parent()?.join("Cargo.toml"))
        || !ordinary_file(&profile.join(".cargo-lock"))
        || !has_tag(&target.join("CACHEDIR.TAG"))
    {
        return None;
    }
    Some((
        Rule::CargoIncremental,
        "Cargo manifest, cache tag signature, standard profile and Cargo build lock marker",
    ))
}

fn python_file(path: &Path, source_root: &Path) -> bool {
    let Some(stem) = path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_suffix(".pyc"))
    else {
        return false;
    };
    let Some((module, tag)) = stem.rsplit_once(".cpython-") else {
        return false;
    };
    let version = tag
        .strip_suffix(".opt-1")
        .or_else(|| tag.strip_suffix(".opt-2"))
        .unwrap_or(tag);
    if module.is_empty()
        || version.is_empty()
        || !version.bytes().all(|v| v.is_ascii_digit())
        || !ordinary_file(&source_root.join(format!("{module}.py")))
    {
        return false;
    }
    let mut header = [0; 16];
    fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut header))
        .is_ok()
        && header[2..4] == *b"\r\n"
}

fn check_ancestors(path: &Path) -> io::Result<()> {
    for ancestor in path.ancestors().filter(|p| !p.as_os_str().is_empty()) {
        let m = fs::symlink_metadata(ancestor)?;
        if entries::linked(&m) || !m.is_dir() {
            return Err(io::Error::other("Redirected or non-directory path"));
        }
        if ancestor
            .file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case("$Recycle.Bin"))
        {
            return Err(io::Error::other("Path is already in the Recycle Bin"));
        }
    }
    Ok(())
}

pub fn inspect(path: &Path) -> io::Result<Candidate> {
    inspect_before(path, u64::MAX)?
        .ok_or_else(|| io::Error::other("Cache write time is out of range"))
}

fn inspect_before(path: &Path, cutoff: u64) -> io::Result<Option<Candidate>> {
    let path = std::path::absolute(path)?;
    check_ancestors(&path)?;
    let path = fs::canonicalize(path)?;
    let (rule, evidence) =
        rule(&path).ok_or_else(|| io::Error::other("No supported cache rule matches this path"))?;
    let mut candidate = Candidate {
        path: path.clone(),
        rule,
        evidence,
        files: 0,
        logical_bytes: 0,
        latest_write_ns: entries::timestamp(fs::metadata(&path)?.modified()?),
        signature: 0,
    };
    let mut stack = vec![path.clone()];
    if candidate.latest_write_ns > cutoff {
        return Ok(None);
    }
    while let Some(dir) = stack.pop() {
        let meta = fs::symlink_metadata(&dir)?;
        if !meta.is_dir() || entries::linked(&meta) {
            return Err(io::Error::other(
                "Cache directory was replaced during inspection",
            ));
        }
        let mut valid = true;
        entries::visit(&dir, |e| {
            candidate.latest_write_ns = candidate.latest_write_ns.max(e.modified_ns);
            if candidate.latest_write_ns > cutoff {
                return false;
            }
            let child = dir.join(&e.name);
            if e.skip
                || (rule == Rule::PythonBytecode
                    && (e.directory || !python_file(&child, path.parent().unwrap())))
            {
                valid = false;
                return false;
            }
            let mut hash = DefaultHasher::new();
            child.hash(&mut hash);
            (e.directory, e.bytes, e.modified_ns).hash(&mut hash);
            candidate.signature = candidate.signature.wrapping_add(hash.finish());
            if e.directory {
                stack.push(child);
            } else {
                candidate.files += 1;
                candidate.logical_bytes = candidate.logical_bytes.saturating_add(e.bytes);
            }
            true
        })?;
        if candidate.latest_write_ns > cutoff {
            return Ok(None);
        }
        if !valid {
            return Err(io::Error::other(
                "Cache contains redirected or unrecognized entries",
            ));
        }
    }
    if candidate.files == 0 {
        return Err(io::Error::other("Cache is empty"));
    }
    Ok(Some(candidate))
}

#[derive(Serialize)]
pub struct Plan {
    pub candidates: Vec<Candidate>,
    pub logical_bytes: u64,
    pub rejected_or_unreadable: usize,
}

pub fn plan(index: &Index, age: Duration, minimum: u64, goal: Option<u64>) -> Plan {
    let now = entries::timestamp(SystemTime::now());
    let cutoff = now.saturating_sub(age.as_nanos().min(u64::MAX as u128) as u64);
    let mut shortlist = Vec::new();
    let mut rejected = 0;
    for (id, node) in index.directories.iter().enumerate() {
        let name = if id == 0 {
            index.root.file_name()
        } else {
            Some(node.name.as_os_str())
        };
        if !name.is_some_and(|n| n == "incremental" || n == "__pycache__")
            || node.usage.logical_bytes < minimum
            || node.usage.latest_observed_write_ns > cutoff
        {
            continue;
        }
        shortlist.push((std::cmp::Reverse(node.usage.logical_bytes), index.path(id)));
    }
    // Subtree totals put parents before children; path order resolves equal sizes.
    shortlist.sort_unstable();
    let mut selected = std::collections::HashSet::new();
    let mut candidates = Vec::new();
    let mut total: u64 = 0;
    for (_, path) in shortlist {
        if goal.is_some_and(|limit| total >= limit) {
            break;
        }
        if path.ancestors().any(|parent| selected.contains(parent)) {
            continue;
        }
        match inspect_before(&path, cutoff) {
            Ok(Some(c)) if c.logical_bytes >= minimum => {
                total = total.saturating_add(c.logical_bytes);
                selected.insert(path);
                candidates.push(c)
            }
            Ok(_) => (),
            Err(_) => rejected += 1,
        }
    }
    candidates.sort_by(|a, b| {
        b.logical_bytes
            .cmp(&a.logical_bytes)
            .then(a.path.cmp(&b.path))
    });
    Plan {
        candidates,
        logical_bytes: total,
        rejected_or_unreadable: rejected,
    }
}

/// Holds the original directory identity while the caller reviews the preview.
pub struct Review {
    candidate: Candidate,
    identity: Handle,
    #[cfg(windows)]
    _parents: Vec<fs::File>,
}
impl Review {
    pub fn open(path: &Path) -> io::Result<Self> {
        let path = std::path::absolute(path)?;
        check_ancestors(&path)?;
        #[cfg(windows)]
        let parents = pin_parents(&path)?;
        let identity = Handle::from_path(&path)?;
        let candidate = inspect(&path)?;
        Ok(Self {
            candidate,
            identity,
            #[cfg(windows)]
            _parents: parents,
        })
    }
    pub fn preview(&self) -> &Candidate {
        &self.candidate
    }
    pub fn verify(&self) -> io::Result<()> {
        if self.identity != Handle::from_path(&self.candidate.path)? {
            return Err(io::Error::other("Directory was replaced"));
        }
        let current = inspect(&self.candidate.path)?;
        let prior = &self.candidate;
        if current.signature != prior.signature
            || current.rule != prior.rule
            || current.files != prior.files
            || current.logical_bytes != prior.logical_bytes
            || current.latest_write_ns != prior.latest_write_ns
        {
            return Err(io::Error::other(
                "Cache changed since preview; review it again",
            ));
        }
        Ok(())
    }
    #[cfg(windows)]
    pub fn recycle(self) -> io::Result<()> {
        self.verify()?;
        recycle(&self.candidate.path).map_err(io::Error::other)
    }
}

#[cfg(windows)]
fn pin_parents(path: &Path) -> io::Result<Vec<fs::File>> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::*;
    let mut parents = Vec::new();
    let chain: Vec<_> = path.ancestors().skip(1).collect();
    for directory in chain.into_iter().rev() {
        // Hold parents from the root down without delete sharing during review.
        let file = fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(directory)?;
        let meta = file.metadata()?;
        if !meta.is_dir() || entries::linked(&meta) {
            return Err(io::Error::other("Cache parent was replaced or redirected"));
        }
        parents.push(file);
    }
    Ok(parents)
}

#[cfg(windows)]
fn recycle(path: &Path) -> windows::core::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::{
        Win32::{System::Com::*, UI::Shell::*},
        core::PCWSTR,
    };
    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            unsafe { CoUninitialize() }
        }
    }
    let name: Vec<u16> = dunce::simplified(path)
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect();
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let _apartment = Apartment;
        let operation: IFileOperation =
            CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER)?;
        operation.SetOperationFlags(
            FOFX_RECYCLEONDELETE
                | FOFX_EARLYFAILURE
                | FOF_NOERRORUI
                | FOF_WANTNUKEWARNING
                | FOF_NO_CONNECTED_ELEMENTS,
        )?;
        let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(name.as_ptr()), None)?;
        operation.DeleteItem(&item, None)?;
        operation.PerformOperations()?;
        if operation.GetAnyOperationsAborted()?.as_bool() || path.try_exists().unwrap_or(true) {
            return Err(windows::core::Error::new(
                windows::core::HRESULT(0x80004004u32 as i32),
                "Shell operation did not complete",
            ));
        }
    }
    Ok(())
}
