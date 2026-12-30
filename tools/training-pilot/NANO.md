# Nano candidate rollout bridge

DW-699 exercises the complete scored v1 interchange before runtime publication.
The ordinary materialized pilot step omits permission and tool receipts. Its
process backend rejects Nano. The private binary uses the same native job
identity, pilot configuration, PEFT resume checks, permission authority and
GRPO validator as the eventual trainer.

For a pre-release build, create a fresh detached consumer worktree at the
reviewed DevWorks revision. In that checkout, apply the usual dev-host
environment and use Python 3.11 or newer. Supply a clean inference checkout
at the complete reviewed candidate commit. Pre-fetch the pinned dependencies
for each source. Run the following from the disposable consumer checkout.

```sh
python3 tools/training-pilot/nano_candidate.py "$INFERENCE_CHECKOUT" "$INFERENCE_COMMIT"
```

The builder checks Cargo's resolved paths to both native bundles and the
training contract. It writes a checkout-local Cargo.lock and uses the selected
host build slot. Retain that lock alongside both source IDs and the binary
digest. A successful build supplies the bridge executable only. Product
registration still consumes the published runtime through its release pin.

Run the built executable directly so the consumer retains its actual exit
status, PID and private approval pipe. The coordinator binds
`DW_NANO_RUNTIME_COMMIT` to the candidate inference revision at compile time.
Run the CPU-only process tests with `python3 -B tools/training-pilot/test_nano_bridge.py
--binary ABSOLUTE_EXAMPLE_PATH`.
By default the tests require a positive native receipt. An earlier candidate
without the new family can exercise the negative contract by explicitly
adding `--expect-missing-family`. That mode requires refusal and verifies
that the child left no receipt. Only the default mode can establish parity.

## Portable contract

Run `nano_bridge fixture OUT` with a new private output folder for the two
deterministic DevWorks sampler rows, job and sealed rollout. Use
`nano_bridge reference SECOND_OUT` to pass the same pair through the native
process consumer. A receipt requires matching canonical identities in
DevWorks and the candidate inference contract. This test supplies no training
authority to the caller. Compare job.json and rollout.json to the SW-7720
portable contract. Exit code 3 from `reference` means the selected trainer
cannot deserialize the new family. A successful comparison must include the
native bundle digest, trainable token count and reward variance classification.
A serving or optimizer proof requires live observations.

## Frozen base and serving adapter

The SW-7720 private CPU consumer ships with the paired Nano training fixtures
in the inference checkout. Build it with the approved candidate build slot.

```sh
test -z "$(git status --porcelain)"
test "$(git rev-parse HEAD)" = "$INFERENCE_COMMIT"
DW_NANO_RUNTIME_COMMIT="$INFERENCE_COMMIT" cargo build --locked --offline -p runtime-catalog --example nano_bridge
```

To check the complete wire in both processes, run the following in DevWorks.
Use the reviewed absolute paths for the two executables and the candidate's
`crates/llm/testdata/nemochonk/training` directory.

```sh
python3 -B tools/training-pilot/test_nano_bridge.py --binary "$BRIDGE" \
  --native-example "$CONSUMER" --fixtures "$FIXTURES"
```

For Windows set `$env:DW_NANO_RUNTIME_COMMIT = $env:INFERENCE_COMMIT` before
the same Cargo command. Run from the reviewed clean inference checkout.
Compare its full commit with the coordinator's approved revision first.
The parity test reads the clean checkout revision from the fixtures'
repository, compares the bridge's `candidate-revision` output, and sends that
revision to the native child on each invocation. It rejects a one-digit
change and the synthetic producer label. Keep the parent's `consumer_commit`
and `consumer_sha256` output with the process result. Portable receipts use
`fixture_producer_revision` for the frozen metadata source. Live draws
continue to record their candidate as `runtime_commit`.

The suite exports the S6 serving PEFT on CPU. `fixture-reference OUT PEFT`
writes the synthetic job and group. `reference OUT PEFT` adds the portable
receipt after native admission. Both use a distinct group and policy for
the adapted case. Each consumer checks metadata only. The native example
requires the frozen request on stdin and rejects grants, receipt replay,
changed masks and stale adapter bytes. The process test compares both
receipt streams byte for byte and corrupts only its disposable PEFT copy.
The synthetic fixture's local permission claims have no live authority.

## Qualify a candidate runtime

Run the private example under the hardware campaign supervisor with a new
private output directory. Pass the inference commit from the reviewed build
and the assigned backend (`mlx` on Apple Silicon or `candle-cuda` on Windows).

