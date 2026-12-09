use clap::{Args, Parser, Subcommand, ValueEnum};
use serde::Serialize;
use spacetess::{clean, scan};
use std::{
    io::{self, Write},
    path::PathBuf,
    time::{Duration, Instant},
};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    /// Index space usage and list the largest files and immediate directories.
    Scan(Source),
    /// Rank evidence-verified cache directories by logical size.
    Plan {
        #[command(flatten)]
        source: Source,
        #[arg(long, default_value_t = 7)]
        min_days: u32,
        #[arg(long, default_value_t = 0)]
        min_mib: u64,
        /// Stop once selected logical bytes meet this target.
        #[arg(long)]
        goal_mib: Option<u64>,
    },
    /// Inspect one cache. On Windows, --apply requests recycling after confirmation.
    Clean {
        path: PathBuf,
        #[arg(long)]
        apply: bool,
    },
}
#[derive(ValueEnum, Clone, Copy)]
enum Backend {
    Auto,
    Volume,
    Mft,
    Directory,
}
#[derive(Args)]
struct Source {
    path: PathBuf,
    /// Store and refresh a persistent index for a local NTFS volume.
    #[arg(long, value_name = "DIRECTORY", conflicts_with = "backend")]
    index: Option<PathBuf>,
    #[arg(long, value_enum, default_value = "auto")]
    backend: Backend,
    /// Enumeration workers (1-64). Use one with volume enumeration for a sequential scan.
    #[arg(long)]
    workers: Option<usize>,
}

impl Source {
    fn index(&self) -> io::Result<scan::Index> {
        let root = scan::checked_root(&self.path)?;
        if let Some(dir) = &self.index {
            #[cfg(windows)]
            return spacetess::volume::scan_with_snapshot(&root, dir, self.workers);
            #[cfg(not(windows))]
            return Err(io::Error::other(format!(
                "An NTFS index requires Windows ({})",
                dir.display()
            )));
        }
        if matches!(self.backend, Backend::Mft) {
            #[cfg(windows)]
            return spacetess::volume::scan_mft(&root, self.workers);
            #[cfg(not(windows))]
            return Err(io::Error::other("Direct MFT scanning requires Windows"));
        }
        let volume = match self.backend {
            Backend::Auto => {
                #[cfg(windows)]
                {
                    spacetess::volume::supports_root(&root)?
                }
                #[cfg(not(windows))]
                {
                    false
                }
            }
            Backend::Volume => true,
            Backend::Mft | Backend::Directory => false,
        };
        if volume {
            #[cfg(windows)]
            {
                match self.backend {
                    Backend::Volume => spacetess::volume::scan_layout(&root, self.workers),
                    _ => spacetess::volume::scan_auto(&root, self.workers),
                }
            }
            #[cfg(not(windows))]
            {
                Err(io::Error::other(
                    "Volume scanning requires Windows and local NTFS",
                ))
            }
        } else {
            let workers = self.workers.unwrap_or_else(|| {
                std::thread::available_parallelism()
                    .map_or(1, usize::from)
                    .min(8)
            });
            scan::walk(&root, workers)
        }
    }
}

#[derive(Serialize)]
struct Folder {
    #[serde(serialize_with = "spacetess::display_path")]
    path: PathBuf,
    #[serde(flatten)]
    usage: scan::Usage,
}

fn json(data: &impl Serialize) -> io::Result<()> {
    let mut out = io::BufWriter::new(io::stdout().lock());
    serde_json::to_writer_pretty(&mut out, data)?;
    writeln!(out)?;
    out.flush()
}
fn run() -> io::Result<()> {
    match Cli::parse().command {
        Command::Scan(source) => {
            let start = Instant::now();
            let index = source.index()?;
            let elapsed = start.elapsed();
            let mut children: Vec<_> = index
                .directories
                .iter()
                .enumerate()
                .filter(|(_, n)| n.parent == Some(0))
                .collect();
            children.sort_by(|(_, a), (_, b)| {
                b.usage
                    .logical_bytes
                    .cmp(&a.usage.logical_bytes)
                    .then(a.name.cmp(&b.name))
            });
            let folders: Vec<_> = children
                .into_iter()
                .take(32)
                .map(|(id, n)| Folder {
                    path: index.path(id),
                    usage: n.usage,
                })
                .collect();
            json(
                &serde_json::json!({"backend":index.backend,"root":index.root.to_string_lossy(),"elapsed_ms":elapsed.as_secs_f64()*1000.0,
                "workers":index.workers,"directories":index.directories.len(),"usage":index.directories[0].usage,"largest_directories":folders,
                "largest_files":index.largest_files,"warnings":index.warnings}),
            )
        }
        Command::Plan {
            source,
            min_days,
            min_mib,
            goal_mib,
        } => {
            let index = source.index()?;
            let plan = clean::plan(
                &index,
                Duration::from_secs(u64::from(min_days) * 86400),
                min_mib.saturating_mul(1048576),
                goal_mib.map(|n| n.saturating_mul(1048576)),
            );
            json(
                &serde_json::json!({"backend":index.backend,"plan":plan,"scan_usage":index.directories[0].usage,"warnings":index.warnings}),
            )
        }
        Command::Clean { path, apply } => {
            let review = clean::Review::open(&path)?;
            json(review.preview())?;
            if apply {
                #[cfg(windows)]
                {
                    eprint!("Move this cache to the Recycle Bin? Type RECYCLE to continue: ");
                    io::stderr().flush()?;
                    let mut answer = String::new();
                    io::stdin().read_line(&mut answer)?;
                    if answer.trim_end() != "RECYCLE" {
                        return Err(io::Error::other("Operation cancelled"));
                    }
                    review.recycle()?;
                    eprintln!("Shell operation completed.");
                }
                #[cfg(not(windows))]
                return Err(io::Error::other("Recycling is available on Windows only"));
            }
            Ok(())
        }
    }
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("SpaceTess: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}
