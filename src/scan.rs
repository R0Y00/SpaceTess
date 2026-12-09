use crate::entries;
use serde::Serialize;
use std::{
    cmp::Reverse,
    collections::BinaryHeap,
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    sync::{Mutex, mpsc},
    thread,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Usage {
    pub logical_bytes: u64,
    pub allocated_bytes: Option<u64>,
    #[serde(skip)]
    pub(crate) latest_observed_write_ns: u64,
    pub files: u64,
    pub skipped: u64,
    pub errors: u64,
}

impl Usage {
    pub(crate) fn merge(&mut self, other: Self) {
        self.logical_bytes = self.logical_bytes.saturating_add(other.logical_bytes);
        self.latest_observed_write_ns = self
            .latest_observed_write_ns
            .max(other.latest_observed_write_ns);
        if let Some(bytes) = other.allocated_bytes {
            self.allocated_bytes = Some(
                self.allocated_bytes
                    .unwrap_or_default()
                    .saturating_add(bytes),
            );
        }
        self.files += other.files;
        self.skipped += other.skipped;
        self.errors += other.errors;
    }
}

#[derive(Debug)]
pub struct Directory {
    pub parent: Option<usize>,
    pub name: OsString,
    pub usage: Usage,
}

#[derive(Debug, Serialize)]
pub struct FileSize {
    #[serde(serialize_with = "crate::display_path")]
    pub path: PathBuf,
    pub logical_bytes: u64,
}

pub struct Index {
    pub root: PathBuf,
    pub workers: usize,
    pub backend: &'static str,
    pub directories: Vec<Directory>,
    pub largest_files: Vec<FileSize>,
    pub warnings: Vec<String>,
}

impl Index {
    pub(crate) fn new(root: PathBuf, backend: &'static str) -> Self {
        Self {
            root,
            workers: 1,
            backend,
            directories: vec![Directory {
                parent: None,
                name: OsString::new(),
                usage: Usage::default(),
            }],
            largest_files: Vec::new(),
            warnings: Vec::new(),
        }
    }

    pub fn path(&self, mut id: usize) -> PathBuf {
        let mut names = Vec::new();
        while let Some(parent) = self.directories[id].parent {
            names.push(&self.directories[id].name);
            id = parent;
        }
        self.root.join(names.into_iter().rev().collect::<PathBuf>())
    }

    pub(crate) fn roll_up(&mut self) {
        for id in (1..self.directories.len()).rev() {
            let node = &self.directories[id];
            let (parent, usage) = (node.parent.unwrap(), node.usage);
            self.directories[parent].usage.merge(usage);
        }
    }
}

pub(crate) type Top = BinaryHeap<Reverse<(u64, PathBuf)>>;
pub(crate) fn keep(top: &mut Top, size: u64, path: impl FnOnce() -> PathBuf) {
    const LIMIT: usize = 32;
    if top.len() == LIMIT && size < top.peek().unwrap().0.0 {
        return;
    }
    top.push(Reverse((size, path())));
    if top.len() > LIMIT {
        top.pop();
    }
}

pub(crate) fn finish_top(top: Top) -> Vec<FileSize> {
    top.into_sorted_vec()
        .into_iter()
        .map(|Reverse((logical_bytes, path))| FileSize {
            path,
            logical_bytes,
        })
        .collect()
}

pub fn checked_root(path: &Path) -> io::Result<PathBuf> {
    let meta = fs::symlink_metadata(path)?;
    if entries::linked(&meta) || !meta.is_dir() {
        return Err(io::Error::other(
            "Select an ordinary directory or a local volume root",
        ));
    }
    fs::canonicalize(path)
}

struct Listing {
    children: Vec<OsString>,
    usage: Usage,
    error: Option<io::Error>,
}

fn list(path: &Path, top: &mut Top) -> Listing {
    let mut listing = Listing {
        children: Vec::new(),
        usage: Usage::default(),
        error: None,
    };
    let result = fs::symlink_metadata(path).and_then(|meta| {
        if entries::linked(&meta) || !meta.is_dir() {
            return Err(io::Error::other("Directory replaced or redirected"));
        }
        entries::visit(path, |e| {
            listing.usage.latest_observed_write_ns =
                listing.usage.latest_observed_write_ns.max(e.modified_ns);
            if e.skip {
                listing.usage.skipped += 1;
            } else if e.directory {
                listing.children.push(e.name);
            } else {
                listing.usage.files += 1;
                listing.usage.logical_bytes = listing.usage.logical_bytes.saturating_add(e.bytes);
                keep(top, e.bytes, || path.join(e.name));
            }
            true
        })
    });
    if let Err(e) = result {
        listing.usage.errors += 1;
        listing.error = Some(e);
    }
    listing
}

pub fn walk(root: &Path, workers: usize) -> io::Result<Index> {
    if !(1..=64).contains(&workers) {
        return Err(io::Error::other("Use 1 to 64 workers"));
    }
    let root = checked_root(root)?;
    let mut index = Index::new(root.clone(), "directory");
    index.workers = workers;
    let (jobs, receiver) = mpsc::channel::<(usize, PathBuf)>();
    let receiver = Mutex::new(receiver);
    let (done, results) = mpsc::sync_channel(workers * 2);
    thread::scope(|scope| -> io::Result<()> {
        let mut threads = Vec::new();
        for _ in 0..workers {
            let (receiver, done) = (&receiver, done.clone());
            threads.push(scope.spawn(move || {
                let mut top = Top::new();
                loop {
                    let job = receiver.lock().unwrap().recv();
                    let Ok((id, path)) = job else { break };
                    let listing = list(&path, &mut top);
                    if done.send((id, path, listing)).is_err() {
                        break;
                    }
                }
                top
            }));
        }
        drop(done);
        jobs.send((0, root)).unwrap();
        let mut pending = 1;
        while pending > 0 {
            let (id, path, listing) = results.recv().expect("scan workers exited");
            pending -= 1;
            index.directories[id].usage = listing.usage;
            if let Some(error) = listing.error
                && index.warnings.len() < 16
            {
                index.warnings.push(format!("{}: {error}", path.display()));
            }
            for name in listing.children {
                let child = index.directories.len();
                jobs.send((child, path.join(&name))).unwrap();
                index.directories.push(Directory {
                    name,
                    parent: Some(id),
                    usage: Usage::default(),
                });
                pending += 1;
            }
        }
        drop(jobs);
        let mut top = Top::new();
        for handle in threads {
            for Reverse((size, path)) in handle.join().expect("scan worker panicked") {
                keep(&mut top, size, || path);
            }
        }
        index.largest_files = finish_top(top);
        Ok(())
    })?;
    if index.directories[0].usage.errors != 0
        && index.directories.len() == 1
        && index.directories[0].usage.files == 0
    {
        return Err(io::Error::other(index.warnings.join("; ")));
    }
    index.roll_up();
    Ok(index)
}
