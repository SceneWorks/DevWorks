# Prepare DevWorks validation workloads

`prepare_workloads.py` prepares the inputs for DW-487 using the adopted [W01–W12 specification](../../docs/architecture/validation-workloads.json). DW-60 uses these inputs with the signed installed application on recorded native hardware. Preparation uses fixed data, Git and the native storage adapters. It makes no network requests and starts no application, worker service or model.

Use Python 3.9+, Git and an initialized dev-host root. Build the optional fixture executable with the repository's Rust toolchain and cached Cargo dependencies. The fixture executable seeds W02, W03 and W08 through DevWorks' storage ports and checks W07 lexical inputs using the native tokenizer and bundled SQLite. The Python program can run on its own and records those three profiles as missing if the executable is unavailable.

```sh
export CARGO_INCREMENTAL=0
eval "$(dev-host env --format sh)"
workload_run=$(mktemp -d "$TMPDIR/dw-workloads.XXXXXX")
cargo build --offline --locked -p devworks-adapters --example validation_workload_profiles \
  --message-format=json-render-diagnostics > "$workload_run/build.jsonl"
workload_seeder=$(python3 -c 'import json, sys; print(next(row["executable"] for row in map(json.loads, open(sys.argv[1])) if row.get("executable")))' "$workload_run/build.jsonl")
python3 tools/validation/prepare_workloads.py prepare "$workload_run/preflight" --native-seed "$workload_seeder"
python3 tools/validation/prepare_workloads.py verify "$workload_run/preflight"
python3 tools/validation/prepare_workloads.py prepare "$workload_run/full" --scale full --native-seed "$workload_seeder"
python3 tools/validation/prepare_workloads.py verify "$workload_run/full"
```

The directory must be new and under the disposable dev-host temp folder. Reserve at least 6 GiB free for one full run, including SQLite staging and verification. If interrupted, prepare in a new directory. The full run writes both vector dimensions at each document scale plus the 5-million-node graph. Preflight verifies all case definitions and produces smaller corpora where materializing the adopted scale would take longer.

Record the emitted manifest SHA-256 alongside results. Pass it back with `verify --manifest-sha256` when retrieving a frozen case. Verification checks the manifest, every generated file, the adopted specification and the repository bytes for every reused source listed in the manifest. Keep the frozen directory when starting a test. Give the installed app a scratch copy of a prepared profile or worktree so its writes do not alter the frozen input.

Use `prepare --context` with a JSON file to attach available build and host identities. Supply these fields from the exact installation and host. Missing entries remain visibly unset. Rerunning with this file binds those identities to a new manifest. Keep the supplied identifiers and the corresponding artifact records with the DW-60 evidence.

| Context object | Fields |
| --- | --- |
| `candidate` | `sourceCommit` (40 lowercase hex), `version`, `installerSha256`, `executableSha256`, `dependencyInventorySha256` (64 lowercase hex each) |
| `nativeHost` | `hostId`, adopted `target` triple, `osVersion`, `osBuild`, `cpu`, integer `physicalCores`, `logicalCores` and `ramBytes`, `ssd`, `power`, `gpu`, `display` |

