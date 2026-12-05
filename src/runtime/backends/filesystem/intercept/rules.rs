use crate::protocol::contract::{DomainEffect, DomainEffectRules, EffectMode};
use serde::{Deserialize, Serialize};
use std::{io, path::Path};

pub const MAX_RULES_PER_DOM: usize = 32;
pub const MAX_MOUNTS: usize = 32;
pub const MAX_PATH: usize = 255;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathRule {
    pub mode: EffectMode,
    pub path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompiledPolicy {
    pub fs_read: Vec<PathRule>,
    pub fs_write: Vec<PathRule>,
    pub isolated_mnt_ids: Vec<u64>,
}

fn normalize_path(path: &str) -> Result<String, String> {
    if path.is_empty() {
        return Ok(String::new());
    }
    if path.contains('\0') {
        return Err("path prefix contains NUL".into());
    }
    if !path.starts_with('/') {
        return Err("path prefix must be absolute".into());
    }
    let mut out = Vec::new();
    for part in path.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            return Err("path prefix cannot contain ..".into());
        }
        out.push(part);
    }
    let normalized = if out.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", out.join("/"))
    };
    if normalized.len() > MAX_PATH {
        return Err("path prefix exceeds 255 bytes".into());
    }
    Ok(normalized)
}

fn compile_domain(domain: Option<&DomainEffect>) -> Result<Vec<PathRule>, String> {
    let Some(domain) = domain else {
        return Ok(Vec::new());
    };
    let rules = match domain {
        DomainEffect::Mode(mode) => vec![(mode, None)],
        DomainEffect::Conditional(rules) => {
            rules.iter().map(|r| (&r.mode, r.path.as_deref())).collect()
        }
    };
    if rules.len() > MAX_RULES_PER_DOM {
        return Err("too many filesystem rules".into());
    }
    rules
        .into_iter()
        .map(|(mode, path)| {
            Ok(PathRule {
                mode: if *mode == EffectMode::Simulate {
                    EffectMode::Block
                } else {
                    *mode
                },
                path: path.map(normalize_path).transpose()?,
            })
        })
        .collect()
}

impl CompiledPolicy {
    pub fn compile(
        rules: &DomainEffectRules,
        mounts: impl IntoIterator<Item = u64>,
    ) -> Result<Self, String> {
        let isolated_mnt_ids: Vec<_> = mounts.into_iter().collect();
        if isolated_mnt_ids.len() > MAX_MOUNTS {
            return Err("too many isolated mounts".into());
        }
        Ok(Self {
            fs_read: compile_domain(rules.fs_read.as_ref())?,
            fs_write: compile_domain(rules.fs_write.as_ref())?,
            isolated_mnt_ids,
        })
    }
    pub fn matches(prefix: Option<&str>, path: &Path) -> bool {
        prefix.is_none_or(|prefix| prefix.is_empty() || prefix == "/" || path.starts_with(prefix))
    }
    pub fn mode(&self, write: bool, path: &Path) -> EffectMode {
        let rules = if write { &self.fs_write } else { &self.fs_read };
        if path.as_os_str().len() > MAX_PATH
            && rules.iter().any(|rule| {
                rule.path
                    .as_deref()
                    .is_some_and(|prefix| !prefix.is_empty())
            })
        {
            return EffectMode::Deny;
        }
        rules
            .iter()
            .filter(|rule| Self::matches(rule.path.as_deref(), path))
            .map(|rule| rule.mode)
            .max()
            .unwrap_or(EffectMode::Allow)
    }
}

// Match the BPF rule layout so prefix words can be loaded at 8-byte alignment.
#[repr(C, align(8))]
#[derive(Clone, Copy)]
struct KernelRule {
    mode: u32,
    len: u32,
    prefix: [u8; MAX_PATH + 1],
    mask: [u8; MAX_PATH + 1],
}

#[repr(C)]
struct KernelDomain {
    count: u32,
    upper: u32,
    rules: [KernelRule; MAX_RULES_PER_DOM],
}

#[repr(C)]
pub(super) struct KernelPolicy {
    epoch: u64,
    mounts: [u64; MAX_MOUNTS],
    read: KernelDomain,
    write: KernelDomain,
}

