# Apple Silicon installed inference proof

Run this procedure for DW-472 on a qualified Apple Silicon host. The controller opens the exact packaged app through its native window and uses the ordinary Home, Settings, Work, and approval controls. The repository's `installed_local_proof.py` remains the verifier. Copy the reviewed controller to this host's dedicated dev-host scratch or campaign directory. Keep raw profile databases, app logs, private AX trees, and model files in private host storage.

## Manual workflow

Dispatch `local-mlx-discovery` from protected `main` with the exact successful native package run and source from `main`. The controller opens Settings, presses the native **Models** button, and checks the **Local models** section. It checks the stopped profile for zero registrations and inference attempts. The job requires physical APFS SSD staging and runs under the pinned runtime's host-global Metal lease. The separate `local-mlx-campaign` target requires the package source to include DW-589 Home **JSON reply** and **Thinking off** and DW-471 protected owner routing. Older packages can run discovery. Learned runs require the reviewed `DEVWORKS_MLX_PROOF_CONFIG_DIR` runner configuration.

The configuration belongs in the executing host's `runner` directory under `DEV_HOST_ROOT`. Keep the directory and its files physical and owner-controlled. A `campaign.json` binds the exact approved source and immutable runtime, checksums the synthetic inputs, and explicitly lists campaign steps. For example, a partial configuration can use this structure:

```json
{
  "kind": "DW-592MLXCampaign",
  "schemaVersion": 1,
  "source": "<exact DevWorks package source>",
  "runtimeCommit": "<exact package runtime commit>",
  "files": [
    {"file":"q4-home.json","sha256":"<sha256>"},
    {"file":"observations-map.json","sha256":"<sha256>"}
  ],
  "steps": [
    {"op":"session","mode":"offline","name":"q4-home-boot","script":"private/q4-home.json"},
    {"op":"capture","mode":"offline","name":"q4-capture","attempt":[{"boot":"q4-home-boot","step":"qwen4-q4-stream"}]}
  ],
  "observations": "private/observations-map.json"
}
```

List each used `.json` or `.txt` synthetic input and its digest in `files`. Allowed steps are `session`, `verify-snapshot`, `capture`, `restore`, `fixture-start` and `fixture-stop`. The last step for the mixed fixture must explicitly stop it. `fixture-start` takes `workloads` under `DEV_HOST_ROOT`, `manifestSha256`, and a fixed unprivileged `port`. `capture` can resolve the exact consumed approval using `approvalId: "from-capture-attempts"` in the mixed profile. In the observations map, `attempts` and `effortAttempts` accept either an exact durable ID or the `{"boot":"...","step":"..."}` journal reference above. For each observed local model case, add `offlineBoots` with the names of the monitored boots that cover its attempts. The workflow generates the offline witness from those boot journals. Witness files for other observations come from native measurements during the case. The receipt commands fail an incomplete campaign.

Both native workflows select the dedicated `devworks-installed-mlx` runner group. Configure that GitHub group for DevWorks only and allow `desktop-accessibility-qualification.yml@refs/heads/main` and `windows-test-installer.yml@refs/heads/main` in its workflow policy. Keep the shared GPU group unavailable to DevWorks. Select `mlx_runner=cv-validation` to require the additional runner label on a registered host. Discovery records physical SSD capacity and desktop accessibility.

The reviewed workflow stages its independently bound package artifact, the exact package source checkout, and the package's pinned inference runtime checkout before invoking:

```sh
swiftc -o "$WORK/mlx-controller/ax" "$WORK/mlx-controller/ax.swift"
clang -Wall -Wextra -Werror -O2 -o "$WORK/mlx-controller/net_observer" "$WORK/mlx-controller/net_observer.c"
python3.12 -B "$WORK/mlx-controller/native.py" --mode discovery \
  --repo "$GITHUB_WORKSPACE/candidate" --runtime "$GITHUB_WORKSPACE/inference" \
  --package "$WORK/qualified-package/package-receipt.json" --work "$WORK/mlx-run" \
  --public "$WORK/public-mlx"
```

Use `--mode campaign` only for the learned target. Keep `mlx-run` on the host. The workflow uploads only `public-mlx/report.json`, a fresh projection containing validated package provenance, host admission facts, and case outcomes. It omits witness payloads, raw errors, account and endpoint fields, profile contents and host paths even on failure. The workflow supplies no operator command or path via dispatch arguments.

### Approve a persistent Accessibility helper

