use super::{DEFAULT_RUNTIME_SOCKET, config, driver};
use std::{
    env,
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::{Path, PathBuf},
};

fn is_executable(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable(candidate))
}

fn find_sibling_binary(name: &str) -> Option<PathBuf> {
    let candidate = env::current_exe().ok()?.with_file_name(name);
    is_executable(&candidate).then_some(candidate)
}

fn find_privileged_binary(name: &str) -> Option<PathBuf> {
    let system_path = PathBuf::from("/usr/local/bin").join(name);
    find_sibling_binary(name)
        .or_else(|| is_executable(&system_path).then_some(system_path))
        .or_else(|| find_in_path(name))
}

pub(super) fn runtime_start_command() -> String {
    if [
        "/etc/systemd/system/ascout-runtime.service",
        "/usr/lib/systemd/system/ascout-runtime.service",
    ]
    .iter()
    .any(|path| Path::new(path).exists())
    {
        return "sudo systemctl start ascout-runtime".into();
    }

    let name = "ascout-runtime-adapter";
    let adapter = find_sibling_binary(name)
        .or_else(|| find_in_path(name).and_then(|path| std::path::absolute(path).ok()))
        .map(|path| format!("'{}'", path.to_string_lossy().replace('\'', "'\\''")))
        .unwrap_or_else(|| format!(r#""$HOME/.local/bin/{name}""#));
    format!(
        r#"sudo install -d -m 0755 /run/ascout /var/lib/ascout && sudo {adapter} --listen unix://{DEFAULT_RUNTIME_SOCKET} --state-dir /var/lib/ascout/fs-state --caller "$(id -u):$(id -g)""#
    )
}

pub fn run(config: &config::Config) -> Result<(), Box<dyn std::error::Error>> {
    let mut failures = 0usize;

    let mut check = |ok: bool, warn_only: bool, label: &str, detail: &str| {
        if ok {
            println!("[OK]   {label}: {detail}");
        } else if warn_only {
            println!("[WARN] {label}: {detail}");
        } else {
            failures += 1;
            println!("[FAIL] {label}: {detail}");
        }
    };

    // 1. User CLI in PATH
    match find_in_path("ascout") {
        Some(path) => check(true, false, "CLI", &path.display().to_string()),
        None => check(
            false,
            true,
            "CLI",
            "ascout not found in PATH; add ~/.local/bin to your shell PATH",
        ),
    }

    // 2. Runtime binaries
    for bin in ["ascout-runtime-adapter", "ascout-fs-holder"] {
        match find_privileged_binary(bin) {
            Some(path) => check(true, false, bin, &path.display().to_string()),
            None => check(
                false,
                false,
                bin,
                "not found next to ascout, in /usr/local/bin, or in PATH; reinstall AScout",
            ),
        }
    }

    // 3. System tools (node, python3, btrfs, unshare)
    for (bin, pkg_hint) in [
        ("node", "Install Node.js 22+"),
        ("python3", "Install Python 3"),
        ("btrfs", "Install btrfs-progs"),
        ("unshare", "Install util-linux"),
    ] {
        match find_in_path(bin) {
            Some(path) => check(true, false, bin, &path.display().to_string()),
            None => check(false, false, bin, pkg_hint),
        }
    }

    let bpf_lsm = std::fs::read_to_string("/sys/kernel/security/lsm")
        .is_ok_and(|lsms| lsms.trim().split(',').any(|lsm| lsm == "bpf"));
    check(
        bpf_lsm,
        true,
        "BPF LSM",
        if bpf_lsm {
            "enabled by the kernel"
        } else {
            "not enabled or could not be verified; without BPF LSM, real-time filesystem write interception is degraded, but basic isolation remains available"
        },
    );

    // 4. Runtime endpoint reachability
    let endpoint = env::var("ASCOUT_RUNTIME_ENDPOINT")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| config.runtime_endpoint.clone());
    match endpoint {
        Some(ref ep) => check(true, false, "Runtime endpoint", ep),
        None => {
            let sock = Path::new(DEFAULT_RUNTIME_SOCKET);
            if sock.exists() {
                match UnixStream::connect(sock) {
                    Ok(_) => check(
                        true,
                        false,
                        "Runtime service",
                        &format!("reachable at {DEFAULT_RUNTIME_SOCKET}"),
                    ),
                    Err(err) => check(
                        false,
                        false,
                        "Runtime service",
                        &format!(
                            "cannot connect to {DEFAULT_RUNTIME_SOCKET} ({err}); start it with: {}",
                            runtime_start_command()
                        ),
                    ),
                }
            } else {
                check(
                    false,
                    false,
                    "Runtime service",
                    &format!(
                        "{DEFAULT_RUNTIME_SOCKET} not found; start it with: {}",
                        runtime_start_command()
                    ),
                );
            }
        }
    }

    // 5. Policy directory
    match config.select_policy(None) {
        Ok(path) => check(true, false, "Default policy", &path.display().to_string()),
        Err(err) => check(false, false, "Default policy", &err.to_string()),
    }

    // 6. Isolated Pi runtime & state
    let driver_ctx = driver::DriverContext::from_config(config, None);
    match driver::resolve_pi_root(&driver_ctx) {
        Ok(path) => check(true, false, "Pi runtime", &path.display().to_string()),
        Err(err) => check(false, false, "Pi runtime", &err.to_string()),
    }
    if let Ok(state_dir) = driver::resolve_pi_state_dir() {
        check(
            true,
            false,
            "Pi state (isolated)",
            &state_dir.display().to_string(),
        );
    }

    // 7. Read-only Pi auth & models
    match driver::resolve_pi_auth_dir(&driver_ctx) {
        Ok(Some(auth_dir)) => {
            let auth_file = auth_dir.join("auth.json");
            let has_env_key = ["OPENAI_API_KEY", "ANTHROPIC_API_KEY", "GEMINI_API_KEY"]
                .iter()
                .any(|k| env::var_os(k).is_some_and(|v| !v.is_empty()));
            if auth_file.is_file() {
                check(
                    true,
                    false,
                    "Pi auth (read-only)",
                    &auth_file.display().to_string(),
                );
            } else if has_env_key {
                check(
                    true,
                    false,
                    "Pi auth (read-only)",
                    "using provider API key from environment",
                );
            } else {
                check(
                    false,
                    true,
                    "Pi auth (read-only)",
                    &format!(
                        "{} not found and no provider API key env var set; configure Pi auth or export OPENAI_API_KEY / ANTHROPIC_API_KEY",
                        auth_file.display()
                    ),
                );
            }
        }
        Ok(None) => check(false, true, "Pi auth (read-only)", "HOME is not set"),
        Err(err) => check(false, false, "Pi auth (read-only)", &err.to_string()),
    }

    if failures > 0 {
        Err(format!("doctor found {failures} issue(s)").into())
    } else {
        Ok(())
    }
}