| Case | Staged inputs | Installed-app setup for DW-60 |
| --- | --- | --- |
| W01 | Empty workspace and profile condition. | Fresh signed installation and settled idle. |
| W02 | Native SQLite with 50 projects, 500 features or issues, 10,000 tasks and 1,000,000 work history events at full scale. | Copy the stopped profile. Run 100-row reads and eight simultaneous readers/editors through the native application. |
| W03 | Variable-length text and code, 100,000 native transcript entries with 1,000 references to a reused PDF attachment, and 20 scripted streams. | Copy the stopped profile. Open the recorded project conversation and bind the stream fixtures to the installed runtime. |
| W04 | Six language inputs at both adopted source/line scales with Rust, TypeScript, .NET and Swift project descriptors. Each scale includes a file list per change variant. | Register and index the sources. Apply edits, renames and deletes independently from the same baseline. Run each semantic pack separately. |
| W05 | Three graph tiers with scoped repositories, directed call cycles, hubs, cross-repository edges and depth 1/3/6 query descriptors. | Publish into the candidate's native graph store and retain view pins. Binary field layout and search key derivation are in the manifest. |
| W06 | A Git fast-import stream with a common baseline, 10 verified branches for two projects and a moving baseline commit. | Import in a scratch repository with `git fast-import`. Create the views from `worktrees.json` with `git worktree add` and register them in the app. Advance the baseline during the publication test. |
| W07 | Both document/chunk tiers with text, reused native PDF/DOCX and a separate scanned page. Both dimensions use deterministic float32 rows and scope-aware top-10 relevance labels. | Import the documents, associate scripted chunks/vectors by their supplied IDs and qualify scanned extraction separately. |
| W08 | Native pending queue with 100,000 events, 400,000 deliveries, 1 KiB payloads, ordered and independent entries, and a deterministic 1% fail-once list. | Copy the stopped profile. Register four controlled consumers and replay through the real runtime with 1, 4 and 16 workers. |
| W09 | Ten bound work roots, twenty stream bindings, thirty-two tool-call inputs and ten thousand queued-job inputs. | Register the independent roots and admit the scripted actions through the installed runtime. |
| W10 | Commit/publication/dispatch/ack fault locations and resource pressure cases. | Bind the candidate fault controls and owned fixture effects, then exercise the conditions on a disposable profile and volume. |
| W11 | Recorded package manifests and wire frames for every current contribution kind, local stdio and remote HTTP MCP sources, and the 20-instance event replay plan. | Build and activate the actual fixture packages and MCP endpoints, then replay 10,000 source announcements through the package event router. Three subscriptions plan for 30,000 deliveries. Exercise the required/optional/update cases and supply a runnable local Streamable HTTP endpoint for the remote MCP case. |
| W12 | Six OS/CPU installer targets, adopted OS/CPU/display test rows and independently listed optional capabilities. | Record the actual macOS 27 and Windows 11 hosts available for native tests. Apply the DW-59 waiver for the exact unavailable macOS 26.2, Windows 10 and Linux desktop rows. Keep the relevant CI and package checks. |

W04 counts the Rust module root and Swift package source in its exact source totals. Non-source project descriptors are separate. W04 selects standalone rename and delete targets so each variant keeps the Rust crate valid. W07 scripted chunks and labels support repeatable retrieval input and use the tracked document fixtures for extraction cases. W08 uses a temporary SQLite index to bound preparation cost while writing through the native queue. The seeder drops the index and compacts the stopped profile before verification. The installed runtime uses its normal durability and the shipped schema.

W08 uses the repository's `FixedClock` and `T0` for the seeded cohort. Its `queue-clock.json` records the persisted ready timestamp. Start the observation with the fixture consumers paused and record the installed application's run-start clock reading. For seeded deliveries, subtract the fixed offset `runStartMs - fixtureReadyAtMs` from the runtime's age reading. This gives zero at workload start and the elapsed milliseconds for a delivery that remains eligible. For deliveries admitted during the run, use their own persisted eligibility timestamps. The full fail-once list splits 1,000 events equally across ordered and independent partitions. The preflight's single failure uses an independent partition.

## Serve the W03 and W09 scripted streams

Start this external responder on the same machine as the installed app. Use the SHA-256
recorded by workload preparation. The responder checks the pinned manifest, the generator
and workload definitions, and the three frozen stream and binding files it reads. Use the
preparation command’s `verify` mode in the generating checkout to check the entire corpus,
including any stopped SQLite profiles.

```sh
python3 tools/validation/stream_provider.py "$workload_run/full" \
  --manifest-sha256 "$workload_manifest_sha256" \
  --trace "$workload_run/stream-events.jsonl" \
  --chunk-delay-ms 10
```

