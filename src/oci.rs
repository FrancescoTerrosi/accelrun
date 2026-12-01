//! OCI/docker wrapper + CLI arg parsing (hand-rolled, no clap).
//!
//! accelrun wraps `docker run`: it consumes only its own `--accel-*` flags,
//! forwards every other argument to docker verbatim, and prepends the
//! accelerator injection (device nodes, driver-library mounts, ACCEL_* env)
//! before the image. docker accepts options in any order as long as they
//! precede the positional image, so injection never needs to locate the image
//! or enumerate docker's flag surface.

use crate::probe::{Accelerator, Backend};
use std::process::Command;

pub struct RunArgs {
    /// `--accel-mem SIZE` — accelerator memory budget. `None` means pure
    /// passthrough: no probing, no injection, just `docker run <args...>`.
    pub accel_mem: Option<String>,
    /// `--accel-unified` — prefer a unified-memory backend (host-RAM cap).
    pub unified: bool,
    /// `--accel-cdi` — publish as a vendor-neutral CDI device instead of
    /// direct attach.
    pub cdi: bool,
    /// `--accel-dry-run` — print the exact docker argv instead of running it.
    pub dry_run: bool,
    /// `--accel-backend B` — force a backend (nvidia|amd|metal|custom|cpu).
    pub backend: Option<String>,
    /// `--accel-strict` — refuse graceful degradation: error instead of
    /// falling back when no backend meets the budget.
    pub strict: bool,
    /// Everything else, forwarded verbatim to `docker run`: docker flags, the
    /// positional IMAGE, the `--` separator, and CMD + args.
    pub passthrough: Vec<String>,
}

pub fn parse_mem(s: &str) -> Result<u64, String> {
    let (num, mult) = if let Some(n) = s.strip_suffix("Gi") {
        (n, 1u64 << 30)
    } else if let Some(n) = s.strip_suffix("Mi") {
        (n, 1u64 << 20)
    } else {
        (s, 1)
    };
    let n = num
        .parse::<u64>()
        .map_err(|_| format!("bad --accel-mem value: {}", s))?;
    n.checked_mul(mult)
        .ok_or_else(|| format!("bad --accel-mem value: {}", s))
}

/// Require a non-empty flag value (hand-rolled parser: empty `--flag=`
/// would otherwise pass through to docker as an empty argument).
fn nonempty<'a>(value: &'a str, flag: &str) -> Result<&'a str, String> {
    if value.is_empty() {
        Err(format!("{} requires a non-empty value", flag))
    } else {
        Ok(value)
    }
}

pub(crate) const RUN_USAGE: &str = "usage: accelrun run [docker run flags...] [--accel-mem SIZE] [--accel-unified] [--accel-backend B] [--accel-strict] [--accel-cdi] [--accel-dry-run] IMAGE [-- CMD...]";

/// Split accelrun's own flags out of the argv; everything else forwards to
/// docker verbatim. `--accel-*` is recognized only before `--`: at `--` (and
/// after) every token is docker's CMD and is forwarded untouched. This is what
/// lets accelrun wrap arbitrary `docker run` invocations without enumerating
/// docker's flag surface or needing to locate the positional image.
pub fn parse_run(argv: &[String]) -> Result<RunArgs, String> {
    let mut accel_mem = None;
    let mut unified = false;
    let mut cdi = false;
    let mut dry_run = false;
    let mut backend = None;
    let mut strict = false;
    let mut passthrough: Vec<String> = vec![];
    let mut i = 0;
    let mut seen_dashdash = false;
    while i < argv.len() {
        let a = &argv[i];
        if seen_dashdash {
            passthrough.push(a.clone());
            i += 1;
            continue;
        }
        match a.as_str() {
            "--" => {
                seen_dashdash = true;
                passthrough.push(a.clone());
            }
            "--accel-mem" => {
                i += 1;
                accel_mem = Some(nonempty(argv.get(i).ok_or("--accel-mem needs a value")?, "--accel-mem")?.to_string());
            }
            "--accel-backend" => {
                i += 1;
                backend = Some(nonempty(argv.get(i).ok_or("--accel-backend needs a value")?, "--accel-backend")?.to_string());
            }
            "--accel-unified" => unified = true,
            "--accel-cdi" => cdi = true,
            "--accel-dry-run" => dry_run = true,
            "--accel-strict" => strict = true,
            x if x.starts_with("--accel-mem=") => {
                accel_mem = Some(nonempty(&x["--accel-mem=".len()..], "--accel-mem")?.to_string());
            }
            x if x.starts_with("--accel-backend=") => {
                backend = Some(nonempty(&x["--accel-backend=".len()..], "--accel-backend")?.to_string());
            }
            _ => passthrough.push(a.clone()),
        }
        i += 1;
    }
    Ok(RunArgs {
        accel_mem,
        unified,
        cdi,
        dry_run,
        backend,
        strict,
        passthrough,
    })
}

