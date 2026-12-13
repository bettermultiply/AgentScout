use std::{env, fs, path::Path, process::Command};

fn embed(dir: &Path, sources: &mut Vec<String>) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if entry.file_type().unwrap().is_dir() {
            embed(&path, sources);
        } else if path.extension().is_some_and(|ext| ext == "py") {
            let name = path.strip_prefix("policy_lib").unwrap().to_str().unwrap();
            let absolute = fs::canonicalize(&path).unwrap();
            sources.push(format!(
                "({name:?}.into(), include_str!({absolute:?}).into()),"
            ));
        }
    }
}

fn main() {
    let dir = Path::new("policy_lib/ascout_policy");
    println!("cargo:rerun-if-changed={}", dir.display());
    let mut sources = Vec::new();
    embed(dir, &mut sources);
    sources.sort();
    let out = env::var_os("OUT_DIR").unwrap();
    let out = Path::new(&out);
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        println!("cargo:rustc-link-lib=bpf");
        let multiarch = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
            Ok("x86_64") => Some("/usr/include/x86_64-linux-gnu"),
            Ok("aarch64") => Some("/usr/include/aarch64-linux-gnu"),
            _ => None,
        }
        .filter(|dir| Path::new(dir).is_dir());
        for source in [
            "src/runtime/backends/filesystem/intercept/bpf/fs_lsm.bpf.c",
            "src/runtime/backends/network/bpf/net_redirect.bpf.c",
        ] {
            println!("cargo:rerun-if-changed={source}");
            let name = Path::new(source).file_name().unwrap().to_string_lossy();
            let object = name.strip_suffix(".c").unwrap();
            let mut cmd = Command::new("/usr/bin/clang");
            if let Some(dir) = multiarch {
                cmd.arg(format!("-I{dir}"));
            }
            let status = cmd
                .args(["-O2", "-g", "-target", "bpf", "-mcpu=v3", "-c", source, "-o"])
                .arg(out.join(format!("{object}.o")))
                .status()
                .expect("run clang for Runtime BPF programs");
            assert!(status.success(), "compile {source}");
        }
    }
    fs::write(
        out.join("policy_sources.rs"),
        format!("BTreeMap::from([{}])", sources.join("\n")),
    )
    .unwrap();
}
