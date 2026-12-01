//! accelrun: portable accelerator resource abstraction for containers.
//!
//! Usage:
//!   accelrun probe                                  # list detected backends
//!   accelrun run [docker flags...] [--accel-mem 16Gi] [--accel-unified] IMAGE -- cmd...

mod cdi;
mod oci;
mod probe;
mod select;
mod sys;

use probe::Probe;

/// Like `println!`, but exits quietly on a closed stdout (e.g.
/// `accelrun probe | head`) instead of panicking on BrokenPipe.
pub(crate) fn out_line(args: std::fmt::Arguments) {
    use std::io::Write;
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    let res = lock.write_fmt(args).and_then(|_| lock.write_all(b"\n"));
    if let Err(e) = res {
        if e.kind() == std::io::ErrorKind::BrokenPipe {
            std::process::exit(0);
        }
        // Any other stdout write failure (disk full, closed fd) must not be
        // silently swallowed — a run that produced no output would look like
        // success. Report it and exit non-zero.
        eprintln!("error: failed to write to stdout: {}", e);
        std::process::exit(2);
    }
}

const USAGE: &str = "accelrun — portable accelerator resource abstraction for containers

usage:
  accelrun probe                       # detected backends + host diagnostics
  accelrun faults                      # FMEA fault registry
  accelrun run [docker run flags...] [--accel-* flags...] IMAGE [-- CMD...]
  accelrun --help                      # this help
  accelrun --version                   # print version";

fn all_probes() -> Vec<Box<dyn Probe>> {
    vec![
        Box::new(probe::nvidia::NvidiaProbe),
        Box::new(probe::amd::AmdProbe),
        Box::new(probe::apple::AppleProbe),
        Box::new(probe::custom::CustomProbes),
        Box::new(probe::cpu::CpuProbe),
    ]
}

pub(crate) fn all_accels() -> Vec<probe::Accelerator> {
    all_probes().into_iter().flat_map(|p| p.detect_all()).collect()
}

fn main() {
    // args_os + lossy avoids the std::env::args() panic on non-UTF-8 argv.
    let argv: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    let code = match run(&argv) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {}", e);
            2
        }
    };
    std::process::exit(code);
}

