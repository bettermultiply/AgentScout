use super::sys_mount;
use super::*;
use serde::{Deserialize, Serialize};
use std::io::{self, Write};

#[derive(Serialize, Deserialize)]
enum Request {
    Mount(Overlay),
    ProbeBatch(Vec<ProbeTarget>),
}

#[derive(Serialize, Deserialize)]
struct Overlay {
    lowers: Vec<PathBuf>,
    writable: Option<(PathBuf, PathBuf)>,
    target: PathBuf,
    publication: Option<Publication>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct ProbeTarget {
    pub(super) lower: PathBuf,
    pub(super) upper: PathBuf,
    pub(super) work: PathBuf,
    pub(super) target: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct Publication {
    package: PathBuf,
    selection: BTreeMap<String, bool>,
}

pub(super) fn probe(lower: &Path, upper: &Path, work: &Path, target: &Path) -> bool {
    probe_batch(vec![ProbeTarget {
        lower: lower.into(),
        upper: upper.into(),
        work: work.into(),
        target: target.into(),
    }])
    .into_iter()
    .next()
    .unwrap_or(false)
}

pub(super) fn probe_batch(targets: Vec<ProbeTarget>) -> Vec<bool> {
    if targets.is_empty() {
        return Vec::new();
    }
    let count = targets.len();
    let Ok(request) = serde_json::to_vec(&Request::ProbeBatch(targets)) else {
        return vec![false; count];
    };
    let Ok(executable) = process::holder_executable() else {
        return vec![false; count];
    };
    let Ok(mut child) = Command::new(executable)
        .arg("--overlay")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return vec![false; count];
    };
    if child
        .stdin
        .take()
        .is_none_or(|mut stdin| stdin.write_all(&request).is_err())
    {
        let _ = child.wait();
        return vec![false; count];
    }
    let Ok(output) = child.wait_with_output() else {
        return vec![false; count];
    };
    if !output.status.success() {
        return vec![false; count];
    }
    serde_json::from_slice::<Vec<bool>>(&output.stdout)
        .ok()
        .filter(|results| results.len() == count)
        .unwrap_or_else(|| vec![false; count])
}

pub(super) fn export(
    lowers: Vec<PathBuf>,
    target: PathBuf,
    package: PathBuf,
    selection: BTreeMap<String, bool>,
) -> Result<(), BackendError> {
    let request = serde_json::to_vec(&Request::Mount(Overlay {
        lowers,
        writable: None,
        target,
        publication: Some(Publication { package, selection }),
    }))
    .map_err(error)?;
    let mut child = Command::new(process::holder_executable()?)
        .arg("--overlay")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(error)?;
    let sent = child.stdin.take().unwrap().write_all(&request);
    let output = child.wait_with_output().map_err(error)?;
    if !output.status.success() {
        return Err(BackendError::new(format!(
            "native overlay mount: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    sent.map_err(error)
}

/// Runs in the single-threaded mount helper. The adapter's mounts and credentials stay intact.
pub fn run() -> io::Result<()> {
    let request: Request = serde_json::from_reader(io::stdin().lock())?;
    sys_mount::enter_user_mount_ns()?;
    match request {
        Request::Mount(plan) => run_mount(plan),
        Request::ProbeBatch(targets) => run_probe_batch(targets),
    }
}

fn run_mount(plan: Overlay) -> io::Result<()> {
    let lowers: Vec<_> = plan
        .lowers
        .iter()
        .rev()
        .map(|path| sys_mount::open_dir_fd(path))
        .collect::<io::Result<_>>()?;
    let writable = plan
        .writable
        .as_ref()
        .map(|(upper, work)| Ok::<_, io::Error>((sys_mount::open_dir_fd(upper)?, sys_mount::open_dir_fd(work)?)))
        .transpose()?;
    let writable_refs = writable.as_ref().map(|(u, w)| (u, w));
    sys_mount::mount_overlay_fds(&lowers, writable_refs, &plan.target)?;
    if let Some(publication) = plan.publication {
        materialize::export(&plan.target, &publication.package, publication.selection)
            .map_err(|failure| io::Error::other(failure.to_string()))?;
    }
    Ok(())
}

fn run_probe_batch(targets: Vec<ProbeTarget>) -> io::Result<()> {
    let mut results = Vec::with_capacity(targets.len());
    for probe in targets {
        let ok = (|| -> io::Result<()> {
            let lower = sys_mount::open_dir_fd(&probe.lower)?;
            let upper = sys_mount::open_dir_fd(&probe.upper)?;
            let work = sys_mount::open_dir_fd(&probe.work)?;
            sys_mount::mount_overlay_fds(&[lower], Some((&upper, &work)), &probe.target)?;
            let _ = sys_mount::umount_detach(&probe.target);
            Ok(())
        })()
        .is_ok();
        results.push(ok);
    }
    serde_json::to_writer(io::stdout().lock(), &results)?;
    Ok(())
}
