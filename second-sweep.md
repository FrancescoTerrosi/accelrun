# accelrun — second sweep

> Follow-up review after the first `code-review-v0.1.1.md` pass and the
> CDI fixes that landed in the working tree. This file is intentionally
> **not** a replacement for the first review: it records what changed, what
> the fixes got right, and what the first sweep missed.

- **Baseline:** current working tree (uncommitted changes included):
  `cdiVersion: "0.6.0"`, `--device accel.local/gpu=gpu0` (no `cdi:` prefix),
  `clean.sh` matching `HostConfig.DeviceRequests`, docs stating
  Docker ≥ 28.2 / 25.0–28.1 + `features.cdi`.
- **Shipped binary:** `accelrun-v0.1.1-x86_64` predates the source fixes and
  is used only for unchanged behaviors (probe/parser/CLI/dry-run).
- **Environment caveat:** no cargo/rustc and no Docker daemon on this host.
  Updated Rust source was reviewed statically; shell paths were simulated;
  upstream Docker/CDI behavior was checked against moby, cdi-go, and
  docker/cli sources.
- **Snapshot status:** base commit `4d2d9f4`; working tree only (no release
  commit). Modified files at snapshot time:
  `README.md`, `clean.sh`, `docs/decisions.md`, `docs/runbook.md`,
  `docs/vision.md`, `src/cdi.rs`, `src/main.rs`, `src/oci.rs`.
  The tree was re-checked at 2026-11-28 22:05 UTC and was unchanged from the
  first write of this file. **If further edits are still in flight, re-run
  this sweep against the final tree before acting on the “remaining” list.**

## Summary

| ID | Sev | Area | Finding |
|----|-----|------|---------|
| S1 | **Med** | `custom.rs` + `select.rs` | Inline-comment `mem_gib` becomes `0`; the 0-byte custom probe can **win selection over CPU** (tier-2 short accelerator beats CPU-meeting). |
| S2 | **Low/Med** | `specs/probes.toml.example` | Example uses `//` comments; that is **not valid TOML** (`#` is). |
| S3 | **Med** | `build.sh` | Release block is not failure-safe: `cp`/`sha256sum` failures still print success and exit 0. |
| S4 | **Med** | `sys.rs` | `ProbeFalseNegative` hook does not try `/usr/lib/wsl/lib/nvidia-smi`, unlike the probe; WSL false-negative can remain silent. |
| S5 | **Med/Low** | `nvidia.rs` | Node evidence is discarded on **any** smi query/parse failure, not just missing smi (e.g. `memory.total = [N/A]`). |
| S6 | **Med/Low** | `main.rs` | `--dry-run` still writes `/tmp/accelrun-cdi/accel.json`; dry-run can fail if `/tmp` is unwritable. Docs still claim side-effect-free. |
| S7 | **Low** | `cdi.rs` | Predictable `/tmp/accelrun-cdi` path under `sudo --cdi` is a symlink/hardening hazard. |
| S8 | **Low** | `clean.sh` | Legacy cgroup cleanup claims “deepest first” but plain `find` is parent-first; nested dirs remain. |
| S9 | **Low** | `build.sh` | `--release` / `--tag` without a value crashes with `$2: unbound variable` instead of usage. |
| S10 | **Low** | CLI/parser | Empty `--image=`, `--volume=`, `--env=` are accepted; `probe`/`faults` ignore extra args; no `--help` path. |
| S11 | **Low** | `oci.rs` | `nvidia_toolkit_present()` misses `/usr/local/bin` or PATH-only `nvidia-container-runtime` installs. |
| S12 | **Low** | `amd.rs` | Hybrid AMD+Intel hosts pass **all** `renderD*` nodes, including non-AMD nodes. |
| S13 | **Low** | `cdi.rs` | JSON escaping handles `\`/`"`, not control characters/newlines in device or accelerator names. |
| S14 | **Low** | `custom.rs` | No validation for empty `id`, empty `device_glob`, or missing/zero `mem_gib`; blank/garbage accelerators are possible. |

