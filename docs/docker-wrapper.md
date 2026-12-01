# accelrun as a `docker run` wrapper — design notes

## Status: settled

This doc records the design of `accelrun run` as a transparent `docker run`
wrapper. The design is implemented in `src/oci.rs` (`parse_run` + `launch`).
Open items are listed at the bottom.

## Context

`accelrun` originally emitted its own narrow `docker run` invocation (`--mem`,
`--volume`, `--name`, `--network`, `-p`, `-e`, `--restart`, `--image`, `-- CMD`)
and injected the accelerator attach on top. Consumers like `olly` (the Ollama +
harness sandbox launcher) need to keep their own `docker run` flags — security
caps, cgroup limits, TTY — which that surface did not cover.

**Decision: accelrun wraps `docker run`.** It consumes only its own `--accel-*`
flags and forwards every other argument verbatim, prepending the accelerator
injection. It becomes the single entry point for `docker run` rather than a
competing launcher.

## Model

```
accelrun run [docker run flags...] [--accel-* flags...] IMAGE [-- CMD...]
```

- accelrun consumes only its own `--accel-*` flags.
- Every other argument — docker flags, the positional `IMAGE`, `--`, and
  `CMD` — forwards to `docker run` untouched.

## The `--accel-*` namespace

All accelrun-specific flags carry an `--accel-*` prefix. This avoids collision
with docker's flag surface (which churns across versions) and makes the parser
trivial: **any token starting with `--accel` is accelrun's; everything else
forwards verbatim.**

| Flag | Kind | Meaning |
|---|---|---|
| `--accel-mem SIZE` | value | accelerator memory budget (Gi/Mi/raw bytes); its presence triggers injection |
| `--accel-unified` | bool | prefer a unified-memory backend |
| `--accel-backend B` | value | force `nvidia` \| `amd` \| `metal` \| `custom` \| `cpu` |
| `--accel-strict` | bool | refuse graceful degradation (error instead of fallback) |
| `--accel-cdi` | bool | publish as a vendor-neutral CDI device instead of direct attach |
| `--accel-dry-run` | bool | print the exact docker argv instead of running it |

`--accel-mem` is the injection trigger: set → probe → select → inject; absent →
pure passthrough, no accelerator involvement.

## Passthrough rule

accelrun does **not** enumerate docker's flag surface. It knows its own small
flag set (above); any other `-x` / `--x` is forwarded verbatim. `--accel-*` is
recognized **only before `--`**: at `--` (and after), every token belongs to
docker's CMD and is forwarded untouched.

This is what makes the wrapper zero-dependency and forward-compatible: new
docker flags work without accelrun changes, and accelrun never needs a docker
arity table or a way to locate the positional image.

## Injection is prepended

accelrun prepends its injected options (`--device`, `-v`, `-e`, `--memory`)
before the passthrough args:

```
docker run <injected options> <user options> IMAGE CMD
```

docker accepts options in any order as long as they precede the positional
image, so accelrun never has to know where the image is. A side effect of
prepending: for flags where docker is last-wins (e.g. `-e`), the user's own
flags override accelrun's generated ones.

Collisions with the user's flags are handled two ways, per "louder is better":

- **identical duplicate** (`-e` same key+value, `-v` same source+target,
  `--device` same path) → accelrun silently skips its own copy (docker would
  otherwise error on a duplicate `-v`);
- **different value at the same spot** (e.g. `-e ACCEL_BACKEND=cpu` while
  accelrun attaches the GPU, or a `-v` mounting another source over a driver
  lib) → accelrun prints a loud warning naming the contradiction and lets the
  user's flag stand — their responsibility.

## `--` before CMD is optional (a disambiguator, not a requirement)

docker makes `--` optional (CMD is just everything after `IMAGE`); accelrun
matches that. accelrun cannot locate the positional image — doing so would
need a docker arity table — so `--` is the only boundary it can use for its
own flag scanning: everything before `--` is scanned for `--accel-*`, everything
after is CMD, forwarded verbatim.

Because `--` is optional, a CMD token that happens to look like `--accel-*`
(e.g. `python3 train.py --accel-strict`) is consumed as an accelrun flag unless
the user puts `--` before the CMD. This is the same disambiguation role docker's
own `--` plays for a leading-dash CMD — inherited, not invented. Rule: **use
`--` before any CMD containing a leading-dash / `--accel-*`-shaped token.**
Enforcing a hard `--` requirement is not feasible: to reject "CMD without `--`"
accelrun would have to know where the image is.

## Distinct concerns: `--accel-mem` vs docker `--memory`

- `--accel-mem`: accelerator memory budget — probe/select; VRAM hint on
  discrete backends, RAM cap (→ docker `--memory`) on unified backends.
- `--memory`: host RAM cap, passed through verbatim (docker semantics).

On unified backends accelrun maps `--accel-mem` → docker `--memory`; passing
both is contradictory, and accelrun errors (they are the same lever).

## `olly` integration (Ollama + harness sandbox)

`olly` swaps its final `docker run` for `accelrun run`, keeping all sandbox
flags (caps, limits, volumes, network, TTY) as passthrough and adding
`--accel-mem` (from `GPU_MEM` / `MEMORY`) when a GPU is requested. Graceful CPU
fallback when accelrun or a GPU is absent.

## Open items

- [x] Dedupe generated `--device` / `-v` / `--mount` / `-e` against the
      passthrough set — implemented in `build_run_argv` (`scan_user_flags` +
      `push_env` / `push_device` / `push_volume`). `-v`/`--mount` dedupe by
      container path (docker errors on duplicates); `-e` by key; `--device` by
      exact path.
- [x] Override warning ("louder is better"): a *different* user value at a
      colliding spot (`-e ACCEL_BACKEND=…`, or a `-v`/`--mount` source over a
      driver lib) prints a loud warning and lets the user's flag stand.
- [x] `--accel-mem` + `--memory` on a unified backend → error (same lever).
- [x] Top-level `accelrun --help` / `--version`; `run --help` only when
      leading; `-h` passes through as docker's `--hostname`.
- [ ] `--gpus all` in the user's passthrough → warn and skip injection (the
      toolkit path accelrun exists to avoid). Currently not detected.
- [ ] Verify CDI on a real Docker ≥ 28.2 host: `--device accel.local/gpu=gpu0`
      (unprefixed FQDN) and cdiVersion 0.6.0 resolve.
- [ ] `--accel-*` tokens after the image but without a preceding `--` (e.g.
      `accelrun run img --accel-mem 8Gi`) are treated as accelrun flags, not
      CMD — the only guard is the optional `--` disambiguator. Inherent to
      zero-knowledge passthrough (no docker arity table).