impl KernelDomain {
    fn from_rules(rules: &[PathRule]) -> Self {
        let mut domain = Self {
            count: rules.len() as u32,
            upper: 0,
            rules: [KernelRule {
                mode: 0,
                len: 0,
                prefix: [0; MAX_PATH + 1],
                mask: [0; MAX_PATH + 1],
            }; MAX_RULES_PER_DOM],
        };
        for (entry, rule) in domain.rules.iter_mut().zip(rules) {
            let prefix = rule.path.as_deref().unwrap_or_default().as_bytes();
            entry.mode = match rule.mode {
                EffectMode::Allow => 0,
                EffectMode::Simulate | EffectMode::Block => 2,
                EffectMode::Deny => 3,
            };
            domain.upper = domain.upper.max(entry.mode);
            entry.len = prefix.len() as u32;
            entry.prefix[..prefix.len()].copy_from_slice(prefix);
            entry.mask[..prefix.len()].fill(u8::MAX);
        }
        domain
    }
}

impl CompiledPolicy {
    pub(super) fn kernel_policy(&self, epoch: u64) -> KernelPolicy {
        let mut mounts = [0; MAX_MOUNTS];
        mounts[..self.isolated_mnt_ids.len()].copy_from_slice(&self.isolated_mnt_ids);
        KernelPolicy {
            epoch,
            mounts,
            read: KernelDomain::from_rules(&self.fs_read),
            write: KernelDomain::from_rules(&self.fs_write),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernel_block_prefix_matches_only_at_component_boundary() {
        let domain = KernelDomain::from_rules(&[PathRule {
            mode: EffectMode::Block,
            path: Some("/app/effect.txt".into()),
        }]);
        let rule = &domain.rules[0];
        let len = rule.len as usize;
        assert_eq!(len, 15);
        assert_eq!(domain.upper, 2);
        assert_eq!(rule.prefix[..len], *b"/app/effect.txt");
        assert!(rule.prefix[len..].iter().all(|&byte| byte == 0));
        assert!(rule.mask[..len].iter().all(|&byte| byte == u8::MAX));
        assert!(rule.mask[len..].iter().all(|&byte| byte == 0));

        for (path, expected) in [
            ("/app/effect.txt", 2),
            ("/app/effect.txt/child", 2),
            ("/app/effect.txt.bak", 0),
            ("/app/effect.tx", 0),
        ] {
            // Mirror the BPF word operations, starting with a dirty path tail.
            let mut bytes = [0xa5; MAX_PATH + 1];
            bytes[..path.len()].copy_from_slice(path.as_bytes());
            let sign_mask = |value: u64| ((value as i64) >> 63) as u64;
            let is_zero = |value: u64| 1 & !sign_mask(value | value.wrapping_neg());
            let mut diff = 0;
            for offset in (0..bytes.len()).step_by(8) {
                let remaining = (path.len() as u64).wrapping_sub(offset as u64);
                let full = sign_mask(7_u64.wrapping_sub(remaining));
                let present = sign_mask(remaining.wrapping_neg());
                let mask = ((full | ((1_u64 << ((remaining & 7) * 8)) - 1)) & present)
                    .to_le();
                let word = |data: &[u8]| {
                    u64::from_ne_bytes(data[offset..offset + 8].try_into().unwrap())
                };
                let cleaned = word(&bytes) & mask;
                diff |= (cleaned & word(&rule.mask)) ^ word(&rule.prefix);
                bytes[offset..offset + 8].copy_from_slice(&cleaned.to_ne_bytes());
            }
            let boundary = u64::from(bytes[len]);
            let too_short = sign_mask((path.len() as u64).wrapping_sub(len as u64));
            let matched = is_zero(diff | too_short)
                & (is_zero(boundary) | is_zero(boundary ^ u64::from(b'/')));
            assert_eq!(rule.mode & (matched as u32).wrapping_neg(), expected, "{path}");
        }
    }
}

pub fn mount_id(path: &Path) -> io::Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    const MNT_ID_UNIQUE: u32 = 0x4000;
    for mask in [MNT_ID_UNIQUE, libc::STATX_MNT_ID] {
        let mut stat: libc::statx = unsafe { std::mem::zeroed() };
        let status = unsafe { libc::statx(libc::AT_FDCWD, path.as_ptr(), 0, mask, &mut stat) };
        if status == 0 && stat.stx_mask & mask != 0 {
            return Ok(stat.stx_mnt_id);
        }
        if status < 0 {
            let error = io::Error::last_os_error();
            if mask == libc::STATX_MNT_ID || error.raw_os_error() != Some(libc::EINVAL) {
                return Err(error);
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "statx did not report a mount ID",
    ))
}
