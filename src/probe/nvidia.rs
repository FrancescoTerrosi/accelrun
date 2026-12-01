//! NVIDIA probe: /dev/nvidia* nodes + nvidia-smi query. No NVML linkage.
//! WSL2 hosts: /dev/dxg node + the Windows driver's /usr/lib/wsl/lib.

use super::*;
use std::path::Path;
use std::process::Command;

pub struct NvidiaProbe;

/// Run nvidia-smi, trying WSL's driver-mounted copy first: on WSL2 the
/// Windows driver ships nvidia-smi (and libcuda, ...) under
/// /usr/lib/wsl/lib, which non-Ubuntu distros often leave off PATH — a
/// PATH-only lookup silently degrades WSL hosts to the CPU backend.
pub(crate) fn smi(args: &[&str]) -> Option<std::process::Output> {
    for exe in ["/usr/lib/wsl/lib/nvidia-smi", "nvidia-smi"] {
        if let Ok(out) = Command::new(exe).args(args).output() {
            if out.status.success() {
                return Some(out);
            }
        }
    }
    None
}

impl Probe for NvidiaProbe {
    fn detect(&self) -> Option<Accelerator> {
        let gpus = glob_dev("/dev/nvidia[0-9]*");
        // WSL2 paravirt GPU: numbered /dev/nvidia* nodes NEVER exist there —
        // /dev/dxg is the only device node. A dxg alone proves nothing (it
        // is the vendor-neutral DirectCompute interface); the smi check
        // below must still confirm an NVIDIA GPU.
        let wsl_gpu = Path::new("/dev/dxg").exists();
        // Fallback: driver present (nvidia-smi lists a GPU) but no device
        // nodes visible (WSL, wrong namespace) — still detectable.
        let smi_lists_gpu = smi(&["-L"])
            .map(|o| String::from_utf8_lossy(&o.stdout).lines().any(|l| l.contains("GPU")))
            .unwrap_or(false);
        if gpus.is_empty() && !smi_lists_gpu {
            return None;
        }
        // Device list: numbered nodes + control nodes when present
        // (control nodes are needed for toolkit-free attach).
        // Control nodes ALONE are useless: NVML needs the numbered
        // /dev/nvidia[0-9]* nodes to enumerate devices. On hosts where the
        // driver works (smi fallback) but no numbered nodes are visible:
        //  - WSL2 (dxg present): attach the dxg node — launch() mounts
        //    /usr/lib/wsl/lib + LD_LIBRARY_PATH, the same shape as
        //    nvidia-container-toolkit's own WSL mode, still toolkit-free.
        //  - anything else (restricted namespace): keep devices EMPTY so
        //    launch() errors (no nodes to attach) instead of a broken
        //    raw-node injection ("No devices were found" in-container).
        let mut devices = gpus;
        if !devices.is_empty() {
            for extra in ["/dev/nvidiactl", "/dev/nvidia-uvm", "/dev/nvidia-uvm-tools"] {
                if Path::new(extra).exists() {
                    devices.push(extra.to_string());
                }
            }
        } else if wsl_gpu && smi_lists_gpu {
            devices.push("/dev/dxg".to_string());
        }
        let out = smi(&[
            "--query-gpu=name,memory.total",
            "--format=csv,noheader,nounits",
        ]);
        let mut parsed: Option<(String, u64)> = None;
        if let Some(o) = &out {
            let line = String::from_utf8_lossy(&o.stdout);
            if let Some(first) = line.lines().next() {
                let mut it = first.split(',').map(|s| s.trim());
                if let (Some(n), Some(m)) = (it.next(), it.next().and_then(|s| s.parse::<u64>().ok())) {
                    parsed = Some((n.to_string(), m * 1024 * 1024));
                }
            }
        }
        let (name, mem_total) = match parsed {
            Some(v) => v,
            // Query/parse failure must not discard node evidence (A1/S5):
            // numbered /dev/nvidia* nodes (or /dev/dxg on WSL) already proved
            // the GPU is present. Memory is unknown: use 0 so selection still
            // warns (degraded) instead of pretending a budget is met.
            None if !devices.is_empty() => (
                "NVIDIA GPU (nodes; smi query unavailable)".to_string(),
                0,
            ),
            None => return None,
        };
        Some(Accelerator {
            backend: Backend::Nvidia,
            name,
            mem_total,
            // HBM-class consumer card; exact value not critical for ranking.
            mem_bandwidth_gbps: 1000.0,
            devices,
            unified_with_host: false,
        })
    }
}

/// Human-readable diagnostics for `accelrun probe`.
pub fn diagnostics() -> Vec<String> {
    let nodes = glob_dev("/dev/nvidia[0-9]*");
    let smi_line = match smi(&["-L"]) {
        Some(o) => {
            let n = String::from_utf8_lossy(&o.stdout).lines().filter(|l| l.contains("GPU")).count();
            format!("nvidia-smi -L: OK, {} GPU(s)", n)
        }
        None => "nvidia-smi -L: not found or failed (tried PATH and /usr/lib/wsl/lib)".to_string(),
    };
    let mut out = vec![
        format!("/dev/nvidia[0-9]* nodes: {:?}", nodes),
        smi_line,
        format!("/dev/nvidia-uvm: {}", if Path::new("/dev/nvidia-uvm").exists() { "present" } else { "absent" }),
        format!("/dev/nvidia-modeset: {}", if Path::new("/dev/nvidia-modeset").exists() { "present" } else { "absent" }),
    ];
    if Path::new("/dev/dxg").exists() {
        out.push("/dev/dxg: present (WSL2) -> toolkit-free WSL attach".to_string());
    } else if nodes.is_empty() {
        out.push(
            "note: no device nodes visible -> cannot attach (faulty or restricted environment; accelrun does not use --gpus all)".to_string(),
        );
    }
    if !nodes.is_empty() && !Path::new("/dev/nvidia-uvm").exists() {
        out.push(
            "note: /dev/nvidia-uvm absent — it is created on first CUDA use; run any CUDA call on the host once before container CUDA".to_string(),
        );
    }
    out
}