/// Map a `--accel-backend` value to the backend enum.
pub fn parse_backend(s: &str) -> Result<Backend, String> {
    match s {
        "nvidia" => Ok(Backend::Nvidia),
        "amd" => Ok(Backend::Amd),
        "metal" => Ok(Backend::Metal),
        "custom" => Ok(Backend::Custom),
        "cpu" => Ok(Backend::Cpu),
        _ => Err(format!(
            "unknown backend '{}' (try nvidia|amd|metal|custom|cpu)",
            s
        )),
    }
}

/// Docker flags the user already passed in the passthrough that could collide
/// with accelrun's generated injection. Extracted (best-effort) so
/// `build_run_argv` can skip generated args (docker errors on duplicate `-v`
/// container paths) and warn when a user value *overrides* the contract
/// (their responsibility, but "louder is better").
struct UserFlags {
    envs: Vec<(String, String)>,    // (key, value)
    volumes: Vec<(String, String)>, // (source, target)
    devices: Vec<String>,
    memory: bool,                   // --memory/-m/--memory= present
}

/// Record a `-v SRC:DST[:opts]` pair; trailing `:ro` etc. is ignored.
fn push_volume_pair(volumes: &mut Vec<(String, String)>, v: &str) {
    let mut it = v.split(':');
    let source = it.next().unwrap_or("");
    let target = it.next().unwrap_or("");
    if !source.is_empty() && !target.is_empty() {
        volumes.push((source.to_string(), target.to_string()));
    }
}

/// Extract (source, target) from a docker `--mount` value
/// (`type=bind,source=X,target=Y`); source is empty for `type=volume`.
fn mount_src_target(v: &str) -> (String, String) {
    let mut source = String::new();
    let mut target = String::new();
    for kv in v.split(',') {
        if let Some((k, val)) = kv.split_once('=') {
            match k.trim() {
                "source" | "src" => source = val.to_string(),
                "target" | "dst" | "destination" => target = val.to_string(),
                _ => {}
            }
        }
    }
    (source, target)
}

/// Scan the passthrough (up to `--`, which starts the CMD) for user-supplied
/// `-e`/`--env`, `-v`/`--volume`, and `--device` values. Best-effort: it knows
/// only these flags' arity; an unknown flag whose *value* happens to look like
/// one of them is misread, which merely weakens dedupe (never breaks the argv).
fn scan_user_flags(passthrough: &[String]) -> UserFlags {
    let mut envs: Vec<(String, String)> = vec![];
    let mut volumes: Vec<(String, String)> = vec![];
    let mut devices: Vec<String> = vec![];
    let mut memory = false;
    let mut i = 0;
    while i < passthrough.len() {
        let a = passthrough[i].as_str();
        if a == "--" {
            break;
        }
        match a {
            "-e" | "--env" => {
                i += 1;
                if let Some(v) = passthrough.get(i) {
                    if let Some((key, val)) = v.split_once('=') {
                        if !key.is_empty() {
                            envs.push((key.to_string(), val.to_string()));
                        }
                    }
                }
            }
            "-v" | "--volume" => {
                i += 1;
                if let Some(v) = passthrough.get(i) {
                    push_volume_pair(&mut volumes, v);
                }
            }
            "--device" => {
                i += 1;
                if let Some(v) = passthrough.get(i) {
                    devices.push(v.clone());
                }
            }
            "--mount" => {
                i += 1;
                if let Some(v) = passthrough.get(i) {
                    let (src, tgt) = mount_src_target(v);
                    if !tgt.is_empty() {
                        volumes.push((src, tgt));
                    }
                }
            }
            "--memory" | "-m" => {
                i += 1;
                memory = true;
            }
            _ => {
                if let Some(v) = a.strip_prefix("--env=") {
                    if let Some((key, val)) = v.split_once('=') {
                        if !key.is_empty() {
                            envs.push((key.to_string(), val.to_string()));
                        }
                    }
                } else if let Some(v) = a.strip_prefix("--volume=") {
                    push_volume_pair(&mut volumes, v);
                } else if let Some(v) = a.strip_prefix("--device=") {
                    devices.push(v.to_string());
                } else if let Some(v) = a.strip_prefix("--mount=") {
                    let (src, tgt) = mount_src_target(v);
                    if !tgt.is_empty() {
                        volumes.push((src, tgt));
                    }
                } else if a.starts_with("--memory=") {
                    memory = true;
                }
            }
        }
        i += 1;
    }
    UserFlags { envs, volumes, devices, memory }
}

