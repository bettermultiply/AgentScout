use super::sys_mount;
use super::*;
use serde::{Deserialize, Serialize};
use std::io::{self, Write};

#[derive(Serialize, Deserialize)]
pub(super) struct ProbeTarget {
    pub(super) lower: PathBuf,
    pub(super) upper: PathBuf,
    pub(super) work: PathBuf,
    pub(super) target: PathBuf,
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
    let Ok(request) = serde_json::to_vec(&targets) else {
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

pub fn run() -> io::Result<()> {
    let targets = serde_json::from_reader(io::stdin().lock())?;
    sys_mount::enter_mount_ns()?;
    run_probe_batch(targets)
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