## Fixes present in this snapshot

These are working-tree edits (uncommitted), not a release state. They are
correct in the snapshot below; re-verify after the changes are finalized and
committed.

- **`cdiVersion: "0.6.0"`** — accepted by cdi-go v0.6.2 (Docker 25/26),
  v0.7.x (Docker 26.1 and 27.0–27.3), and v0.8.0+ (Docker 27.4+ and 28+).
  Docker 25/26 reject `0.8.0`, so this is the right compatibility floor.
- **`--device accel.local/gpu=gpu0`** — matches Docker's documented CDI
  syntax (`vendor.com/class=device-name`). The previous `cdi:` prefix was
  invalid Docker CLI input.
- **`clean.sh` `HostConfig.DeviceRequests`** — correct field. docker/cli
  v25–v28.2 converts qualified `--device` values into
  `container.DeviceRequest{Driver: "cdi", DeviceIDs: [...]}` and stores them
  in `HostConfig.DeviceRequests`; `HostConfig.Devices` is raw device paths
  only.
- **Docs `Docker ≥ 28.2` / `25.0–28.1 + features.cdi`** — correct per the
  Docker 28.2.0 release notes and moby v28.2.0 source. Docker's own docs
  currently say 28.3.0; that is an upstream docs inconsistency.

## New findings

### S1. Malformed custom probe can outrank CPU

**Location:** `src/probe/custom.rs:36-44`, `src/select.rs:55-72`.

Inline comments are legal TOML. `mem_gib = 16 # note` is parsed by
`v.parse().unwrap_or(0)`, so the probe becomes a **0-byte** accelerator.
`select` returns any accelerator in the “short” tier before a CPU that meets
the budget. Reproduced with a matching glob:

```console
custom   bad-mem    mem=             0 BW=    500 GB/s ...
cpu      CPU x4     mem=   33402335232 BW=     50 GB/s ...
# run --mem 1Gi:
[accelrun] WARNING: no backend met the 1073741824-byte budget;
degraded to backend=custom (0 bytes)
```

This is A3's worst consequence: the malformed extension point does not just
disappear, it can launch the wrong backend. Fix by rejecting/skipping custom
probes with `mem_gib == 0`, empty `id`, or empty `device_glob`; optionally
make `select` treat zero-memory accelerators as invalid.

### S2. `specs/probes.toml.example` is not valid TOML

**Location:** `specs/probes.toml.example:1-2`.

The file starts with `// Example probes.toml ...`. TOML comments are `#`,
not `//`. The hand parser ignores these lines accidentally because they
contain no `=`, but any real TOML parser rejects the example:

```console
$ python3 -c 'import tomllib; tomllib.load(open("specs/probes.toml.example","rb"))'
TOMLDecodeError: Invalid statement (at line 1, column 1)
```

Replace with `#` comments.

### S3. `build.sh --release` failures are non-fatal

**Location:** `build.sh:150-160`.

There is no `set -e` in the release block. If `cp` fails (missing source,
permissions, full disk), `sha256sum` also fails, but the script still prints
`wrote $rel_bin` and `checksum appended` and exits 0. Simulated:

```text
cp: cannot stat ...: No such file or directory
  wrote accelrun-v0.1.1-x86_64
  checksum appended to SHA256SUMS (commit it with the release)
sim exit=0
```

Fix with `set -e` around the release block, or explicit `|| exit 1` on
`cp`/`sha256sum`/`mv`. This compounds A2 (the `grep`/`mv` upsert bug).

### S4. Fault hook misses the WSL smi path

**Location:** `src/sys.rs:79-87` vs `src/probe/nvidia.rs:10-18`.

`NvidiaProbe::smi()` tries `/usr/lib/wsl/lib/nvidia-smi` before PATH.
`sys::detect(ProbeFalseNegative)` only runs `Command::new("nvidia-smi")`.
On a WSL host where the Windows driver's smi is not on PATH, the probe can
detect (or fail to detect) the GPU while the fault hook sees nothing.