```text
nano_bridge qualify ROOT OUT JOB INFERENCE_COMMIT BACKEND
```

The coordinator draws an independent group for each policy under one job.
The base provider exits before the reference adapter loads. Each successful
producer writes its approval to a private pipe. A second process checks the
original bytes against the sampler evidence and replays the grader. The parent
checks the observed backend, child PID, attempts, job, bundle, policy and
evidence digests. Keep OUT local, under the trainer's restricted account.
The summary reports each group separately, including a flat reward. These
two draws qualify the sampler handoff. The trainer issues fresh challenges
for every update.

## Live callback

Use the coordinator's approved local lane, a private campaign directory and
the pinned model root. On Windows restrict the parent directory ACL to the
local trainer identity. Keep one admitted job directory per trainer. The
controller supplies every challenge and retains the active job, independent
checkpoint digests and last accepted challenge. Give each request a new
unpredictable group identifier, including retries after interruption or flat
rewards. IDs use ASCII letters, digits, underscores or hyphens, up to 96 bytes.

```text
nano_bridge job JOB
nano_bridge draw ROOT OUT JOB GROUP base
nano_bridge draw ROOT OUT JOB GROUP reference PEFT DIGEST
nano_bridge draw ROOT OUT JOB GROUP VERSION PEFT RESUME CHECKPOINT_DIGEST ADAPTER_DIGEST
nano_bridge verify ROOT OUT JOB GROUP base
nano_bridge verify ROOT OUT JOB GROUP reference PEFT DIGEST
nano_bridge verify ROOT OUT JOB GROUP VERSION PEFT RESUME CHECKPOINT_DIGEST ADAPTER_DIGEST
```

1. Obtain the exact native job on the private `job` stdout pipe. Keep the
   same job and candidate commit across the base and adapter draws. The
   runtime owns the independent S6 serving adapter. Supply its sealed PEFT
   directory and the pin from the reviewed runtime's
   `core_llm::adapter::nemochonk::reference::DIGEST` for the reference draw and
   verification. This selects policy `base-step-1`. Require both that version
   and the exact digest. The bridge checks the adapter against the immutable
   config before load and forwards all three pins to the native provider.
   This serving witness has no optimizer state. The private controller must
   keep it out of update and resume paths. For learned policies pass the
   trainer's own version, PEFT, resume directory and independent checkpoint
   and adapter digests. The checkpoint path enforces a committed positive
   step and the checkpoint's binding to the job, group history and PEFT.
2. Spawn `draw` directly. Use a new OUT under the same private parent each
   time. The producer consumes the group ID before dispatch. A failed draw
   burns it. After successful exit read exactly one JSON object from the
   child's private stdout pipe. Retain its bytes in memory only. It contains
   `approval` with `manifest`, `bundle_digest`, `job_digest`, `policy` and
   `permissions`, plus two sibling fields `receipt_digest` and `witness_digest`.
   Both fields bind the exact emitted file bytes using `sha256:<lowercase hex>`.
   Never reconstruct a grant from an artifact or log the pipe.
3. Before starting a step or publishing any evidence, spawn `verify` with the
   original challenge and policy arguments. Send the exact captured object
   through the child's private stdin, then close the pipe. Require success.
   Verification checks both file digests against the original producer,
   re-renders the request, decodes sampled IDs, reruns the grader and compares
   all turns and the receipt. Its output contains digests and process metadata.
   It cannot grant authority. Retain independent live process evidence for
   each draw and check the producer PID, placement and runtime revision.
4. Check both returned digests against the live pipe, then recheck job identity,
   active policy, group ID and ordered attempts `GROUP-draw-0`, `GROUP-draw-1`.
   Bind the trusted local permission authority to the nested approval's exact
   `manifest`, `bundle_digest` and `permissions`. Validate the job and rollout
   through `validate_grpo_job_and_bundle` against the active policy. Refuse a
   missing pipe, failed process, reused group, duplicate attempt, stale policy,
   wrong job, changed snapshot or different adapter. Consume each grant exactly
   once. Discard it after failure, including after a failed verification.
   Skip flat rewards without taking a step.

The producer only grades the built-in disposable JSON patch task. It writes
job.json, rollout.json, witnesses.json and receipt.json under OUT. Keep this
directory local. Token IDs, processed log probabilities, masks, scores,
resolved prompts, decoded answers and permission details belong in private
evidence. Publish only approved digests, counts, code revisions and device
observations. Receipt schema `devworks.nano_bridge.v1` describes group
admission. The trainer separately proves any committed update.