fn run(argv: &[String]) -> Result<i32, String> {
    // Top-level help/version (no subcommand).
    match argv.first().map(|s| s.as_str()) {
        Some("-h") | Some("--help") => {
            out_line(format_args!("{}", USAGE));
            return Ok(0);
        }
        Some("-V") | Some("--version") => {
            out_line(format_args!("accelrun {}", env!("CARGO_PKG_VERSION")));
            return Ok(0);
        }
        _ => {}
    }
    // "run" subcommand is optional: `accelrun --accel-mem 12Gi X -- cmd`
    // is equivalent to `accelrun run --accel-mem 12Gi X -- cmd`.
    let (sub, rest) = match argv.first().map(|s| s.as_str()) {
        Some("probe") => ("probe", &argv[1..]),
        Some("faults") => ("faults", &argv[1..]),
        Some("run") => ("run", &argv[1..]),
        Some(other) if other.starts_with('-') => ("run", argv),
        Some(other) => return Err(format!("unknown subcommand '{}'; try: probe | run | faults", other)),
        None => return Err("usage: accelrun <probe|run|faults> ... (try `accelrun --help`)".into()),
    };
    match sub {
        "probe" => {
            if !rest.is_empty() {
                return Err(format!("probe takes no arguments (got '{}')", rest[0]));
            }
            for p in all_probes() {
                for acc in p.detect_all() {
                    out_line(format_args!(
                        "{:<8} {:<28} mem={:>14} BW={:>7.0} GB/s unified={} devices={:?}",
                        acc.backend.as_env(),
                        acc.name,
                        acc.mem_total,
                        acc.mem_bandwidth_gbps,
                        acc.unified_with_host,
                        acc.devices
                    ));
                }
            }
            out_line(format_args!("--- diagnostics ---"));
            for line in probe::nvidia::diagnostics() {
                if !line.is_empty() {
                    out_line(format_args!("{}", line));
                }
            }
            // amd::diagnostics() returns [] on hosts with no AMD hardware
            // (no /dev/kfd and no amdgpu sysfs cards), so this prints nothing
            // on NVIDIA-only machines.
            for line in probe::amd::diagnostics() {
                if !line.is_empty() {
                    out_line(format_args!("{}", line));
                }
            }
            Ok(0)
        }
        "run" => {
            // Only a *leading* `--help` is accelrun's own run-help; a `--help`
            // later in the argv is a docker flag / the container's CMD (e.g.
            // `accelrun run python:3.12 --help` should forward to docker).
            if rest.first().map(|s| s.as_str()) == Some("--help") {
                out_line(format_args!("{}", oci::RUN_USAGE));
                return Ok(0);
            }
            let args = oci::parse_run(rest)?;
            let Some(mem_str) = &args.accel_mem else {
                // `--accel-mem` absent: pure passthrough — `docker run` with no
                // accelerator involvement (docs/docker-wrapper.md).
                if args.cdi || args.strict || args.unified || args.backend.is_some() {
                    eprintln!(
                        "[accelrun] warning: --accel-mem is absent, so --accel-cdi/--accel-backend/--accel-strict/--accel-unified are ignored (pure passthrough)"
                    );
                }
                return if let Some(code) = oci::launch(&args, None, 0)? {
                    Ok(code)
                } else {
                    Ok(0)
                };
            };
            let mem = oci::parse_mem(mem_str)?;
            if mem > 0 && !mem_str.ends_with("Gi") && !mem_str.ends_with("Mi") && mem < (1u64 << 30) {
                eprintln!(
                    "[accelrun] note: --accel-mem {} is {} bytes (no unit). Did you mean a Gi/Mi suffix?",
                    mem_str, mem
                );
            }
            let mut accels = all_accels();
            if let Some(b) = &args.backend {
                let backend = oci::parse_backend(b)?;
                let filtered: Vec<_> = accels.into_iter().filter(|a| a.backend == backend).collect();
                if filtered.is_empty() {
                    return Err(format!(
                        "--accel-backend {}: no such backend detected (run `accelrun probe`)",
                        b
                    ));
                }
                accels = filtered;
            }
            let req = select::Request {
                min_mem_bytes: mem,
                prefer_unified: args.unified,
            };
            let (acc, fallback) = select::select(accels, &req);
            if args.strict && fallback {
                return Err(format!(
                    "no backend met the {}-byte budget; --accel-strict refuses graceful degradation",
                    mem
                ));
            }
            if fallback {
                // Loud and specific: name the degraded backend and the gap.
                // (The pre-fix message said "fell back to CPU" even when a
                // real GPU was the degraded target — and the worst case, CPU
                // silently winning a budget an accelerator missed, warned not
                // at all; see select.rs.)
                eprintln!(
                    "[accelrun] WARNING: no backend met the {}-byte budget; degraded to backend={} ({} bytes) — ACCEL_MEM_BYTES stays the requested hint",
                    mem, acc.backend.as_env(), acc.mem_total
                );
            }
            // Fail before writing the CDI spec / printing "budget enforced":
            // on a unified backend, --accel-mem and --memory are the same lever.
            oci::check_memory_conflict(&args, &acc, mem)?;
            let cdi_dir = std::path::PathBuf::from("/tmp/accelrun-cdi");
            if args.dry_run {
                out_line(format_args!("[accelrun] CDI spec (dry-run): would write /tmp/accelrun-cdi/accel.json"));
            } else {
                let path = cdi::write_cdi_spec(&acc, mem, &cdi_dir)
                    .map_err(|e| format!("CDI spec write failed: {}", e))?;
                out_line(format_args!("[accelrun] CDI spec: {}", path.display()));
            }
            if acc.unified_with_host {
                if mem > 0 && mem < 6 * 1024 * 1024 {
                    eprintln!(
                        "[accelrun] warning: docker's minimum --memory is 6 MB; --accel-mem {} ({} bytes) will be rejected by docker",
                        mem_str, mem
                    );
                } else if mem == 0 {
                    eprintln!("[accelrun] note: --accel-mem 0 means no docker --memory cap");
                }
                // Enforce-vs-hint asymmetry (docs/vision.md): unified backends
                // get a host-RAM cap via the launcher's real lever — docker
                // --memory (oci.rs), applied in BOTH direct and --accel-cdi modes
                // and landing in the container's cgroup v2 memory.max. CDI has
                // no memory-limit field, so the emitted spec carries no cgroup
                // rule (see cdi.rs). The old CLI-side cgroup write capped the
                // CLI's own process; removed.
                if mem > 0 {
                    out_line(format_args!(
                        "[accelrun] unified backend: budget enforced via docker --memory ({} bytes)",
                        mem
                    ));
                }
            }
            // fault check after selection
            if sys::detect(sys::Fault::ProbeFalseNegative, acc.backend.as_env()) {
                eprintln!(
                    "[accelrun] FAULT detected: {} -> {}",
                    sys::Fault::ProbeFalseNegative.description(),
                    sys::Fault::ProbeFalseNegative.mitigation()
                );
            }
            if args.cdi {
                let mounts = oci::attach_mounts(&acc);
                let header = if args.dry_run {
                    format!(
                        "[accelrun] mode=cdi (dry-run): backend={} — vendor-neutral publication only (direct mode is the compute attach path)",
                        acc.backend.as_env()
                    )
                } else {
                    format!(
                        "[accelrun] mode=cdi: backend={} — vendor-neutral publication only (direct mode is the compute attach path)",
                        acc.backend.as_env()
                    )
                };
                out_line(format_args!("{}", header));
                if mounts.is_empty() {
                    out_line(format_args!("[accelrun] attach hint: no host driver mounts (image-borne userspace)"));
                } else {
                    out_line(format_args!("[accelrun] attach hint (mounts a consumer must add for compute):"));
                    for (host, container) in &mounts {
                        out_line(format_args!("  {} -> {}", host, container));
                    }
                }
                if args.dry_run {
                    out_line(format_args!(
                        "[accelrun] mode=cdi (dry-run): would install accel.local/gpu to /var/run/cdi (fallback /etc/cdi)"
                    ));
                } else {
                    let installed = cdi::install_cdi_spec(&acc, mem)?;
                    out_line(format_args!(
                        "[accelrun] mode=cdi: spec installed at {} (Docker>=28.2; may need a daemon reload)",
                        installed.display()
                    ));
                    let manifest = {
                        let mut s = mounts
                            .iter()
                            .map(|(h, c)| format!("{}\t{}", h, c))
                            .collect::<Vec<_>>()
                            .join("\n");
                        if !s.is_empty() {
                            s.push('\n');
                        }
                        s
                    };
                    let hints_path = std::path::Path::new("/tmp/accelrun-cdi/mount-hints.txt");
                    if let Err(e) = cdi::write_file_no_follow(hints_path, &manifest) {
                        eprintln!("[accelrun] warning: could not write mount-hints sidecar: {}", e);
                    }
                }
            } else {
                out_line(format_args!("[accelrun] mode=direct (env + --device injection)"));
            }
            if let Some(code) = oci::launch(&args, Some(&acc), mem)? {
                return Ok(code);
            }
            Ok(0)
        }
        "faults" => {
            if !rest.is_empty() {
                return Err(format!("faults takes no arguments (got '{}')", rest[0]));
            }
            for f in [
                sys::Fault::ProbeFalseNegative,
                sys::Fault::UnifiedHostOOM,
                sys::Fault::VramOvercommit,
                sys::Fault::BackendCrashMidRun,
                sys::Fault::NumericDrift,
            ] {
                out_line(format_args!("- {:?}\n    {}\n    mitigation: {}", f, f.description(), f.mitigation()));
            }
            Ok(0)
        }
        _ => unreachable!(),
    }
}