Fix by sharing the smi-resolution helper, or adding the WSL path to the hook.

### S5. NVIDIA probe drops node evidence on query parse failure

**Location:** `src/probe/nvidia.rs:62-70`.

The presence check accepts numbered nodes or `nvidia-smi -L`, but the query
step still does:

```rust
let out = smi(&["--query-gpu=name,memory.total", ...])?;
...
let mem_mib: u64 = it.next()?.parse().ok()?;
```

Any query failure or parse failure returns `None`. Reproduced with a stub
that returns `GPU 0: Stub GPU` for `-L` but `Stub GPU, [N/A]` for the query:
the probe emitted only `cpu` (the FAULT line fired because `-L` worked).
On hosts where the query returns `[N/A]` (MIG/partial drivers) or permission
errors, the node evidence is lost.

### S6. `--dry-run` still writes `/tmp/accelrun-cdi`

**Location:** `src/main.rs:103-105`.

`write_cdi_spec()` runs before any dry-run branch, so both
`--cdi --dry-run` and plain `--dry-run` create
`/tmp/accelrun-cdi/accel.json`. Reproduced with the shipped binary. This is
the first review's B3 and remains open. It also means a dry-run can fail
before printing argv if `/tmp` is unwritable.

Docs still claim side-effect-free at
`docs/cdi-mount-hint-plan.md:4` and `docs/decisions.md:283-284`.

Fix: gate the `/tmp` write on `!args.dry_run` (or print a preview path
without writing), and update the plan/decisions wording.

### S7. Predictable `/tmp/accelrun-cdi` under `sudo --cdi`

**Location:** `src/cdi.rs:20-54`, `src/main.rs:103-105,171`.

`sudo accelrun run --cdi` writes to a fixed, user-controlled directory before
installing the daemon spec. A local user can pre-create
`/tmp/accelrun-cdi` as a symlink; `create_dir_all` follows an existing
directory symlink and `fs::write` follows the final path. Impact is limited
(no code execution; filenames are `accel.json` / `mount-hints.txt`), but it
is avoidable root file creation outside `/tmp`.

Harden with a private temp dir, ownership/permission checks, or
`O_NOFOLLOW`-style open.

### S8. `clean.sh` nested-cgroup removal is not deepest-first

**Location:** `clean.sh:363-365`.

```sh
find /sys/fs/cgroup/accelrun -mindepth 1 -type d -print0 | \
  while IFS= read -r -d '' d; do rmdir "$d" 2>/dev/null; done
```

Plain `find` visits parents before children. Simulated with
`accelrun/a/b`: `rmdir .../a` failed (child existed), `rmdir .../a/b`
succeeded, `.../a` remained. Use `find -depth` or reverse-sort the paths
before `rmdir`. Legacy-only (pre-2026-11 builds), but the comment claims
“deepest first.”

### S9. `build.sh` missing option values

**Location:** `build.sh:41-44`.

`--release`/`--tag` do `$2` under `set -u`. `./build.sh --release` exits 1
with `./build.sh: line 41: $2: unbound variable` instead of usage/error text.
Validate the next argument and print usage.

## Minor nits / hardening

- **S10:** `--image=`, `--volume=`, `--env=`, `--name=` accept empty values
  and pass them to Docker. `accelrun probe extra` and `accelrun faults extra`
  ignore the extra args; `--help` is treated as an unknown flag.
- **S11:** `nvidia_toolkit_present()` checks `nvidia-ctk` in PATH and
  `/usr/bin/nvidia-container-runtime`; a toolkit at `/usr/local/bin` or a
  PATH-only `nvidia-container-runtime` is missed.
- **S12:** `AmdProbe` appends every `/dev/dri/renderD*` node; on hybrid
  AMD+Intel hosts this injects non-AMD render nodes too.
- **S13:** `cdi.rs::esc` escapes `\` and `"` but not newlines/control
  characters; unusual device or accelerator names could emit invalid JSON.