/// Append `-e KEY=value` unless the user already set KEY (docker is last-wins;
/// emitting ours would be redundant).
fn push_env(parts: &mut Vec<String>, user: &UserFlags, key: &str, value: &str) {
    if !user.envs.iter().any(|(k, _)| k == key) {
        parts.push("-e".to_string());
        parts.push(format!("{}={}", key, value));
    }
}

/// Append `--device DEV` unless the user already passed that exact device.
fn push_device(parts: &mut Vec<String>, user: &UserFlags, dev: &str) {
    if !user.devices.iter().any(|d| d == dev) {
        parts.push("--device".to_string());
        parts.push(dev.to_string());
    }
}

/// Append `-v host:container:ro` unless the user already mounted that container
/// path (docker rejects two mounts at one container path).
fn push_volume(parts: &mut Vec<String>, user: &UserFlags, host: &str, container: &str) {
    if !user.volumes.iter().any(|(_, t)| t == container) {
        parts.push("-v".to_string());
        parts.push(format!("{}:{}:ro", host, container));
    }
}

/// Push `host` -> `container` into `mounts`, deduplicating by container path
/// (docker refuses two mounts at the same container path — reachable when the
/// same lib exists in more than one host libdir).
fn push_mount(mounts: &mut Vec<(String, String)>, seen: &mut Vec<String>, host: &str, container: &str) {
    if seen.iter().any(|d| d == container) {
        return;
    }
    seen.push(container.to_string());
    mounts.push((host.to_string(), container.to_string()));
}

/// Debian-style multiarch directory name for the host architecture, used for
/// loader libdirs and for mirroring foreign libdirs into the loader's default
/// search path (Fedora/merge-usr hosts). Previously hardcoded x86_64.
fn multiarch_triplet() -> String {
    match std::env::consts::ARCH {
        "x86_64" => "x86_64-linux-gnu".to_string(),
        "aarch64" => "aarch64-linux-gnu".to_string(),
        "arm" => "arm-linux-gnueabihf".to_string(),
        "riscv64" => "riscv64-linux-gnu".to_string(),
        other => format!("{}-linux-gnu", other),
    }
}