The first line on stdout is the endpoint, for example `http://127.0.0.1:49152/v1`.
Configure that endpoint in the disposable app profile as an **OpenAI-compatible endpoint**
(`CompatibleChat`) with no credential. The connection advertises `scripted-stream-0` through
`scripted-stream-19`. Select each session’s assigned model directly. The model selects its
frozen W03 chunks and carries the corresponding W09 work-root label in the trace. The driver
must establish the actual root and session in DevWorks. Provider requests do not prove that
association. If the machine uses a proxy, keep `127.0.0.1` on its bypass list.

For a concurrent cohort, add `--release-file "$workload_run/release"` to the command. Use a
fresh path outside the frozen corpus. Start all twenty requests and wait for twenty `ready`
records with no `chunk` records. Then create the release file once from the driving process.
Restart the responder for another held cohort. The receiver closes an unreleased response
after `--hold-timeout` seconds (30 by default). It accepts only IPv4 loopback connections and
limits requests to 1 MiB, 32 simultaneous connections, 20 active streams and 400 admitted
streams per invocation. Stop it with Ctrl+C.

The new JSONL trace records the manifest SHA-256, request and stream IDs, fixture work-root
labels, active stream count, and monotonic and wall-clock nanoseconds. It distinguishes
admission, headers ready, release, completed socket writes for each chunk, the terminal write,
early peer disconnect, timeout, and close. Socket writes do not establish when the UI rendered
a chunk or when DevWorks persisted it. The responder records neither prompts nor credentials,
and runs no inference.

Run the focused protocol checks against the same frozen corpus.

```sh
python3 tools/validation/test_stream_provider.py "$workload_run/full" \
  --manifest-sha256 "$workload_manifest_sha256"
```

With a responder running without a release file and with the default chunk delay, run the
opt-in native catalog discovery, streaming adapter, and CompatibleChat decoder checks.

```sh
DEVWORKS_WORKLOAD_STREAM_ENDPOINT="$fixture_endpoint" \
DEVWORKS_WORKLOAD_STREAM_INPUTS="$workload_run/full" \
  cargo test -p devworks-adapters --lib \
  frozen_workload_reaches_the_native_compatible_chat -- --ignored
```

These checks establish fixture readiness. Retain separate measurements from the installed
app for DW-60.

## Record installed macOS startup and idle

Run from an Accessibility-enabled terminal on the named test Mac. Use a fresh copy of
the signed app from the referenced installer and keep the installer receipt with the
run. Record competing work on the host and the relevant display and storage conditions.

```sh
eval "$(dev-host env --local-build --format sh)"
w01_dir=$(mktemp -d "$TMPDIR/dw-w01.XXXXXX")
swiftc -warnings-as-errors tools/validation/w01_macos.swift -o "$w01_dir/observe"
"$w01_dir/observe" "$signed_installed_app" "$signed_installer" "$w01_dir/evidence"
```

The observer launches 20 fresh processes with one clean profile creation and
19 reopens of that profile. Its monotonic interactivity upper bound ends when the
normal Notifications control acknowledges an accessibility action. After a final
launch and 30 seconds to settle, the observer samples the live app process tree for
10 minutes. It requests a native window close at the end of each run.

Retain the environment, launch and idle JSONL files, the app logs and the final
profile shutdown receipt. For idle RSS report the root and sum of all observed
processes separately. Derive percent of one core from CPU seconds accumulated
by the tree divided by measured elapsed seconds. Report processes that appeared
or disappeared between samples when interpreting the CPU total.

## Qualify the installed local models

DW-591 prepares the evidence path. DW-472 runs the learned cases on the installed Apple Silicon
and Windows CUDA builds after the exact feature candidate, runtime tag, and package finish
qualification. Normal CI and the package preflight use no model inference. This tool reads
receipts, creates synthetic inputs, verifies installed snapshot bytes, and reads a stopped
profile. The application owns UI actions, authorization, model installation, dispatch, and Stop.