- **S14:** `custom.rs` does not reject empty `id`, empty `device_glob`, or
  zero `mem_gib`. Reproduced a blank-named `custom` accelerator with 0 bytes.
- **`clean.sh --all`:** `path_dirs=($PATH "$HOME/.local/bin")` is
  word-split; PATH entries with spaces break. `$HOME` is unset under
  `set -u` if the caller unsets it.
- **Docs drift:** `docs/cdi-mount-hint-plan.md:77` says “Not changing the
  spec’s … `cdiVersion`” but the code now changes it to `0.6.0`.
  `docs/runbook.md:281` still describes cleanup as ACCEL_* env only; the
  script now also matches `HostConfig.DeviceRequests`.

## Remaining first-review items

Still open in the snapshot below (status is provisional if edits are still in
flight):

- **A1** — nodes present + smi missing → silent CPU. S4/S5 are additional
  blind spots.
- **A2** — `SHA256SUMS` duplicate/stale upsert bug. S3 is the related
  release-failure hazard.
- **A3** — inline comments corrupt custom probes. S1/S2 show worse
  consequences.
- **A4** — SIGPIPE panic on piped output.
- **B3** — dry-run side effect. S6/S7.
- **C1–C4** — x86_64-only mount logic, `/dev/nvidia-uvm` race, swallowed
  container exit code, `--mem` footguns.
- **D1–D4** — Apple/Metal comment, gemmini stale references, sota CDI
  version, README/license/`SHA256SUMS` cleanup.

## Corrections to the first review artifact

These are about `code-review-v0.1.1.md` itself, not the code:

- “unknown-flag … errors quote the full expected syntax” is false; only the
  stray-positional branch does.
- “both [smoke tests] correctly labeled hypothesis-tier/unrun” is false:
  `gpu-smoke.py` is the production-verified NVIDIA test; only
  `amd-smoke.py` is explicitly unrun.
- “unit tests … including the 4-GiB carve-out boundary” is an overstatement:
  tests cover 2 GiB and 8 GiB, not exactly 4 GiB.
- A5's suggested fix (`HostConfig.Devices`) was wrong; the correct field is
  `HostConfig.DeviceRequests`. The current working tree already uses it.
- The first sweep missed the invalid `cdi:` prefix; the current tree fixes it.

## Verification log

- `bash -n build.sh clean.sh` — syntax OK.
- `python3 tomllib` on `specs/probes.toml.example` — TOMLDecodeError.
- `./build.sh --release` — `$2: unbound variable`.
- Release-block simulation with missing `accelrun` — success messages/exit 0.
- Nested-directory `find`/`rmdir` simulation — parent remains.
- Shipped binary:
  - custom probe `mem_gib = 16 # inline comment` → `mem=0`, selected over CPU;
  - stub smi `-L` OK + query `[N/A]` → only `cpu` + FAULT line;
  - `--cdi --dry-run` → created `/tmp/accelrun-cdi/accel.json`;
  - `--image=` / `--volume=` → malformed dry-run argv, exit 0;
  - `probe extra` / `faults extra` → exit 0, extra args ignored.
- Upstream checks:
  - moby v25.0.0/v26.0.0 cdi v0.6.2/specs-go v0.6.0; v26.1 and v27.0–27.3
    v0.7.x; v27.4.0+ and v28.0 v0.8.0.
  - cdi-go v0.6.2 `validSpecVersions` accepts only through v0.6.0.
  - docker/cli v25–v28.2 stores qualified CDI names in
    `HostConfig.DeviceRequests`.
  - Docker 28.2.0 release notes: CDI enabled by default.

## Revision history

- **v1 — 2026-11-28 21:42 UTC:** first second-sweep write against the
  in-progress working tree.
- **v2 — 2026-11-28 22:05 UTC:** re-checked tree; no additional changes
  detected. Added explicit snapshot status, marked the applied CDI fixes as
  working-tree (uncommitted) changes, and marked the remaining list as
  provisional pending finalization.