/// Host -> container bind mounts for the selected backend's driver userspace,
/// in the exact order direct mode emits them as `-v` args. Deduplicated by
/// container path. `launch` turns these into `-v host:container:ro`; `--accel-cdi`
/// mode prints them as a hint of what a consumer must mount for compute.
///
/// - NVIDIA bare-metal: driver API + NVML + PTX-JIT/compiler libs, mirrored
///   into the Debian multiarch dir (Fedora/merge-usr hosts), plus nvidia-smi.
/// - NVIDIA WSL2 (`/dev/dxg`): the Windows driver's `/usr/lib/wsl/lib` + smi.
/// - AMD: ROCm userspace (hsa-runtime64/hsakmt/amdhip64/comgr, drm, elf, numa)
///   + host rocminfo/amd-smi/rocm-smi.
/// - CPU, Metal, custom: empty (image-borne or nothing to inject).
pub fn attach_mounts(acc: &Accelerator) -> Vec<(String, String)> {
    let mut mounts: Vec<(String, String)> = vec![];
    let mut seen: Vec<String> = vec![];
    let multiarch = multiarch_triplet();
    let multiarch_libdir = format!("/usr/lib/{}", multiarch);
    let multiarch_lib = format!("/lib/{}", multiarch);

    match acc.backend {
        crate::probe::Backend::Nvidia => {
            if acc.devices.iter().any(|d| d == "/dev/dxg") {
                push_mount(&mut mounts, &mut seen, "/usr/lib/wsl/lib", "/usr/lib/wsl/lib");
                if std::path::Path::new("/usr/lib/wsl/lib/nvidia-smi").exists() {
                    push_mount(&mut mounts, &mut seen, "/usr/lib/wsl/lib/nvidia-smi", "/usr/bin/nvidia-smi");
                }
            } else {
                // Merge-usr hosts (Ubuntu/Debian: /lib -> /usr/lib) would mount
                // the same lib twice via different paths — skip libdirs that
                // canonicalize to an already-scanned one.
                let mut dirs_seen: Vec<String> = vec![];
                for libdir in [multiarch_libdir.as_str(), "/usr/lib64", multiarch_lib.as_str()] {
                    let canon = std::fs::canonicalize(libdir)
                        .map(|c| c.to_string_lossy().into_owned())
                        .unwrap_or_else(|_| libdir.to_string());
                    if dirs_seen.contains(&canon) {
                        continue;
                    }
                    dirs_seen.push(canon);
                    for pat in [
                        "libnvidia-ml.so*",
                        "libcuda.so*",
                        "libnvidia-gpucomp.so*",
                        "libnvidia-ptxjitcompiler.so*",
                        "libnvidia-nvvm.so*",
                        "libnvjitlink.so*",
                        "libnvidia-compiler.so*",
                    ] {
                        for f in crate::probe::glob_dev(&format!("{}/{}", libdir, pat)) {
                            push_mount(&mut mounts, &mut seen, &f, &f);
                            // Cross-distro loader path: Debian/Ubuntu images do
                            // not search /usr/lib64, so mirror libs into the
                            // multiarch dir.
                            if libdir == "/usr/lib64" {
                                if let Some(name) = f.rsplit('/').next() {
                                    if !name.is_empty() {
                                        push_mount(&mut mounts, &mut seen, &f, &format!("{}/{}", multiarch_libdir, name));
                                    }
                                }
                            }
                        }
                    }
                }
                if std::path::Path::new("/usr/bin/nvidia-smi").exists() {
                    push_mount(&mut mounts, &mut seen, "/usr/bin/nvidia-smi", "/usr/bin/nvidia-smi");
                }
            }
        }
        crate::probe::Backend::Amd => {
            let mut dirs_seen: Vec<String> = vec![];
            for libdir in [
                "/opt/rocm/lib",
                multiarch_libdir.as_str(),
                "/usr/lib64",
                multiarch_lib.as_str(),
            ] {
                let canon = std::fs::canonicalize(libdir)
                    .map(|c| c.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| libdir.to_string());
                if dirs_seen.contains(&canon) {
                    continue;
                }
                dirs_seen.push(canon);
                for pat in [
                    "libhsa-runtime64.so*",
                    "libhsakmt.so*",
                    "libamdhip64.so*",
                    "libamd_comgr.so*",
                    "libdrm_amdgpu.so*",
                    "libdrm.so*",
                    "libelf.so*",
                    "libnuma.so*",
                ] {
                    for f in crate::probe::glob_dev(&format!("{}/{}", libdir, pat)) {
                        push_mount(&mut mounts, &mut seen, &f, &f);
                        // Mirror into the multiarch dir (same cross-distro fix
                        // as NVIDIA): identity binds in /opt/rocm or /usr/lib64
                        // are invisible to a Debian-family loader.
                        if libdir != multiarch_libdir.as_str() {
                            if let Some(name) = f.rsplit('/').next() {
                                if !name.is_empty() {
                                    push_mount(&mut mounts, &mut seen, &f, &format!("{}/{}", multiarch_libdir, name));
                                }
                            }
                        }
                    }
                }
            }
            for tool in [
                "/opt/rocm/bin/rocminfo",
                "/usr/bin/rocminfo",
                "/opt/rocm/bin/amd-smi",
                "/usr/bin/amd-smi",
                "/opt/rocm/bin/rocm-smi",
                "/usr/bin/rocm-smi",
            ] {
                if std::path::Path::new(tool).exists() {
                    if let Some(name) = tool.rsplit('/').next() {
                        if !name.is_empty() {
                            push_mount(&mut mounts, &mut seen, tool, &format!("/usr/bin/{}", name));
                        }
                    }
                }
            }
        }
        _ => {}
    }
    mounts
}

