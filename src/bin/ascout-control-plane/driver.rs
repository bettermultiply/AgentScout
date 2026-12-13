use super::config;
use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
};

pub struct DriverManifest {
    pub id: &'static str,
    pub entry: &'static str,
    pub default_policy: Option<&'static str>,
    use_config_model_defaults: bool,
    prepare: fn(&DriverContext) -> Result<(Vec<String>, BTreeMap<String, String>), Box<dyn std::error::Error>>,
}

#[derive(Clone, Default)]
pub struct DriverContext {
    pub positional_arg: Option<String>,
    pub pi_root: Option<PathBuf>,
    pub models_config: Option<PathBuf>,
}

impl DriverContext {
    pub fn from_config(config: &config::Config, positional_arg: Option<String>) -> Self {
        Self {
            positional_arg,
            pi_root: config.pi_root.clone(),
            models_config: config.models.clone(),
        }
    }
}

#[derive(Clone)]
pub struct ResolvedDriver {
    pub id: &'static str,
    pub entry: PathBuf,
    pub node_args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub use_config_model_defaults: bool,
}

const DRIVERS: &[DriverManifest] = &[
    DriverManifest {
        id: "pi",
        entry: "instrumentation/pi/main.ts",
        default_policy: None,
        use_config_model_defaults: true,
        prepare: prepare_pi,
    },
    DriverManifest {
        id: "dsh",
        entry: "instrumentation/dsh/main.ts",
        default_policy: Some("serial-baseline"),
        use_config_model_defaults: false,
        prepare: prepare_dsh,
    },
];

pub fn lookup(id: &str) -> Result<&'static DriverManifest, Box<dyn std::error::Error>> {
    DRIVERS.iter().find(|d| d.id == id).ok_or_else(|| {
        let names = DRIVERS.iter().map(|d| d.id).collect::<Vec<_>>().join(", ");
        format!("Unknown Agent driver {id:?}. Available drivers: {names}").into()
    })
}

impl DriverManifest {
    pub fn resolve(
        &self,
        context: &DriverContext,
    ) -> Result<ResolvedDriver, Box<dyn std::error::Error>> {
        let entry = resolve_entry(self.entry)?;
        let (node_args, env) = (self.prepare)(context)?;
        Ok(ResolvedDriver {
            id: self.id,
            entry,
            node_args,
            env,
            use_config_model_defaults: self.use_config_model_defaults,
        })
    }
}

fn resolve_entry(entry: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let path = env::var_os("HOME")
        .map(|home| PathBuf::from(home).join(".local/share/ascout").join(entry))
        .filter(|path| path.is_file())
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join(entry));
    if !path.is_file() {
        return Err(format!("Agent entry point not found at {}", path.display()).into());
    }
    Ok(path)
}

fn prepare_pi(
    context: &DriverContext,
) -> Result<(Vec<String>, BTreeMap<String, String>), Box<dyn std::error::Error>> {
    let pi_root = resolve_pi_root(context)?;
    let node_args = vec![format!(
        "--import={}",
        pi_root
            .join("packages/coding-agent/src/experimental/source-resolver.ts")
            .display()
    )];
    let mut env = BTreeMap::from([("ASCOUT_PI_ROOT".into(), pi_root.display().to_string())]);
    if let Some(directory) = resolve_pi_agent_dir(context)? {
        let directory = directory.to_str().ok_or("Pi agent directory must be UTF-8")?;
        env.insert("PI_CODING_AGENT_DIR".into(), directory.into());
    }
    Ok((node_args, env))
}

fn prepare_dsh(
    context: &DriverContext,
) -> Result<(Vec<String>, BTreeMap<String, String>), Box<dyn std::error::Error>> {
    if context.positional_arg.is_some() {
        return Err("Positional root argument is not accepted by the dsh driver".into());
    }
    Ok((Vec::new(), BTreeMap::new()))
}

fn resolve_pi_root(context: &DriverContext) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let candidate = context
        .positional_arg
        .as_deref()
        .map(PathBuf::from)
        .or_else(|| env::var_os("ASCOUT_PI_ROOT").map(PathBuf::from))
        .or_else(|| context.pi_root.clone())
        .or_else(|| {
            let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../pi");
            path.is_dir().then_some(path)
        })
        .ok_or(
            "Pi root was not found. Set ASCOUT_PI_ROOT, configure pi_root, or run make install",
        )?;
    fs::canonicalize(&candidate)
        .map_err(|e| format!("Pi root {} cannot be opened: {e}", candidate.display()).into())
}

fn resolve_pi_agent_dir(
    context: &DriverContext,
) -> Result<Option<PathBuf>, Box<dyn std::error::Error>> {
    if let Some(value) = env::var_os("PI_CODING_AGENT_DIR").filter(|v| !v.is_empty()) {
        let path = PathBuf::from(value);
        if path.is_absolute()
            || path.starts_with("~")
            || path.as_os_str().as_encoded_bytes().starts_with(b"file://")
        {
            return Ok(Some(path));
        }
        return Ok(Some(env::current_dir()?.join(path)));
    }
    let Some(path) = &context.models_config else {
        return Ok(None);
    };
    if path.file_name().and_then(|name| name.to_str()) != Some("models.json") {
        return Err("AScout config `models` must point to Pi's main models.json. Use --models for an additional provider file.".into());
    }
    if !path.is_file() {
        return Err(format!("Pi models file {} cannot be opened", path.display()).into());
    }
    let directory = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    Ok(Some(fs::canonicalize(directory)?))
}
