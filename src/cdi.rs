//! CDI spec generation (Container Device Interface, vendor-neutral).
//! Emits accel.local/gpu=gpu0 with env + deviceNodes only.
//!
//! Memory limits are deliberately NOT in this spec: the CDI schema has no
//! field for cgroup memory rules (`deviceCgroupRules` is device-node rwm
//! only, not `memory.max`). Unified-memory enforcement is expressed with
//! `docker --memory` in oci.rs — applied in BOTH direct and `--accel-cdi` modes —
//! which is the launcher's real lever and lands in the container's cgroup v2
//! `memory.max`. This spec is vendor-neutral device publication only.
//! `install_cdi_spec` copies it into a daemon-scanned directory for `--accel-cdi`.
//! JSON is written by hand — the structure is fixed and small.

use crate::probe::{env_for, Accelerator};
use std::path::Path;

fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn err_symlink(p: &Path) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!("refusing to write through symlink: {}", p.display()),
    )
}

/// Create a real directory (not a symlink) at `dir`, creating parents if
/// needed. Low hardening against the predictable /tmp/accelrun-cdi path
/// being pre-created as a symlink before a sudo run.
fn ensure_real_dir(dir: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(dir) {
        Ok(md) => {
            if md.file_type().is_symlink() || !md.is_dir() {
                return Err(err_symlink(dir));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(dir)?;
            let md = std::fs::symlink_metadata(dir)?;
            if md.file_type().is_symlink() || !md.is_dir() {
                return Err(err_symlink(dir));
            }
        }
        Err(e) => return Err(e),
    }
    Ok(())
}

/// Write `contents` to `path`, refusing to follow a symlink for the final
/// component or its parent directory.
pub(crate) fn write_file_no_follow(path: &Path, contents: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(parent) = path.parent() {
        ensure_real_dir(parent)?;
    }
    // O_NOFOLLOW makes the no-follow guarantee atomic: open() itself fails with
    // ELOOP if the final component is a symlink, closing the check-then-write
    // race. Linux-only constants, inlined to stay zero-dependency.
    const O_NOFOLLOW: i32 = 0x20000;
    const ELOOP: i32 = 40;
    let mut f = match std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .custom_flags(O_NOFOLLOW)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.raw_os_error() == Some(ELOOP) => return Err(err_symlink(path)),
        Err(e) => return Err(e),
    };
    f.write_all(contents.as_bytes())
}

pub fn write_cdi_spec(acc: &Accelerator, mem_budget: u64, out_dir: &Path) -> std::io::Result<std::path::PathBuf> {
    let env: Vec<String> = env_for(acc, mem_budget)
        .into_iter()
        .map(|(k, v)| format!("\"{}={}\"", k, esc(&v)))
        .collect();

    let device_nodes: Vec<String> = acc
        .devices
        .iter()
        .map(|d| format!("{{\"path\":\"{}\",\"permissions\":\"rwm\"}}", esc(d)))
        .collect();

    let spec = format!(
        r#"{{
  "cdiVersion": "0.6.0",
  "kind": "accel.local/gpu",
  "devices": [
    {{
      "name": "gpu0",
      "containerEdits": {{
        "env": [{}],
        "deviceNodes": [{}]
      }}
    }}
  ]
}}
"#,
        env.join(",\n        "),
        device_nodes.join(",\n        "),
    );

    let path = out_dir.join("accel.json");
    write_file_no_follow(&path, &spec)?;
    Ok(path)
}

/// Directories the Docker daemon scans for CDI specs, in priority order.
/// `/var/run/cdi` is the runtime-generated location (highest priority);
/// `/etc/cdi` is the static fallback. Both typically require root to write.
const CDI_DAEMON_DIRS: [&str; 2] = ["/var/run/cdi", "/etc/cdi"];

/// Install the spec into a directory the Docker daemon actually scans so that
/// `--device accel.local/gpu=gpu0` can resolve. Returns the installed
/// path, or a remediation-bearing error if neither directory is writable.
pub fn install_cdi_spec(acc: &Accelerator, mem_budget: u64) -> Result<std::path::PathBuf, String> {
    let mut last_err: Option<std::io::Error> = None;
    for dir in CDI_DAEMON_DIRS {
        match write_cdi_spec(acc, mem_budget, std::path::Path::new(dir)) {
            Ok(path) => return Ok(path),
            Err(e) => last_err = Some(e),
        }
    }
    Err(format!(
        "could not install the CDI spec into {} ({}) — run with sudo, or copy \
         /tmp/accelrun-cdi/accel.json into one of those directories and reload docker",
        CDI_DAEMON_DIRS.join(" or "),
        last_err.map(|e| e.to_string()).unwrap_or_else(|| "permission denied".into()),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn write_file_no_follow_refuses_symlink() {
        let dir = std::env::temp_dir().join(format!("accelrun-cdi-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("target");
        std::fs::write(&target, "real").unwrap();
        let link = dir.join("link");
        symlink(&target, &link).unwrap();
        // The symlink must be refused, and the target left untouched.
        assert!(write_file_no_follow(&link, "evil").is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "real");
        std::fs::remove_dir_all(&dir).ok();
    }
}