When the interactive runner requires an explicit Accessibility grant, provision
`$DEV_HOST_ROOT/hosts/<local host name>/runner/devworks-qualification` on that
Mac. Build the workflow's reviewed `ax.swift` with the native Swift compiler
and place the executable at
`DevWorks Qualification Helper.app/Contents/MacOS/devworks-qualification-ax`
in that directory. Set the bundle identifier to
`com.sceneworks.devworks.qualification.ax` and `CFBundleExecutable` to
`devworks-qualification-ax`. Sign the app and verify it with
`codesign --verify --strict` before asking for approval.

In the same directory, create `helper-receipt.json` with `schemaVersion: 1`,
the reviewed `ax.swift` SHA-256 as `sourceSha256`, the signed executable
SHA-256 as `executableSha256`, and the `CDHash` from
`codesign -d --verbose=4` as lowercase `cdHash`. The owning console user or
the system administrator must own the directory, bundle, and receipt. Keep the
path physical and remove group or other write access and extended ACLs from
the provisioned paths up through the managed root. An incomplete provision fails admission. A host with
no provisioned directory continues to use the workflow's compiled helper.

The console owner adds the exact signed app under **System Settings → Privacy
& Security → Accessibility**. On macOS versions that call the pane **Device
Control and Data Access**, use that pane. Keep the approved bundle in place. After
rebuilding or replacing it, update the receipt and recheck the grant. Run
`local-mlx-discovery` to verify the helper reports trust from the actual
workflow's interactive console. The controller checks that the same signed
executable is still selected inside the Metal lease before the app starts.
It launches the provisioned bundle through macOS Launch Services. This lets
macOS attribute Accessibility requests to the approved app.

## Host and candidate admission

```sh
controller="$(mktemp -d "$DEV_HOST_ROOT/hosts/$(scutil --get LocalHostName)/t/XXXXXXXX")"
cp tools/validation/mac-installed-proof/* "$controller/"
repo='<exact DevWorks feature candidate checkout>'
runtime='<exact immutable inference runtime checkout>'
package='<qualified MLX package artifact>/package-receipt.json'
work="$(dirname "$controller")/$(openssl rand -hex 4)"

cd "$controller"
swiftc -o ax ax.swift
swiftc -o ax_fixture ax_fixture.swift
clang -Wall -Wextra -Werror -O2 -o net_observer net_observer.c
python3.12 -B -m unittest -v test_protocol.py
python3.12 -B campaign.py doctor --repo "$repo" --policy-probe
python3.12 -B campaign.py stage --repo "$repo" --package "$package" --work "$work"
```

`doctor` must run under the same process ancestry and owner UID that will launch the installed app. A trusted process under an active console can drive the AppKit fixture before consuming a Metal slot. `doctor --volume` can sample a specific existing dev-host volume, and `stage` measures the actual work/profile/staging volume.

The installed settings manager writes a temporary directory under the registration root, verifies the manifest, then publishes by rename. Its explicit **Download** control acquires one managed copy. Use `acquire` for the offline profile or `acquire-mixed` for the separate mixed profile. These Settings-only sessions use the ordinary official download path. Close them before starting the sandboxed proof phase. The learned preflight checks the greater of the simultaneous full pair and the largest individual snapshot, plus reserve. Each named download rechecks current free SSD space. Retaining all four offline registrations plus a separate mixed Q4 takes 298,989,968,370 bytes including reserve. Account for the files retained on the actual host between phases.

## Executing a boot

Place a fresh JSON script under `"$work/private"`. Example Settings script for the Q4 acquire boot:

```json
{
  "scope": "acquire",
  "steps": [
    {"op": "press", "label": "Settings"},
    {"op": "press", "role": "AXCheckBox", "label": "Models settings"},
    {"op": "watch", "label": "Local models"},
    {"op": "press", "label": "Download", "row": "Qwen4-35B-A3B Q4"},
    {"op": "hold", "name": "q4-file-check-completed", "seconds": 14400}
  ]
}
```

Wait for **Ready**, select **Check files** for the same row, and resume only after the official file check succeeds. A visible group or menu can have an Accessibility role different from its source widget role. Use exact labels or a private `tree` step to identify the exposed label after the correct state is open. For a genuinely inaccessible picker or scroll group use the native owner interface at the `hold` checkpoint and then create its named `.continue` marker in `private`. Never place this marker before the checkpoint is journaled. The controller closes its exact native window. If native close becomes inaccessible, close that disposable window normally. The launcher retains the Metal lease while the app remains alive.

