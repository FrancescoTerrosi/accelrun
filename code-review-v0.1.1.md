# accelrun v0.1.1 — code review sweep

> Code-review artifact for the v0.1.1 release. **Not git-ignored** (unlike
> TODO.md) — decide before committing whether this stays private or becomes
> part of the record. Findings below are severity-ordered; every "Confirmed"
> item was reproduced on this host or verified against an upstream source.

- **Scope:** all of `src/` (5 modules + 5 probes), `cdi.rs`, `oci.rs`, `select.rs`,
  `sys.rs`, `main.rs`; `build.sh`, `clean.sh`, `Dockerfile`, `.dockerignore`;
  `tests/gpu-smoke.py`, `tests/amd-smoke.py`; `specs/probes.toml.example`;
  README, runbook, vision, decisions, releasing, sota-gaps, cdi-mount-hint-plan,
  gemmini-case-study-plan; CITATION.cff, SHA256SUMS, licenses.
- **Method:** read everything; exercised the shipped binary
  (`accelrun-v0.1.1-x86_64`, SHA256 verified against `SHA256SUMS`) end-to-end:
  probe/faults/parse edge cases/dry-runs (direct + CDI)/synthetic custom-probe
  TOMLs/stubbed `nvidia-smi` for both NVIDIA fallback paths; verified the
  build.sh checksum-upsert logic by simulation; checked Docker/CDI claims
  against upstream sources (cdi-go spec-version validation, docker/cli#3864
  maintainer discussion, current Docker CDI docs).
- **Environment caveat:** no Docker daemon and no AMD/WSL hardware on the
  review host, so container-runtime behavior (B1, B2, A5) is verified from
  upstream sources and code reading, not locally executed.

## Summary

| ID | Sev | Area | Finding |
|----|-----|------|---------|
| A1 | **High** | `probe/nvidia.rs` | nodes present + smi missing → **silent** CPU fallback; fault hook structurally blind to it |
| A2 | **High** | `build.sh` | SHA256SUMS upsert leaves duplicate+stale hash when the file holds only the rebuilt version |
| B1 | **Med** | `cdi.rs` | `cdiVersion: "0.8.0"` fails to load on the very daemons the docs claim to support |
| B2 | **Med** | docs | daemon CDI feature-flag (pre-28.3) absent from every "Docker ≥ 25" claim |
| A5 | **Med** | `clean.sh` | `--cdi`-launched containers are never matched (CDI env is not in `.Config.Env`) |
| A3 | **Med** | `probe/custom.rs` | inline comments (legal TOML) silently corrupt/disable probes |
| C1 | **Med** | `oci.rs` | x86_64-only mount logic, undocumented; aarch64 "supported" by build.sh naming |
| D1 | **Med** | `apple.rs` vs sota-gaps | stale comment claims Docker Desktop's VM exposes Metal — the evidence doc says the opposite |
| C2 | **Low** | `oci.rs` | `/dev/nvidia-uvm` on-demand race (first-ever CUDA use inside the container) |
| C3 | **Low** | `main.rs` | container exit code swallowed to exit 2 |
| A4 | **Low** | all | SIGPIPE panic on `probe | head` |
| B3 | **Low** | `main.rs` vs plan doc | `--dry-run` writes the CDI spec (side effect) — contradicts the plan's "no side effects" |
| D2 | **Low** | gemmini plan | C2 "current evidence" cites removed code paths (`sys.rs`, `cdi.rs`) |
| D3 | **Low** | sota-gaps | "current main = v1.1.0" contradicts decisions.md's v1.2.0 reference |
| D4 | **Low** | misc | "~506 KB" vs actual 526,224 B; Apache license appendix placeholder; clean.sh deletes committed SHA256SUMS |
| C4 | **Info** | misc | `--mem` footguns (`16` = 16 bytes; `4Mi` → docker 6 MB floor); dead-but-documented UnifiedHostOOM hook; non-UTF-8 argv panic |

---

## A. Confirmed bugs (reproduced)

### A1. NVIDIA probe: node evidence discarded when `nvidia-smi` is missing → silent CPU

**Location:** `src/probe/nvidia.rs:69` (`detect()`), interacting with `src/sys.rs:79` (fault hook).

