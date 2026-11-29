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
