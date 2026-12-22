//! Temporary benchmark. Usage: sudo BIN CASE CACHE FIXTURE SCRATCH
//! CASE: new|incremental|small; CACHE: cold|hot. SCRATCH must be a new empty ext4 directory.
//! `cold` evicts page, inode and dentry caches VM-wide. Run on a benchmark VM.
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use ascout::protocol::contract::{AgentLaunch, MaterializationResolution};
use ascout::runtime::backend::{Backend, BackendContext};
use ascout::runtime::backends::filesystem::{FilesystemBackend, FilesystemConfig};
use ascout::runtime::launch_plan::MountEntry;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn run(command: &mut Command) -> Result<()> {
    if !command.status()?.success() {
        return Err(format!("command failed: {command:?}").into());
    }
    Ok(())
}

fn cp(source: &Path, destination: &Path) -> Result<()> {
    run(Command::new("cp")
        .args(["-a", "--"])
        .arg(source.join("."))
        .arg(destination))
}

fn files(path: &Path) -> Result<Vec<PathBuf>> {
    let mut result = Vec::new();
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        if ty.is_dir() {
            result.extend(files(&entry.path())?);
        } else if ty.is_file() {
            result.push(entry.path());
        }
    }
    result.sort_unstable();
    Ok(result)
}

fn sync_destination(label: &str, destination: &Path) -> Result<()> {
    let fd = fs::File::open(destination)?;
    let start = Instant::now();
    if unsafe { libc::syncfs(fd.as_raw_fd()) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    eprintln!(
        "perf {label}_syncfs_ms={:.3}",
        start.elapsed().as_secs_f64() * 1000.0
    );
    Ok(())
}

fn cache(cold: bool, source: &Path, destination: &Path) -> Result<()> {
    run(&mut Command::new("sync"))?;
    if cold {
        fs::write("/proc/sys/vm/drop_caches", b"3\n")?;
    } else {
        for tree in [destination, source] {
            for path in files(tree)? {
                io::copy(&mut fs::File::open(path)?, &mut io::sink())?;
            }
        }
    }
    Ok(())
}

fn materialize(case: &str, cold: bool, fixture: &Path, scratch: &Path) -> Result<()> {
    // Keep all writeback paths inside a scratch bind mount, including its
    // ancestors. The bind is visible only to this process and its descendants.
    if unsafe { libc::unshare(libc::CLONE_NEWNS) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    run(Command::new("mount").args(["--make-rprivate", "/"]))?;
    let mountpoint = scratch.join("workspace");
    fs::create_dir(&mountpoint)?;
    run(Command::new("mount")
        .arg("--bind")
        .arg(&mountpoint)
        .arg(&mountpoint))?;
    let workspace = mountpoint.join("data");
    let cp_workspace = scratch.join("cp-destination");
    fs::create_dir(&workspace)?;
    fs::create_dir(&cp_workspace)?;
    let incremental = case == "incremental";
    if incremental {
        cp(fixture, &workspace)?;
        cp(fixture, &cp_workspace)?;
    }
    let backend = FilesystemBackend::new(FilesystemConfig::new(scratch.join("state")))?;
    let context = BackendContext::new("materialize-bench");
    backend.establish(&context)?;
    let launch = AgentLaunch {
        command: "/bin/true".into(),
        args: Vec::new(),
        cwd: workspace.clone(),
        log: scratch.join("bench.log"),
        instance_id: None,
        uid: Some(std::env::var("SUDO_UID")?.parse()?),
        gid: Some(std::env::var("SUDO_GID")?.parse()?),
        env: BTreeMap::new(),
    };
    let fragment = backend.launch_fragment(&context, &launch)?;
    let upper = fragment
        .mounts
        .into_iter()
        .filter_map(|item| match item {
            MountEntry::Overlay { target, upper, .. } if workspace.starts_with(&target) => {
                Some((target, upper))
            }
            _ => None,
        })
        .max_by_key(|(target, _)| target.components().count())
        .ok_or("no workspace overlay")?;
    if upper.0 != mountpoint {
        return Err("benchmark workspace was not assigned the isolated bind mount".into());
    }
    let delta = upper.1.join(workspace.strip_prefix(upper.0)?);
    fs::create_dir_all(&delta)?;
    if incremental {
        // Select one fifth of regular files; force host ctime after t0 to exercise
        // the comparison branch. Half retain bytes; half differ only at the end.
        for (index, host) in files(&workspace)?.into_iter().step_by(5).enumerate() {
            let staged = delta.join(host.strip_prefix(&workspace)?);
            fs::create_dir_all(staged.parent().unwrap())?;
            fs::copy(&host, &staged)?;
            fs::set_permissions(&host, fs::metadata(&host)?.permissions())?;
            if index % 2 == 0 {
                let mut file = fs::OpenOptions::new().append(true).open(&staged)?;
                let len = file.metadata()?.len();
                if len == 0 {
                    file.write_all(b"x")?;
                } else {
                    drop(file);
                    let mut file = fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open(&staged)?;
                    use std::io::Read;
                    file.seek(SeekFrom::End(-1))?;
                    let mut byte = [0];
                    file.read_exact(&mut byte)?;
                    file.seek(SeekFrom::End(-1))?;
                    file.write_all(&[byte[0] ^ 1])?;
                }
            }
        }
    } else {
        cp(fixture, &delta)?;
    }
    let staged = files(&delta)?;
    let bytes: u64 = staged
        .iter()
        .map(fs::metadata)
        .collect::<std::io::Result<Vec<_>>>()?
        .iter()
        .map(fs::Metadata::len)
        .sum();
    eprintln!(
        "perf case={case} cache={} staged_regular={} staged_bytes={bytes}",
        if cold { "cold" } else { "hot" },
        staged.len()
    );
    cache(cold, &delta, &cp_workspace)?;
    let cp_start = Instant::now();
    cp(&delta, &cp_workspace)?;
    eprintln!(
        "perf cp_wall_ms={:.3}",
        cp_start.elapsed().as_secs_f64() * 1000.0
    );
    sync_destination("cp", &cp_workspace)?;
    cache(cold, &delta, &workspace)?;
    let start = Instant::now();
    let result = backend.materialize(&context, MaterializationResolution::Overwrite)?;
    eprintln!(
        "perf end_to_end_ms={:.3}",
        start.elapsed().as_secs_f64() * 1000.0
    );
    if !result.confirmation.published || !result.materialization_conflicts.is_empty() {
        return Err(format!(
            "materialization did not publish: {:?}",
            result.materialization_conflicts
        )
        .into());
    }
    sync_destination("materialize", &workspace)?;
    backend.terminate(&context)?;
    backend.cleanup(&context)?;
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let [case, temperature, fixture, scratch] = args.as_slice() else {
        return Err("usage: fs_materialize_bench CASE cold|hot FIXTURE EMPTY_SCRATCH".into());
    };
    if !matches!(case.as_str(), "new" | "incremental" | "small")
        || !matches!(temperature.as_str(), "cold" | "hot")
    {
        return Err("invalid case or cache".into());
    }
    let fixture = fs::canonicalize(fixture)?;
    let scratch = fs::canonicalize(scratch)?;
    if scratch.starts_with(&fixture)
        || fixture.starts_with(&scratch)
        || fs::read_dir(&scratch)?.next().is_some()
    {
        return Err("fixture and scratch must be separate; scratch must be empty".into());
    }
    materialize(case, temperature == "cold", &fixture, &scratch)
}