```sh
locked=$(cd "$repo" && python3.12 -I tools/ci/installed-local-package.py runtime-commit --platform mlx)
test "$(git -C "$runtime" rev-parse HEAD)" = "$locked"
python3.12 -I "$runtime/scripts/ci/inference_metal_launcher.py" --wait-seconds 900 -- \
  python3.12 -B "$controller/campaign.py" session --repo "$repo" --work "$work" \
    --mode acquire --name stage-q4 --script private/acquire-q4.json
python3.12 -B "$controller/campaign.py" verify-snapshot --repo "$repo" --work "$work" \
  --mode offline --case qwen4-q4 --name q4-original
```

`acquire` permits network use for normal Settings acquisition. `offline` denies outbound IP network operations in the app process and its descendants using the Seatbelt rule in `egress.sb`. The self-test proves an unconfined same-host listener accepts and the inherited child rejects both its loopback and non-loopback address. `mixed` permits the port of the protected fixture on the same host. Seatbelt's `localhost` matcher includes the host's own non-loopback interface, so the mixed scope is host-local plus exact port. The durable approval still has to bind to the explicitly configured `127.0.0.1` destination. The demo socket controls make no off-device requests.

Before each offline boot the native libproc monitor must observe a live synthetic loopback peer and the inherited Seatbelt control must deny a connection to the same host's non-loopback address. The app then runs under that exact Seatbelt deny policy. The monitor reads the installed executable's process identity and samples connected IP sockets for it and its descendants. The witness requires clean samples covering the actual persisted attempt intervals. It records sampled peers and kernel policy enforcement. Cumulative packet totals require a separate measurement. Keep the case pending if the monitor loses coverage, detects a non-loopback peer, or cannot observe the exact app.

## Model cases

After importing or directly acquiring each exact case, use `verify-snapshot` with its corresponding case ID. In Home select the installed named model using **Model or tier**, with the model label shown by the exact candidate. The source names **Model or tier**, **Effort**, **Message the workspace coordinator**, **Send message**, **Attach images or files**, **JSON reply**, and **Thinking off**. For an already open desired session preserve its pin. The durable observations must match the expected catalogue identity regardless of the choice label.

```sh
python3.12 -B "$controller/campaign.py" recipe --work "$work" --case qwen4-q4 \
  --phase home --name q4-home --model-label '<exact Q4 choice in the Home picker>' \
  --tool-label '<safe read-only synthetic session tool available to this owner>'
python3.12 -I "$runtime/scripts/ci/inference_metal_launcher.py" --wait-seconds 900 -- \
  python3.12 -B "$controller/campaign.py" session --repo "$repo" --work "$work" \
    --mode offline --name q4-home-boot --script private/q4-home.json
```

The generated Home scripts perform the declared effort sweep, normal streaming, structured reply, and Qwen4 Q4 thinking-off control. They open the attachment picker and pause for the exact `plan/authorized-red-square.png`; the captured owner intent and artifact digest still govern the image witness. If the native panel's controls cannot be reached from the target process, use that checkpoint. The AX stream watcher records hashes under the native Preview captions. Before relying on the separate reasoning witness, verify that the candidate exposes the reasoning and visible answer separately in its AX tree. A tool attempt passes only with a native `ToolCallsReady`, one `Completed` transcript result, and matching continuation hashes. If the synthetic session exposes no read-only tool, use an ordinary synthetic work session with its existing allowlist and record that route's same proofs. Never treat an action request alone as an effect.

For a completed Home response, the generated steps set `ownerReply`. They wait
for the successful `workspace.reply` operation to name the matching local
attempt in its final settlement. This keeps intermediate tool-window attempts
from advancing the script. The stream watcher retains updates from the final
attempt's observed interval. The explicit `ToolCallsReady` step still identifies
the earlier provider attempt that requested the tool.

For Q4 and Qwen3.8 full cases additionally open the same tool conversation after a clean restart. Use `recipe --phase recovery` only when you can reopen the original session at its checkpoint. Capture the exact new attempt and replayed tool digest. Use the released full controls for Qwen3.8; its thinking-off role is optional unless an explicit compatible owner request is available. For Qwen4 Q8 and BF16 use the shortened scope with its one declared effort. Don't run untracked variants.

For the full capacity role, use an approved synthetic Work coordinator card with the actual `plan/coordinator-input.txt`. Submit through the owning planning or implementation entry point, then collect an exact rooted native `Planning` or `Implementation` attempt. The native rendered input and actual reserved output must reach 16,384. If the first submission falls short, retry on a fresh synthetic attempt with more innocuous text through the same entry point and use the actual measured receipt. Do not write a context artifact or token count directly into the database.