Use the reviewed candidate checkout and the package workflow's artifact directory. Keep its
`package-receipt.json`, installer, executable hash, lockfile, SBOM, shipped release evidence, and
package qualification receipt together. Use a new isolated profile and a new evidence directory.
On CUDA, use the dedicated MSI procedure under the existing inference per-device lease. The
procedure supplies the installed desktop and shortcut, scratch profile, package receipt, and
evidence directory before cleanup. Use the held GPU UUID from the procedure's device evidence.
On macOS, use the installed candidate app from the verified bundle and the existing host-global
Metal lease. Run in an interactive desktop session on both targets.

```sh
python3 tools/validation/installed_local_proof.py preflight --package-receipt "$package_receipt"
python3 tools/validation/installed_local_proof.py prepare --package-receipt "$package_receipt" \
  --output "$proof_dir" --profile-volume "$profile_parent" --weights-volume "$installed_weights_parent" \
  --staging-volume "$staging_parent"
```

Run `prepare` on the host that will execute the installed app. On CUDA, run it inside the
installed procedure with `--gpu-uuid "$held_cuda_uuid" --execution-host "$evidence_dir/execution-host.json"`.
The command reads current free storage and verifies the selected GPU's driver, memory, and
compute capability under the lease. On Apple Silicon it measures OS, chip, memory, interactive
session, and Accessibility trust on that host. The per-case disk check budgets for the source bytes, the
app's new copy, and working space. Recheck immediately before each install or repair if free
space changes. Record the plan SHA printed by `prepare`. The sealed matrix uses the immutable
identities in the installed snapshot catalogue.

1. Use **Settings → Models → Local models** to import or download the exact official snapshot.
   For local inference start under the approved offline scope after staging. Choose **Check
   files**, then verify the resulting app-owned snapshot with
   `verify-snapshot --plan "$proof_dir/plan.json" --plan-sha256 "$plan_sha" --case <case> --snapshot <installed-identity-directory> --output <new-snapshot-receipt>`.
   Retain the receipt and the normal model selection. Keep model files out of evidence uploads.
2. Run each case in [the frozen matrix](installed_local_cases.json). Use the real route picker
   and the declared effort choices for that build. Use a synthetic read-only query such as
   reading a prepared project or session record for the serial tool case. Capture the completed
   `ToolResponseRecorded` for the exact durable call and the follow-up's digest of its text result.
   On the full cases, reopen the exact
   profile and resume the same conversation after the recorded tool result. The full controls
   include an explicit Qwen 4 **Thinking off** Home turn. If exercising it on Qwen 3.8, use its
   compatible explicit owner request. Capture the persisted model binding and effective
   native effort in addition to the preview observation.
3. Attach the generated red-square fixture in the owner Home composer and ask for its color.
   For the constrained case, select the desktop owner's JSON reply option and request a reply
   through that same composer. The resulting durable owner intent must contain the supported
   `devworks.chat/reply` revision 1 schema, and the installed assistant turn must match it.
   Paste `coordinator-input.txt` into a real synthetic Work coordinator run for each full
   snapshot. The script verifies its native measured prompt count and the effective response
   reserve from the same attempt. A file length, prompt estimate, configured headroom, or
   another attempt's count cannot satisfy the threshold.
4. Start a separate owned Work turn for cancellation and use **Work → Show run controls →
   Stop** while its local response is active. Record the `runs.stop` operation and the
   cancellation boundary. Check for late output, recorded tool calls, or effects after Stop.
   For the device case, switch between the two full snapshots while keeping the same desktop
   boot. Observe physical release and the replacement load on the held device. Record a named
   memory refusal with required and available bytes when the existing admission guard refuses
   a request. Use the dedicated device and existing guard; there is no artificial memory
   pressure path in this tool.
   For DW-470 AC3, use a disposable profile's independently owned Qwen4 Q4 registration.
   During an observed generation, make one app-owned snapshot member unreadable and record
   the time and original catalogue digest. Keep the shared cache and source bytes intact.
   Capture the failed settled attempt and durable Missing state after closing normally, before
   repair. Re-import the exact snapshot through **Local models**, verify every restored member
   with `verify-snapshot --case qwen4-q4`, and complete a new generation against the same snapshot
   identity in the same profile. Capture again after closing and include both attempt IDs in the
   final capture. Leave this case pending if the native runtime never reports the during-generation fault.