`detect()` first proves presence with the right hierarchy — numbered nodes beat
smi output — and then throws that evidence away at the query step:

```rust
if gpus.is_empty() && !smi_lists_gpu {      // nodes present + smi absent: passes
    return None;
}
...
let out = smi(&[
    "--query-gpu=name,memory.total", ...    // nvidia-smi absent -> None
])?;                                        // <-- whole probe returns None
```

On a host with a loaded driver and `/dev/nvidia*` nodes but no working
`nvidia-smi` (minimal/headless driver installs; broken/partial driver
userspace), `NvidiaProbe` reports **nothing** → CPU is selected with **no
warning at all**. Worse, this is the one false-negative your own FMEA hook
cannot catch: `sys::detect(ProbeFalseNegative, "cpu")` re-checks presence via
`nvidia-smi -L` and `/dev/kfd` only (`src/sys.rs:79-83`) — it never looks for
numbered nodes, so the case where the evidence is *strongest* is the one case
that stays silent. That is precisely the fault the registry names:
"GPU present but not detected → silently ran on CPU".

The sibling case (smi `-L` works, `--query-gpu` fails) behaves correctly —
verified with a stub `nvidia-smi`: CPU selected **and** the FAULT line fires
loudly. The no-smi-at-all case (nodes present) fires nothing.