/// Error if the user also passed docker `--memory` on a unified backend, where
/// `--accel-mem` is enforced as docker `--memory` (the two would silently
/// fight — docker last-wins). Called both early (before any side effects) and
/// from `build_run_argv`, so the function is also correct standalone.
pub fn check_memory_conflict(args: &RunArgs, acc: &Accelerator, mem_bytes: u64) -> Result<(), String> {
    if acc.unified_with_host && mem_bytes > 0 && scan_user_flags(&args.passthrough).memory {
        return Err(
            "--accel-mem and --memory are both set, but on a unified backend they are \
             the same lever: accelrun enforces --accel-mem as docker --memory. Pick one."
                .into(),
        );
    }
    Ok(())
}

/// Build the exact `docker run` argv: injected options prepended, then the
/// passthrough args (docker flags + IMAGE + `--` + CMD). Pure passthrough when
/// `acc` is `None`. Unit-testable (no process spawn): it returns the argv
/// rather than running it.
pub fn build_run_argv(
    args: &RunArgs,
    acc: Option<&Accelerator>,
    mem_bytes: u64,
) -> Result<Vec<String>, String> {
    let mut parts: Vec<String> = vec!["docker".to_string(), "run".to_string()];

    if let Some(acc) = acc {
        let user = scan_user_flags(&args.passthrough);
        // Injection is PREPENDED: docker accepts options in any order as long
        // as they precede the positional image, so accelrun never needs to
        // locate the image among the passthrough args.
        if args.cdi {
            // CDI path: vendor-neutral device request; needs Docker >= 28.2
            // (CDI enabled by default), plus the spec installed in the
            // daemon's CDI dir (/etc/cdi or /var/run/cdi). Opt-in only.
            parts.push("--device".to_string());
            parts.push("accel.local/gpu=gpu0".to_string());
        } else {
            // Direct path: env contract + raw device nodes + driver-library
            // bind mounts. Works on any Docker version, toolkit-free.
            for (k, v) in crate::probe::env_for(acc, mem_bytes) {
                // Louder is better: a user `-e` that overrides the ACCEL_*
                // contract (e.g. ACCEL_BACKEND=cpu while accelrun attaches the
                // GPU) yields a misleading container, so name the contradiction
                // and let it stand (their responsibility).
                if let Some((_, user_v)) = user.envs.iter().find(|(uk, _)| uk == &k) {
                    if user_v != &v {
                        eprintln!(
                            "[accelrun] WARNING: -e {}={} overrides accelrun's {}={} — the accelerator is still injected per --accel-mem/--accel-backend, so the workload sees a backend that contradicts what is actually attached (your responsibility)",
                            k, user_v, k, v
                        );
                    }
                }
                push_env(&mut parts, &user, &k, &v);
            }
            if !acc.devices.is_empty() {
                for d in &acc.devices {
                    push_device(&mut parts, &user, d);
                }
                // docker's --device relaxes only the cgroup side; file perms
                // still win (AMD nodes are 0660 root:video/render; NVIDIA's
                // 0666). Pass each node's owning gid via --group-add.
                let mut gids: Vec<u32> = vec![];
                for d in &acc.devices {
                    if let Ok(md) = std::fs::metadata(d) {
                        use std::os::unix::fs::MetadataExt;
                        let gid = md.gid();
                        if gid != 0 && !gids.contains(&gid) {
                            gids.push(gid);
                        }
                    }
                }
                for gid in gids {
                    parts.push("--group-add".to_string());
                    parts.push(gid.to_string());
                }
                let mounts = attach_mounts(acc);
                // A user mount at a driver-lib container path with a *different*
                // source shadows accelrun's correct lib — warn, then let it stand.
                for (host, container) in &mounts {
                    if let Some((user_src, _)) = user.volumes.iter().find(|(_, t)| t == container) {
                        if user_src != host {
                            eprintln!(
                                "[accelrun] WARNING: -v {}:{} overrides accelrun's {}:{} mount — your mount wins; the driver library may be wrong (your responsibility)",
                                user_src, container, host, container
                            );
                        }
                    }
                }
                match acc.backend {
                    Backend::Nvidia => {
                        if acc.devices.iter().any(|d| d == "/dev/dxg") {
                            // WSL2 attach: dxg is the whole device story; the
                            // Windows driver ships its userspace under
                            // /usr/lib/wsl/lib, mounted :ro with
                            // LD_LIBRARY_PATH pointing at it.
                            for (host, container) in &mounts {
                                push_volume(&mut parts, &user, host, container);
                            }
                            push_env(&mut parts, &user, "LD_LIBRARY_PATH", "/usr/lib/wsl/lib");
                        } else {
                            // nvidiactl / uvm usually live alongside the numbered nodes
                            for extra in ["/dev/nvidiactl", "/dev/nvidia-uvm", "/dev/nvidia-uvm-tools"] {
                                if std::path::Path::new(extra).exists()
                                    && !acc.devices.contains(&extra.to_string())
                                {
                                    push_device(&mut parts, &user, extra);
                                }
                            }
                            for (host, container) in &mounts {
                                push_volume(&mut parts, &user, host, container);
                            }
                        }
                        push_env(&mut parts, &user, "NVIDIA_VISIBLE_DEVICES", "all");
                        push_env(&mut parts, &user, "NVIDIA_DRIVER_CAPABILITIES", "compute,utility");
                    }
                    Backend::Amd => {
                        for (host, container) in &mounts {
                            push_volume(&mut parts, &user, host, container);
                        }
                    }
                    // Custom accelerators: raw nodes only — their userspace is
                    // image-borne by design; nothing NVIDIA/AMD-specific is
                    // injected.
                    _ => {}
                }
            } else if acc.backend == Backend::Nvidia {
                // nvidia-smi lists a GPU but no /dev/nvidia* nodes and no
                // /dev/dxg are visible. On a healthy host those cannot diverge
                // (nvidia-smi enumerates by reading the nodes on bare metal, or
                // /dev/dxg on WSL2), so this is a faulty or restricted
                // environment. accelrun does NOT fall back to --gpus all: that
                // is the toolkit path it exists to avoid, and it would not help
                // here anyway (the toolkit needs the same missing nodes).
                return Err(
                    "nvidia-smi lists a GPU but no /dev/nvidia* nodes and no /dev/dxg are visible — \
                     a faulty or restricted environment. accelrun's toolkit-free attach needs the \
                     device nodes (bare metal: `ls /dev/nvidia*`; WSL2: install the Windows NVIDIA \
                     driver so the distro gets /dev/dxg + /usr/lib/wsl/lib)."
                        .into(),
                );
            }
        }
        // Unified-memory enforcement (the enforce-vs-hint asymmetry): hard-cap
        // host RAM via docker --memory; lands in the container's cgroup v2
        // memory.max. Applied in BOTH direct and --accel-cdi modes (CDI has no
        // memory-limit field).
        check_memory_conflict(args, acc, mem_bytes)?;
        if acc.unified_with_host && mem_bytes > 0 {
            parts.push("--memory".to_string());
            parts.push(mem_bytes.to_string());
        }
    }

    // Passthrough args (docker flags + IMAGE + `--` + CMD) go AFTER the
    // injected options, so docker sees [injected options] [user options]
    // IMAGE CMD. User-supplied flags win where docker is last-wins (e.g. -e).
    parts.extend(args.passthrough.iter().cloned());
    Ok(parts)
}

