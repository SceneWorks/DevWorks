# Glimmer candidate bridge

DW-688 uses the pinned inference candidate from Cargo.lock. Glimmer has no
published DevWorks serving matrix. No command here registers a model or
qualifies a checkpoint.

## Portable verification

Use this worktree's dev-host build slot and a new output directory.

```sh
eval "$(dev-host env --format sh --project devworks --worktree "$PWD")"
cargo test --locked -p devworks-engine --example glimmer_bridge
python3 -B tools/training-pilot/test_pilot.py
cargo run --locked -p devworks-engine --example glimmer_bridge -- reference "$TMPDIR/glimmer-reference"
```

The reference configuration reproduces the SW-7604 GRPO job. The rollout
contains synthetic draws and rewards from the inference Glimmer training
fixture. DevWorks gives each episode a separate attempt ID from its turn,
numbers retries within the group, and seals the resulting fixture under its
own producer name. The driver checks the independent fixture pin and job pin
before approving this single transport check. It emits no training grant.
The pinned runtime resolves the rank, alpha, scale, shapes and PEFT names.

## Manual real-weight validation

Only the dedicated real-weights workflow runs the following commands on Apple
Silicon MLX or Windows CUDA. Build the feature branch's exact commit with
`cargo build --release --locked -p devworks-engine --features glimmer-proof --example glimmer_bridge`.
Use the verified executable from Cargo's target directory. Each capture or
draw needs a new directory under task-owned dev-host campaign storage.
Verify reads a completed capture directory without loading any weights.

```text
glimmer_bridge capture BF16_ROOT OUT RUN_ID
glimmer_bridge verify OUT RUN_ID
glimmer_bridge draw BF16_ROOT OUT JOB_ID GROUP_ID base
```

On MLX the controller first runs `glimmer_bridge memory BF16_ROOT`.
The provider reads only configuration and safetensors headers. The resulting
`required_bytes` covers the selected load. The controller separately budgets
the live request, vision tower, caches, temporary allocations and host
reserve before capture. A load estimate alone cannot establish a safe fit.

MLX capture and the explicit `draw-staged-mlx` command request sequential
decoder layers and staged vision.
The driver retains the provider's layer counters before erasing its type.
It requires a staged tower at load and exactly 52 materializations and
matching view releases per completed decoder pass. Missing readback or
resident fallback fails the request. CUDA capture and ordinary `draw` on both
backends keep their resident load path. The driver limits the prefix cache
to 1 GiB and records its settled size. Including the 2,048-token generation
budget, scored requests fit 4,096 tokens and continuations fit 8,192.
The receipt and witnesses bind these settings and observations.

The disposable parser task and its independent throwaway workspace grader
are fixed in the pinned runtime. The driver accepts no external task data.
Each capture or draw samples two fresh attempts. Capture adds a lookup and its
ordered continuation, one image and one video. Those inference-only traces
stay in witnesses.json. V1 training cannot bind frames to visual placeholders.

For each draw the driver observes the selected MLX stream or current CUDA
context during the first streamed token. Capture requires six matching
observations. The verifier compares the saved job with the pinned config,
checks scope and permission digests, validates the rollout and traces against
the base policy, reruns the grader and compares the complete receipt.
Its JSON verdict includes digests of the exact witness and receipt files.
The controller binds these checks to its own live process and device records.
Verification alone cannot attest that a model ran.

The capture grant covers local native training only. Retain job.json,
rollout.json, witnesses.json and receipt.json in receiver-controlled dev-host
campaign evidence with their hashes. Publish only sanitized verification
results, counts, digests, device and revision IDs through Actions. Never
upload raw prompts, responses, tokens or traces. Reproduce the pinned capture
on the training host if the local evidence is inaccessible.

A successful capture or draw writes job.json, rollout.json, witnesses.json and
receipt.json. The internal admission subprocess receives the complete job
via `--job-spec`, the scored v1 bundle via `--group-input`, and the exact
approval through stdin. It returns the native validation result through
stdout. The producer checks that result before writing the receipt.

## Closed-loop trainer

At inference candidate `f70a1b67b52e2147c4de82368aa14e2b99130374`, both
MLX and Candle refuse Glimmer adapters. The base draw is available for
validation. Resumed draws require the native adapter support in SW-7602 and
SW-7603. Preserve the provider's typed refusal until those implementations
land. Repin Cargo, the catalog runtime commit and the pilot toolchain to the
published candidate containing them. Before accepting real resumed training,
exercise a fresh draw from a committed step-one adapter on each backend with
the following interface.

```text
glimmer_bridge draw BF16_ROOT OUT JOB_ID GROUP_ID VERSION PEFT_DIR RESUME_DIR CHECKPOINT_DIGEST ADAPTER_DIGEST
```

For staged MLX training use `draw-staged-mlx` in place of `draw` for both
the base group and the group after the first committed update. The command
rejects other backends and requires the same runtime qualification, PEFT
validation, live grant and two scored attempts. The trainer must check
the exact mode, device, staged provider counters and settled prefix budget
in every receipt and witness. The same adapter support and repin prerequisites
apply to this command.

Launch the pinned driver directly. Keep JOB_ID constant and allocate a unique
GROUP_ID before each draw, including retries after a flat group. On resume,
pass the current policy version and both independently retained digest pins
from the last committed checkpoint. The driver verifies the job, committed
state, policy progression, PEFT bytes and loaded adapter before accepting
traces. The native trainer owns optimizer and RNG restoration.

Only a successful `draw` or `draw-staged-mlx` returns an ephemeral JSON approval on its stdout
pipe. Check the exit status first. Compare job_digest, policy, manifest and
the requested group and attempt IDs to the active job. Construct a
TrustedRolloutPermissionAuthority that returns the approval's permissions
only for that exact manifest and bundle_digest. Call
validate_grpo_job_and_bundle with the active policy. Reject a missing grant,
a replay or any discrepancy. Never derive approval from a file or reuse an
old group. Skip flat groups without updating the optimizer. The legacy
materialized batch omits tool receipts and permission evidence and cannot
authorize a Glimmer native step.