**Repro (reasoned from code; nodes can't be created without root):** on any
host with `ls /dev/nvidia*` populated, `# mv $(which nvidia-smi) /tmp/` then
`accelrun probe` → no `nvidia` line; `accelrun run --mem 8Gi ... --dry-run`
→ CPU argv, no warning, no fault.

**Suggested fix:** if `gpus` is non-empty and the smi query fails, still emit
an accelerator (name from sysfs `product_name` or "NVIDIA GPU (nodes, smi
absent)", mem from a conservative default, `mem_bandwidth_gbps` heuristic) and
warn; alternatively make the fault hook check `glob_dev("/dev/nvidia[0-9]*")`
too — the probe and the hook should share presence sources (the sys.rs comment
already claims they "mirror the probes"; they don't for this case).

### A2. `build.sh`: SHA256SUMS upsert creates duplicate + stale hash entries

**Location:** `build.sh:155-158` (release artifacts section).

```bash
if [ -f "$repo_dir/SHA256SUMS" ]; then
  grep -vF "  $rel_bin" "$repo_dir/SHA256SUMS" > "$repo_dir/SHA256SUMS.tmp" \
    && mv "$repo_dir/SHA256SUMS.tmp" "$repo_dir/SHA256SUMS"
fi
sha256sum "$rel_bin" >> "$repo_dir/SHA256SUMS"
```

`grep -v` exits **1 when it selects zero lines** — which is exactly what
happens when the file contains only the line being dropped. The `&&`-gated
`mv` is then skipped, the append runs anyway, and the result is two entries
for the same version (stale hash + fresh hash). This defeats the stated
purpose ("so a rebuild can't leave a duplicate or a stale hash") **in the
repo's current state**: `SHA256SUMS` holds exactly one line, for v0.1.1.
Re-running `./build.sh --release v0.1.1` today produces a corrupted record.

**Verified by simulation** with the real one-line file: `grep` exit=1, tmp
file empty, original line survives, append produces the duplicate.

**Fix:** make the `mv` unconditional (`grep -vF ... > tmp; mv tmp file;` with
`|| true` semantics), e.g.:

```bash
{ grep -vF "  $rel_bin" "$repo_dir/SHA256SUMS" 2>/dev/null || true; } \
  > "$repo_dir/SHA256SUMS.tmp" && mv "$repo_dir/SHA256SUMS.tmp" "$repo_dir/SHA256SUMS"
```

### A3. `custom.rs` TOML subset: inline comments silently corrupt probes

**Location:** `src/probe/custom.rs:31-33` (`parse_probes`).

`v.trim().trim_matches('"')` never strips a trailing `# comment`, and inline
comments are legal TOML. Verified with the shipped binary:

```toml
[[probe]]
id = "inline-comment-test"
device_glob = "/tmp/x/nvidia[0-9]*"   # inline comment (legal TOML)
mem_gib = 16 # note
unified = false
```

- `device_glob` becomes `/tmp/x/nvidia[0-9]*" # inline comment` → matches
  nothing → **the probe silently disappears from `probe` output** (no error);
- `mem_gib = 16 # note` → `unwrap_or(0)` → **0 bytes**, silently;
- `unified = true # note` → `v != "true"` → **false**, silently.

Since `probes.toml` is the zero-recompile extension point, silent corruption
here is the worst failure mode. Either strip ` #` outside quotes (values are
always quoted except numbers/bools — a simple `split(" #")`-style guard is
enough for this subset), or document "no inline comments, full-line comments
only" in README + `specs/probes.toml.example`.

### A4. SIGPIPE panic on any piped short read

**Location:** all `println!` paths (`main.rs` probe/run/faults).

`accelrun probe | head` → `thread 'main' panicked ... failed printing to
stdout: Broken pipe (os error 32)` (verified). Rust ignores SIGPIPE by
default, so every `probe | less`, `probe | grep -q ...`, or any early-terminating
pipe panics. Zero-dependency-friendly fixes: catch the io error and exit
quietly, or (Linux) restore default SIGPIPE handling via a tiny `unsafe`
`libc::signal(SIGPIPE, SIG_DFL)` equivalent using `std::os::unix` — or
document it. Low severity, but it looks alarming in operator workflows.

### A5. `clean.sh` will not match `--cdi`-launched containers

**Location:** `clean.sh:201-204` (container matching loop).

The comment claims: *"the ACCEL_* contract reaches Container Env in BOTH modes
(direct: -e; cdi: containerEdits.env applied by docker)"* — but CDI edits are
applied to the container's **OCI spec**, not to Docker's container config.
`docker inspect --format '{{json .Config.Env}}'` (what the script greps) does
**not** include CDI-injected env. This was called out explicitly during the
Docker CDI feature review (docker/cli#3864, corhere: "docker container inspect
output would not reflect the injected bind mounts, environment variables,
etc."), and the merged engine implementation injects at OCI-spec time.

Net effect: every `accelrun run --cdi` container (e.g. the ollama recipe in
CDI mode) escapes the evidence-based cleanup unless it happens to be built
from the `accelrun:*` image. The env *does* reach the container process —
only the *matching key* is wrong.

**Fix:** also match on `HostConfig.Devices` entries beginning with
`cdi:accel.local/gpu` (the CLI `--device cdi:...` argument *is* recorded
there), and correct the comment.

---

## B. Docker/CDI interop risks (will surface in the pending `--cdi` hardware session)

### B1. `cdiVersion: "0.8.0"` is rejected by the daemons the docs claim to support

**Location:** `src/cdi.rs:34`.

The CDI Go parser validates `cdiVersion` against its built-in version table and
**fails to load specs with unknown versions** (`invalid version "x.y.z"`,
per `specs-go/version.go`'s `validSpecVersions`). A spec declaring `0.8.0`:

- loads on cdi-go ≥ v0.8.0 (so Docker 28.x-era daemons — fine);
- **fails to load on cdi-go < v0.8.0** — the parsers Docker 25/26 shipped.

So the README/runbook claim "`--cdi` ... requires Docker ≥ 25 to resolve it"
is wrong in practice: on a Docker 25/26 host the spec is silently ignored at
scan time and `--device cdi:accel.local/gpu=gpu0` fails with "unknown device"
even after install + reload. The emitted spec uses only `env` + `deviceNodes`,
whose *minimum required* version is v0.3.0 — declaring `0.8.0` buys nothing
and costs compatibility. The ecosystem default (and what nvidia-ctk's own
generated specs use) is `0.6.0`.

**Fix:** emit `"cdiVersion": "0.6.0"` (loads on every cdi-go release Docker
ever shipped from v0.6.0 onward), or keep 0.8.0 and correct the stated
requirement to "Docker ≥ 27/28-era cdi-go". Given `--cdi` is explicitly the
demonstration surface, maximum-compat `0.6.0` seems the better story.

### B2. The daemon CDI feature flag is missing from every doc

**Location:** README (launch-modes table), runbook TL;DR table.

Current Docker documentation: CDI "is enabled by default since Docker Engine
**28.3.0**"; on 25.0–28.2 it must be enabled via the daemon feature gate
(`daemon.json`: `"features": {"cdi": true}`). Neither README nor runbook
mentions the flag — they say only "Docker ≥ 25 ... may need a daemon reload".
A verification session on a 27.x daemon would fail with the daemon silently
unaware of CDI. State it explicitly (either "Docker ≥ 28.3" or "+ enable the
CDI feature flag on older engines").

### B3. `--dry-run` is not side-effect-free (plan-doc contradiction)

**Location:** `src/main.rs:104` vs `docs/cdi-mount-hint-plan.md` §3.2/§5.

`main.rs` writes `/tmp/accelrun-cdi/accel.json` **before** any dry-run branch,
so `--cdi --dry-run` (and plain `--dry-run`) does write a file. The plan doc
says the dry-run pair "performs neither (no side effects)" and its verification
step 3 expects only "does not create `/var/run/cdi/accel.json`" (which *is*
true). The runbook/clean.sh wording ("spec written by EVERY `accelrun run`")
is accurate — so the plan doc is the outlier. Either fix the plan wording or
gate the `/tmp` write on `!args.dry_run`.

---

## C. Logic flaws / robustness

### C1. x86_64-only mount logic, silently

**Location:** `src/oci.rs` `attach_mounts()` (NVIDIA + AMD arms).

Mirror dir `/usr/lib/x86_64-linux-gnu` and the libdir list
(`/usr/lib/x86_64-linux-gnu`, `/usr/lib64`, `/lib/x86_64-linux-gnu`,
`/opt/rocm/lib`) are hardcoded; `build.sh` will happily name release artifacts
`aarch64` and the Dockerfile builds whatever host arch it runs on. On an
arm64 host with NVIDIA (Jetson/GH200-class — a genuine toolkit-free target)
the attach argv is wrong (no aarch64-multiarch mirror; wrong libdirs). Not
covered by any Known-gap entry. Either fix (derive multiarch from
`std::env::consts::ARCH` + host triple, or at least probe for
`/usr/lib/aarch64-linux-gnu`) or document "attach paths are x86_64-only;
arm64 hosts are probe-only" in the runbook Known gaps.

### C2. `/dev/nvidia-uvm` on-demand race

**Location:** `src/oci.rs` `launch()` control-node loop; runbook "Host
requirements" documents the cause.

`nvidia-uvm` is created on demand at *first CUDA use*; `launch()` passes it
only if it exists at argv time. If the host has never run CUDA, the first CUDA
context may be attempted *inside* the accelrun container — where no udev runs
and the workload cannot mknod it. Presents as an in-container CUDA failure on
a host that "looks fine" per `ls /dev/nvidia*` (nvidia0 + nvidiactl present).
The host-requirements checklist covers it implicitly; an explicit failure-map
row ("uvm missing → run any CUDA call on the host once, or load
nvidia_uvm") would close the loop. Consider also stat-ing for
`/dev/nvidia-modeset`/uvm in diagnostics output to make the gap visible.

### C3. Container exit code is swallowed

**Location:** `src/main.rs` error path (`container exited with N` → exit 2).

`launch()` maps any non-zero container status to accelrun exit code 2. CI
wrappers and scripts (gpu-smoke's `die()` paths) lose the workload's exit
code; `accelrun run ... -- python3 x.py; echo $?` reports 2 regardless of
whether the workload exited 1 or 201. Consider returning the container's exit
status as accelrun's own (docker-CLI-like behavior), keeping 2 for
accelrun-side errors.

### C4. Minor robustness nits

- `--mem` footguns, documented but silent: `--mem 16` = **16 bytes** (a
  `--mem 16` without unit is almost certainly a typo for `16Gi` — a
  "did you mean" guard costs one line); `--mem 4Mi` on a unified backend
  becomes `docker --memory 4194304` → confusing docker "minimum 6MB" error
  attributed to docker rather than accelrun. `--mem 0` on unified = `--memory 0`
  (= no cap; harmless but surprising).
- `std::env::args()` **panics** on non-UTF-8 argv (vs `args_os`); the
  hand-rolled CLI is otherwise careful about clean errors.
- `sys.rs`: `detect(UnifiedHostOOM)` / `host_oom_kills()` are implemented but
  never called — consistent with "one live hook" (vision.md), but a comment
  saying "wired for future use / deliberately dormant" would prevent a future
  reviewer from calling it dead code.
- AMD probe edge: `/dev/kfd` present with **no amdgpu cards** yields a
  fabricated 16 GiB "AMD GPU/APU (amdgpu)" accelerator (rocm-smi fallback →
  16 GiB default) that outranks CPU; in-container compute then fails. Rare
  (kfd without amdgpu), but a `best.is_none()` → return `None` would be more
  honest.
- NVIDIA multi-GPU hosts report the *first* GPU's name/mem but pass *all*
  nodes (documented as whole-host passthrough; fine, just noting it was
  checked and matches docs).

---

## D. Doc inconsistencies

### D1. `apple.rs` header comment contradicts `sota-gaps.md`

**Location:** `src/probe/apple.rs:2-4` vs `docs/sota-gaps.md` Gap 2 [5].

apple.rs: *"Under Docker Desktop the Linux VM exposes Metal via the paravirtual
GPU stack, so we only set env and let the runtime handle device plumbing."*
sota-gaps [5] documents the opposite: Apple container GPU passthrough is
unsupported, ParavirtualizedGraphics is not a security boundary, "the same
applies to Docker Desktop's Linux VM", and MLX cannot run in a Linux container.
The comment is stale (it describes the pre-evidence design assumption).

Beyond wording, this hides a design question the fault model cares about: a
macOS build emits `ACCEL_BACKEND=metal`, `devices: []` into a container that
can only compute on CPU — the Metal analog of ProbeFalseNegative ("backend
claims capability the container cannot deliver"). Options: an explicit warning
on metal selection ("device plumbing structurally absent — see sota-gaps"),
or mark the Metal accel as contract-only. Rewrite the comment either way.

### D2. gemmini plan cites removed code as current evidence

**Location:** `docs/gemmini-case-study-plan.md` §1, C2 row.

"Current evidence: code paths (`src/sys.rs`, `cdi.rs`, docker `--memory`)" —
both file references are stale after the 2026-11 model-conformance session:
sys.rs no longer writes any cgroup, and cdi.rs deliberately carries no memory
rule. The live lever is `oci.rs` (`--memory`). Update the row (it is the
"current evidence" column of a claims table, so it matters).

### D3. sota-gaps vs decisions: which CDI version is current?

**Location:** `docs/sota-gaps.md` ("CDI Specification v1.1.0, current main")
vs `docs/decisions.md` (deviceCgroupRules "added in v1.2.0").

One doc asserts current-main is v1.1.0 while another cites a v1.2.0 feature
as existing. Reconcile (the decisions.md v1.2.0 reference is correct per the
spec's release table; sota-gaps' "current main" line should be refreshed or
dated more precisely).

### D4. Small stuff

- README: "~506 KB" — the shipped v0.1.1 binary is **526,224 bytes**
  (514 KiB / 526 kB). Stale number from an earlier build; update or say ~0.5 MB.
- `LICENSE-APACHE` appendix still carries the template placeholder
  `[yyyy] [name of copyright owner]` (the releasing.md placeholder grep for
  `<owner>` will never catch it; LICENSE-MIT is filled in). Fill it in for
  v0.1.2.
- `clean.sh` offers to delete `SHA256SUMS` — a **committed** trust-anchor file.
  Regenerable via `build.sh --release`, and prompt-gated, but the prompt text
  should mention `git checkout SHA256SUMS` as the zero-cost restore path.
- (Checked, no action: the cdi.rs claim that `/var/run/cdi` is the
  highest-priority scan dir is **correct** — cdi-go gives later spec dirs
  higher priority and `DefaultSpecDirs = [/etc/cdi, /var/run/cdi]`.)

---

## E. Verified-correct (cross-check list)

Items verified so your own review can skip or diff against them:

- **Glob class parser** (five-bug-chain fix #1): empirically matches
  `nvidia0/1/10` (multi-digit), excludes `nvidia-uvm`, `nvidiaX`, bare
  `nvidia`; class-body loop re-derived — no off-by-one (loop exits at
  `i == close`; the `']'`-as-class-literal concern is unfounded). The
  `i >= 2` guard and range logic are correct.
- **Selection policy** (`select.rs`): meeting-tier > short-tier > CPU; loud
  degraded warning naming backend + gap; tier 1 beats tier 2 regardless of
  bandwidth; `--unified` doubles unified scores (verified: a small unified
  custom probe beat a large non-unified one and correctly gained
  `--memory`); CPU-short is degraded; tie-break by `mem_total` desc.
  Unit tests match the documented NV4ads scenario, including the 4-GiB
  carve-out boundary (`v < 4 GiB` → discrete).
- **CLI parser** (`oci.rs`): all `--flag=value` slice indices correct
  (counted each one); `--` semantics; flags after `--` pass through to cmd;
  `-d`/`--restart` correctly drop `--rm`; `--mem` suffix/overflow/negative
  errors; `--image=`/`--volume=`/`--publish=`/`--env=`/`--network=`/
  `--name=`/`--restart=` short forms; unknown-flag and stray-positional
  errors quote the full expected syntax.
- **Launch argv assembly**: CPU/backend-without-devices injects env only +
  `--memory` when unified; `--group-add` gids stat'd from nodes (verified
  with synthetic probes: non-zero gid added, zero skipped); NVIDIA/AMD
  mount dedup by container path; merge-usr canonicalize dedup; AMD multiarch
  mirror covers `/opt/rocm/lib` and `/usr/lib64` (identity bind + mirror);
  user `-e`/`-p`/`--name`/`--network` passthrough order.
- **WSL/restricted-namespace paths** (via synthetic accelerator + stub smi):
  probe emits `devices=[]` when smi lists a GPU but no nodes/dxg → launch
  errors with the intended toolkit remediation message; smi `-L`-works +
  query-fails → CPU **and** the FAULT line fires (the hook's good case).
- **CDI mode**: dry-run installs nothing and prints the hint/preview; real
  non-root `--cdi` fails with the intended sudo/copy remediation; spec JSON
  is well-formed (env array of `K=V` strings, `deviceNodes` with
  `permissions: rwm`); mount-hints sidecar path/format matches the plan;
  `kind`/`gpu0` naming matches every doc reference.
- **`env_for` contract**: `ACCEL_BACKEND/NAME/MEM_BYTES/UNIFIED/DEVICE`
  exactly as the README table states (verified in dry-run argv and spec).
- **Docs vs code spot-checks**: decisions.md "11/11 tests" = actual test
  count (5 select + 3 amd + 1 custom + 2 oci); runbook AMD ladder/NV4ads
  expectations match `select.rs` + the carve-out boundary; `TODO.md` is
  properly git-ignored and untracked; `deviceCgroupRules` "added in v1.2.0"
  (decisions.md) is accurate per the CDI release table; the cdi-mount-hint
  refactor claims ("no argv change") hold; SHA256SUMS hash matches the
  shipped binary; CITATION.cff version/date-released match the tag;
  `.dockerignore`/`.gitignore` inventories match the releasing checklist.
- **Smoke tests**: `gpu-smoke.py` PTX (`.target sm_60`, ISA 7.0) and CUDA
  attribute constants (75/76) and the `*_v2` discipline all check out;
  `amd-smoke.py` HIP signatures/kinds (H2D=1, D2H=2, hipMemGetInfo free-first
  arg order) check out — both correctly labeled hypothesis-tier/unrun.

## F. Suggested triage for v0.1.2

1. **A1** — the only finding that silently degrades real hardware runs; fix
   probe + hook presence sources together.
2. **A2** — one-line fix; it corrupts the trust anchor on the next rebuild.
3. **B1/B2** — both will be hit by the pending `--cdi` hardware session;
   fixing before it saves a false-negative verification result.
4. **A5** — cleanup gap; one extra match condition + comment correction.
5. **A3/D1** — extension-point robustness + the one stale comment that
   contradicts the evidence doc.
6. The rest (C1–C4, D2–D4, B3) are doc/guard-rail work suitable for a
   follow-up docs-only commit.