For each cancel role open the intended Work card and obtain its controls using **Show run controls**. With an eligible synthetic root, run a script with `mark`, `press` of `Start`, and `{ "op": "stop-work", "workRoot": "<root id>", "snapshot": "<exact model id>" }`. The controller waits for the exact local request to reach `Dispatched`, invokes **Stop**, and reads the settled cancellation. The repo capture independently verifies the exact `runs.stop` operation. Observe the no-late-output and no-late-tool evidence over the cancellation window. Initial Work card creation, approval, or readiness setup may need its native owner UI when the required settings or modal cannot be reached from AX.

## Device and mixed cases

For the same-boot switch, select the two full snapshots in separate synthetic turns and retain the native attempt ordering and device release/load telemetry from the same process. The read-only controller's SQL can prove the attempts and the frozen verifier checks quiescence. A physical release timestamp needs an independent observation at the device boundary. An RSS drop alone cannot establish its ordering. The actual refusal must report `LocalMemoryUnavailable` with measured required and available bytes from the normal runtime guard. Use ordinary supported request and device conditions, leaving this role pending when the actual guard does not refuse. No memory-pressure simulator is included.

For the DW-470 AC3 positioned failure use a dedicated, verified Q4 registration inside `offline-profile/model-snapshots`. After `mark` and sending a long normal Q4 generation, run this step:

```json
{"op":"disturb","name":"q4-lookup","verified":"q4-original","shard":"ngram-table-00001-of-00003.safetensors"}
```

It waits for the Q4 `Dispatched` attempt and an actual `Streaming response` AX anchor, then atomically renames the owned shard on the same volume. The pinned runtime checks the live path against the already-open file identity. The controller refuses linked, shared, unverified, or unexpected files. Wait for native failure and normal close, capture the named attempt and durable Missing state, and then run:

```sh
python3.12 -B "$controller/campaign.py" restore --repo "$repo" --work "$work" \
  --name q4-lookup --shard ngram-table-00001-of-00003.safetensors --missing-capture q4-missing
python3.12 -B "$controller/campaign.py" verify-snapshot --repo "$repo" --work "$work" \
  --mode offline --case qwen4-q4 --name q4-restored
```

The controller checks the saved digest and restores the same bytes without changing shared storage. Start the same profile, use **Check files** for that same registration, and run a new completed native Q4 request. Capture the final device profile with both attempt IDs and the remaining switch/refusal roles. If the observed runtime never checks the disturbed shard before the request ends, retain the failed trial and leave the role pending. After obtaining its genuine Missing receipt, restore exactly as above. If a trial does not reach Missing, recover the disposable profile by returning its untouched saved file while the app is stopped. Keep the trial separate from proof evidence.

For mixed routing start the existing `stream_provider.py` in a separate approved runner command with a frozen W03/W09 manifest, a selected local port, and `--protected-routing-trace`. Put the trace directly under `work/evidence`, start it before the local turn, and preserve its graceful stop record. Configure only normal Compatible Chat at the responder's `http://127.0.0.1:<port>/v1` in the disposable **mixed** profile. A `session --mode mixed` invocation requires `--fixture-port <port> --fixture-trace "$work/evidence/responder.jsonl"`. It checks that the live trace binds the exact local destination before the app starts. Generate locally, then choose the fixture route in the same Home session. The native owner must review the exact persisted proposal and choose **Approve exact proposal** through the normal screen. Capture both attempts with `--approval-id <disclosure-id>` and retain the sanitized trace. This phase accepts only the fixture, requires no public credentials, and keeps the fixture authorization visibly separate from an action that would disclose real user data.

## Receipt assembly

```sh
python3.12 -B "$controller/campaign.py" capture --repo "$repo" --work "$work" \
  --mode offline --name q4-native --attempt '<first attempt>' --attempt '<second attempt>'
python3.12 -B "$controller/campaign.py" compose --work "$work" \
  --map private/observations-map.json --name observations
python3.12 -B "$controller/campaign.py" seal --repo "$repo" --work "$work" \
  --observations observations --name receipt
```

The map follows the existing `observations.json` contract but replaces each `profile` and named `witnesses` reference object with its simple filename in `evidence`. `compose` calculates the digests. Each receipt uses the exact fields in DevWorks `tools/validation/README.md`, including nested file hashes for the missing snapshot capture, verified repair, and responder trace. Use `pending` with a short reason code for an unobserved case. The existing verifier determines the final status. Raw AX values and app logs stay in `private` and are never needed to upload the final receipt.