/// Launch `docker run` from the argv built by `build_run_argv`. Returns
/// Ok(Some(exit_code)) when docker ran but the container exited non-zero, so
/// `run` can propagate the workload's status instead of collapsing it to
/// accelrun's own exit 2.
pub fn launch(
    args: &RunArgs,
    acc: Option<&Accelerator>,
    mem_bytes: u64,
) -> Result<Option<i32>, String> {
    let argv = build_run_argv(args, acc, mem_bytes)?;
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]);

    if args.dry_run {
        crate::out_line(format_args!("[accelrun] DRY-RUN: {}", argv.join(" ")));
        return Ok(None);
    }

    if let Some(acc) = acc {
        crate::out_line(format_args!(
            "[accelrun] backend={} unified={} launching: docker run ...",
            acc.backend.as_env(),
            acc.unified_with_host
        ));
    }
    let status = cmd.status().map_err(|e| format!("failed to spawn docker: {}", e))?;
    if !status.success() {
        let code = status.code().unwrap_or_else(|| {
            use std::os::unix::process::ExitStatusExt;
            status.signal().map_or(2, |s| 128 + s)
        });
        eprintln!("[accelrun] container exited with {}", status);
        return Ok(Some(code));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_user_flags_extracts_env_volume_device() {
        let argv = vec![
            "-e".to_string(), "FOO=bar".to_string(),
            "-v".to_string(), "/host:/container:ro".to_string(),
            "--device".to_string(), "/dev/nvidia0".to_string(),
            "--env=ACCEL_BACKEND=cpu".to_string(),
            "--volume=/a:/b".to_string(),
            "--device=/dev/dxg".to_string(),
            "python:3.12".to_string(),
        ];
        let u = scan_user_flags(&argv);
        assert!(u.envs.iter().any(|(k, v)| k == "FOO" && v == "bar"));
        assert!(u.envs.iter().any(|(k, v)| k == "ACCEL_BACKEND" && v == "cpu"));
        assert!(u.volumes.iter().any(|(s, t)| s == "/host" && t == "/container"));
        assert!(u.volumes.iter().any(|(s, t)| s == "/a" && t == "/b"));
        assert!(u.devices.iter().any(|d| d == "/dev/nvidia0"));
        assert!(u.devices.iter().any(|d| d == "/dev/dxg"));
    }

    #[test]
    fn scan_user_flags_stops_at_dashdash() {
        let argv = vec![
            "--env=FOO=bar".to_string(),
            "--".to_string(),
            "--device".to_string(), "/dev/dxg".to_string(),
        ];
        let u = scan_user_flags(&argv);
        assert!(u.envs.iter().any(|(k, _)| k == "FOO"));
        assert!(u.devices.is_empty()); // --device after -- is CMD, not a docker flag
    }

    #[test]
    fn scan_user_flags_parses_mount() {
        let argv = vec![
            "--mount".to_string(), "type=bind,source=/host,target=/lib/libcuda.so.1".to_string(),
            "--mount=type=volume,target=/data".to_string(),
            "img".to_string(),
        ];
        let u = scan_user_flags(&argv);
        assert!(u.volumes.iter().any(|(s, t)| s == "/host" && t == "/lib/libcuda.so.1"));
        assert!(u.volumes.iter().any(|(s, t)| s.is_empty() && t == "/data"));
    }

    #[test]
    fn dedupe_skips_user_provided_env_and_device() {
        let acc = crate::probe::Accelerator {
            backend: crate::probe::Backend::Nvidia,
            name: "TEST WSL GPU".into(),
            mem_total: 12 << 30,
            mem_bandwidth_gbps: 1000.0,
            devices: vec!["/dev/dxg".into()],
            unified_with_host: false,
        };
        let args = RunArgs {
            accel_mem: Some("12Gi".into()),
            unified: false,
            cdi: false,
            dry_run: true,
            backend: None,
            strict: false,
            passthrough: vec![
                "-e".into(), "ACCEL_BACKEND=cpu".into(),       // user overrides backend
                "--device".into(), "/dev/dxg".into(),          // user already passed dxg
                "-v".into(), "/usr/lib/wsl/lib:/usr/lib/wsl/lib:ro".into(),
                "python:3.12".into(),
            ],
        };
        let argv = build_run_argv(&args, Some(&acc), 12 << 30).unwrap();
        let joined = argv.join(" ");
        // The user's ACCEL_BACKEND, /dev/dxg, and wsl-lib mount are NOT duplicated.
        assert_eq!(joined.matches("-e ACCEL_BACKEND=").count(), 1);
        assert_eq!(joined.matches("--device /dev/dxg").count(), 1);
        assert_eq!(joined.matches("/usr/lib/wsl/lib:/usr/lib/wsl/lib:ro").count(), 1);
        // Unconflicted injection still lands (e.g. the budget env).
        assert!(joined.contains("ACCEL_MEM_BYTES"));
    }

    fn run_args(passthrough: &[&str]) -> RunArgs {
        RunArgs {
            accel_mem: Some("16Gi".into()),
            unified: false,
            cdi: false,
            dry_run: true,
            backend: None,
            strict: false,
            passthrough: passthrough.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn parse_run_namespace_and_passthrough() {
        let argv = ["--rm", "--accel-mem", "12Gi", "--accel-strict", "python:3.12", "--", "python3", "app.py"]
            .map(|s| s.to_string());
        let a = parse_run(&argv).unwrap();
        assert_eq!(a.accel_mem.as_deref(), Some("12Gi"));
        assert!(a.strict);
        assert_eq!(a.passthrough, vec!["--rm", "python:3.12", "--", "python3", "app.py"]);
    }

    #[test]
    fn parse_run_stops_at_dashdash() {
        let argv = ["--accel-mem", "8Gi", "img", "--", "--accel-strict"].map(|s| s.to_string());
        let a = parse_run(&argv).unwrap();
        assert_eq!(a.accel_mem.as_deref(), Some("8Gi"));
        assert!(!a.strict); // --accel-strict after -- is CMD, not an accelrun flag
        assert_eq!(a.passthrough, vec!["img", "--", "--accel-strict"]);
    }

    #[test]
    fn parse_run_absent_mem_is_pure_passthrough() {
        let argv = ["--rm", "python:3.12", "python3", "app.py"].map(|s| s.to_string());
        let a = parse_run(&argv).unwrap();
        assert!(a.accel_mem.is_none());
        assert_eq!(a.passthrough, vec!["--rm", "python:3.12", "python3", "app.py"]);
    }

    /// Synthetic AMD accelerator -> dry-run argv assembly. Not hardware
    /// verification: it proves the attach argv is built without panicking and
    /// lets a human eyeball the exact argv (cargo test amd_dry_run -- --nocapture).
    #[test]
    fn amd_dry_run_argv_assembles() {
        let acc = crate::probe::Accelerator {
            backend: crate::probe::Backend::Amd,
            name: "TEST gfx1100".into(),
            mem_total: 16 << 30,
            mem_bandwidth_gbps: 1000.0,
            devices: vec!["/dev/kfd".into(), "/dev/dri/renderD128".into()],
            unified_with_host: false,
        };
        let args = run_args(&["python:3.12", "--", "python3", "-c", "1"]);
        launch(&args, Some(&acc), 16 << 30).expect("dry-run launch must assemble argv");
    }

    /// Synthetic WSL2 NVIDIA accelerator -> dry-run argv assembly. Same
    /// honesty tier as amd_dry_run_argv_assembles: proves the WSL attach argv
    /// builds without panicking; it has never run on WSL hardware.
    #[test]
    fn nvidia_wsl_dry_run_argv_assembles() {
        let acc = crate::probe::Accelerator {
            backend: crate::probe::Backend::Nvidia,
            name: "TEST WSL GPU".into(),
            mem_total: 12 << 30,
            mem_bandwidth_gbps: 1000.0,
            devices: vec!["/dev/dxg".into()],
            unified_with_host: false,
        };
        let args = run_args(&["python:3.12", "--", "python3", "-c", "1"]);
        launch(&args, Some(&acc), 12 << 30).expect("dry-run launch must assemble argv");
    }

    /// Pure passthrough (no --accel-mem) must forward argv untouched.
    #[test]
    fn pure_passthrough_dry_run_assembles() {
        let args = RunArgs {
            accel_mem: None,
            unified: false,
            cdi: false,
            dry_run: true,
            backend: None,
            strict: false,
            passthrough: vec!["--rm".into(), "python:3.12".into(), "python3".into()],
        };
        launch(&args, None, 0).expect("pure passthrough dry-run must assemble argv");
    }
}