5. Use a second synthetic profile for the mixed route. Reuse the normal Compatible Chat
   loopback fixture above with a frozen stream and `--protected-routing-trace`. Start it before
   the local turn. Use the desktop's exact-destination owner authorization and retain both
   settled attempt IDs and the pending approval ID that the owner approved. Stop the fixture
   gracefully after the remote turn settles so the trace records the full interval. The trace
   counts completion POSTs even if the fixture rejects them and records the destination by digest.
   The mixed case preserves the session and advances its context epoch.

Accessibility and UI Automation need an actual desktop owned by the test principal. The
repository's existing macOS AX observer can exercise ordinary controls with Accessibility
permission. The Windows UIA check qualifies its disposable window. It does not grant a
headless Actions account access to the installed app's private or disconnected desktop.
Use the real interactive owner for native pickers, confirmation dialogs, staged inputs,
and controls when the approved accessibility route cannot reach them. Observe the
separate reasoning preview live. Use the installed profile after normal close for durable
evidence. The package runner's process launch and screenshot alone establish neither.

Scope local-case egress to the exact process and its descendants using the approved OS
containment available on the host. Keep its policy, a blocked non-loopback control, and
counters over the real attempt time interval. Cover both processes after restart. A request
with no traffic on an uncontained machine cannot establish offline proof. On Windows use
the existing isolated per-user test installation with the corresponding executable policy.
On macOS use an authorized process scope or a dedicated isolated test host. If native
containment or an interactive principal is unavailable, record the case as pending.

Capture after closing the installed application normally. Copy only the consistent stopped
profile for observation and keep it private.

```sh
python3 tools/validation/installed_local_proof.py capture --plan "$proof_dir/plan.json" \
  --plan-sha256 "$plan_sha" --profile "$stopped_profile" --desktop "$installed_desktop" \
  --attempt "$attempt_id" --attempt "$second_attempt_id" --output "$observations_dir/profile.json"
python3 tools/validation/installed_local_proof.py seal --package-receipt "$package_receipt" \
  --plan "$proof_dir/plan.json" --plan-sha256 "$plan_sha" \
  --observations "$observations_dir/observations.json" --output "$observations_dir/receipt.json"
```

`capture` checks the execution host and held CUDA lease where applicable, the executable digest,
shipped migration catalogue, and stopped boot history. For the mixed profile add
`--approval-id "$approval_id"` and select both the local and the remote attempt. The capture
checks the approved human decision, exact session and sealed context, and consumed dispatch
fence. Keep the raw workspace profile private and retain only the captured evidence and
the sanitized responder trace.
It reads the application database without opening it for writes. It exports attempt and
operation IDs, status, provider/billing dimensions, observed token counts, tool-effect IDs,
context epochs, and reply or artifact digests. It omits prompt, reply, reasoning, tool
arguments, secret-bearing profile data, and raw provider logs.

`observations.json` uses `{ "planSha256": "...", "cases": { ... } }`. A completed case entry
uses `state: "observed"`, `profile: {file, sha256}`, `attempts: {role: attemptId}`, and
`witnesses: {check: {file, sha256}}`. Model cases also have `effortAttempts: [attemptId, ...]`.
Mixed routing uses `expectedRemoteClassification` from the configured fixture. Take role
and witness names from the matrix. Omit an unobserved case or give it `state: "pending"` and a
short blocker `code`. Seal exits 2 with a nonpassing receipt while evidence is incomplete.

