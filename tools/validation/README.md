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