The snapshot receipt comes from `verify-snapshot`. The offline witness uses
`kind: "DW-472Offline"`, `case`, `planSha256`, `desktopSha256`, `method`, `processIds`,
`startedMs`, `endedMs`, `nonLoopbackAllowed`, and `blockedProbe`. Timestamps use epoch
milliseconds. Retain the underlying sanitized observations for independent review. Other
witnesses use `kind: "DW-472Observation"`, `case`, `check`, `planSha256`, `desktopSha256`,
and the matching `attemptId` with the fields below.

| Witness | Additional evidence |
| --- | --- |
| `stream` | `previewUpdates`, `firstPreviewMs`, `finalMs` |
| `reasoning` | `reasoningPreviewUpdates`, `separateFromAnswer` |
| `thinkingOff` | Owner reply `operationId`, `reasoningPreviewUpdates` |
| `schema` | `schemaSha256`, `replySha256` of the ordered UTF-8 answer bytes |
| `image` | `attachmentSha256`, `artifactVersionId`, `observedColor` |
| `stop` | `operation` (`runs.stop`), `operationId`, `latePublications`, `lateToolEffects` |
| `recovery` | `replayedToolResults`, `repeatedToolEffects` |
| `release` | `releasedAttemptId`, `releasedMs`, `newLoadMs`, `deviceId` (GPU UUID or Apple hardware model) |
| `memoryRefusal` | `refusalCode`, `requiredBytes`, `availableBytes` |
| `snapshotUnreadable` | `generationStartedMs`, `disturbedMs`, `disturbedFileSha256`, `missingProfile: {file, sha256}` from the stopped profile before repair |
| `snapshotRepaired` | `restoredMs`, `verifiedSnapshot: {file, sha256}` from the repaired Qwen4 Q4 files |
| `ownerGate` | `localAttemptId`, persisted `approvalId`, `responderTrace: {file, sha256}` from `--protected-routing-trace` |

Run the no-weight evidence regressions with
`python3 -m unittest discover -s tools/validation -p test_installed_local_proof.py`.

## Run the DW-669 local campaign

Use a native Apple Silicon Mac with an available Metal device. Run this workflow
separately from normal CI. Start at a clean DevWorks commit. The preflight checks
registration and starts a disposable campaign with a fixture route and a transport
that refuses every request. It requires no weights and makes no inference calls.

```sh
eval "$(dev-host env --format sh)"
tools/validation/local-harness-optimization --preflight
```

For learned validation, reserve the device and set `DEVWORKS_DW669_SNAPSHOT` to the
absolute directory of the prepared MLX Qwen 4 35B-A3B snapshot under
`model-snapshots/<identity>`. The runner verifies the files against the official
catalog, then registers the model in a new SQLite profile. It disables the fixture
connection and refuses hosted transport. The default build is BF16. If BF16 is
infeasible, record the reason, set `DEVWORKS_DW669_BUILD=q8`, and use the matching
Q8 snapshot for the entire run. Never mix precisions across arms.

```sh
export DEVWORKS_DW669_EVIDENCE="$DEV_HOST_ROOT/campaigns/devworks/dw-f27/evidence/$(date -u +%Y%m%dT%H%M%SZ)"
mkdir -p "$(dirname "$DEVWORKS_DW669_EVIDENCE")"
tools/validation/local-harness-optimization --run
```

The runner requests two proposal generations and freezes a separate comparison
of five conditions across seven sealed sandbox tasks. The model chooses actions.
The sandbox simulates external effects. Keep the build digest, route audit, model
pin, requests, estimates, optimization history, attempt ledger, comparison,
profile and artifacts together. Verify two generations and all 35 distinct trial
receipts. Inspect coverage, actual tool traces, paired effects and uncertainty
before drawing conclusions. A run that stops early can provide diagnostic evidence
but cannot prove two generations. Preserve losing and incomplete runs. Keep sealed
results out of proposal feedback and leave the installed skill unchanged.
