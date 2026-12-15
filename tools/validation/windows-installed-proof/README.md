# Installed Windows CUDA qualification

Run the registered **Native desktop accessibility qualification** workflow manually
on protected `main`. Select `local-cuda-discovery`, the completed
`windows-test-installer.yml` run ID that published the native CUDA proof
artifact from `main`, and that package's full source SHA. The controller can be newer
than the package when the package source is an ancestor. The existing
`all`, `linux`, and `windows` targets retain their accessibility fixtures.

GitHub schedules the installed job in the DevWorks-only
`devworks-interactive-cuda` group. Its workflow allowlist must include
`desktop-accessibility-qualification.yml@refs/heads/main` and
`windows-test-installer.yml@refs/heads/main`. Keep the shared GPU group
unavailable to DevWorks.

Discovery admits the exact same-repository artifact by ID, SHA-256 and receipt.
The native lease and unsigned per-user MSI procedure check the CUDA toolkit,
GPU and runtime pin. The installed app launches through the normal Start
shortcut on an interactive desktop. Discovery opens Settings, Models, and Chat
without downloading, importing, or sending anything. A clean close must leave
zero inference attempts and snapshot registrations. The artifact contains the
redacted host admission, exact plan and allowlisted native control observations.
A runner service in Windows Session 0 fails admission before install.

For a control repeated across local model cards, set `modelRow` on the UI
selector to the exact accessible model heading, such as `Qwen4-35B-A3B Q4`.
Pair it with the control's exact name and type, such as `Import folder` and
`Button`. The operator selects the control between that heading and the next
model heading or **Provider models** in the same window. A hidden or ambiguous
row fails selection.
Open an import or repair folder picker with `pickerInvoke`, select the source
by its `snapshotImportRoots` key, then join the picker before checking files.
For example, after opening **Settings → Models**:

```json
[
  {"op":"ui","action":"invoke","selector":{"name":"Import folder","type":"Button","modelRow":"Qwen4-35B-A3B Q4"},"pickerInvoke":"q4"},
  {"op":"ui","action":"selectFolder","picker":"q4","snapshotFolder":"qwen4-q4"},
  {"op":"joinPicker","name":"q4"}
]
```

The controller verifies the visible folder dialog and its controls belong to
the installed app before submitting the configured path. A completed picker
confirms selection. Use the snapshot verifier to confirm the import.

For the synthetic attachment test, open **Attach images or files** with
`pickerInvoke` and pass its key as `picker` to `selectAttachment`, with
`preparedFile` set to `authorized-red-square.png`. Join that picker and wait
for the exact attachment chip in the composer before sending.

Give the `set` action for **Message the workspace coordinator** a unique
`tag` such as `q4-stream-prompt`. Mark the start of the turn before sending. Use
`{"op":"awaitOwnerReply","name":"q4-stream","startedMark":"q4-stream-start","promptTag":"q4-stream-prompt","case":"qwen4-q4"}`
to wait for the exact local attempt that settles the owner reply. A normal
reply can complete intermediate provider windows before its final settlement.
After a clean close, a capture role can use `{"ownerReply":"q4-stream"}` in
its `attempts` map. Add `"serialTool": true` to that role mapping to capture
the one prior tool attempt in the marked owner reply's native session, boot,
and route. Use the ordinary Work **Start** control after a phase mark, then
`stopWork` with the mark as `startedMark`, exact `project` and `title`, model
`case`, unique `name`, and receipt `file`. The controller presses **Stop** only
while the exact rooted request is dispatched and waits for durable cancellation
and device quiescence. After close, use `{"stoppedWork":"<name>"}` in the capture
roles. Record late publications and tool effects from separate observations.

For capacity, set the synthetic Work description from the prepared
`coordinator-input.txt`, then mark the ordinary **Start** action. Use
`awaitWorkCompletion` with the same `project`, `title`, `case`, `startedMark`
and unique `name`. The controller waits for the exact Work execution to
complete and selects a physically quiescent local attempt at the plan's
minimum measured prompt plus reserved response tokens. After clean close,
use `{"completedWork":"<name>"}` in the capacity capture role.

Use `startObserve` before sending the preview prompt and `endObserve` after the
owner reply settles. Expand **Reasoning** during the full model cases. After a
clean close and `capture`, use `previewWitness` with the observer name, profile
capture, attempt role, the name recorded by `awaitOwnerReply` as `ownerReply`,
case and output `file`. Supply a distinct `reasoningFile` for full cases. The
witness requires one live conversation in the observed interval and counts
distinct section hashes without copying the private UI journal.

For a separately approved learned dispatch, select `local-cuda-campaign`
and include an approved `cuda_free_mib` at or above the exact catalogue load
floor. Request workspace headroom in addition to that floor. The runner owner
provisions `DEVWORKS_CUDA_PROOF_CONFIG_DIR` beneath the executing dev-host
runner directory. Below it, use a directory named for the package's source
SHA with the following files.

- `manifest.json` contains `kind: "DW-592WindowsCampaign"`,
  `schemaVersion: 1`, `source`, `runtimeCommit` and a `files` map from each
  other filename below to its reviewed SHA-256.
- `offline.json` and `mixed.json` contain `kind: "DW-592WindowsPhase"`,
  `schemaVersion: 1`, the exact `source` and `runtimeCommit`, `mode: "campaign"`,
  `syntheticCaseOnly: true`, the approved containment evidence path, and ordered
  `steps`. Use `sourceVolume` and `snapshotImportRoots` for independently
  staged official sources. The mixed phase uses an independently installed
  profile and reuses the first phase's sealed plan and held device identity.
- `observations.json` maps each case to `state: "pending"` with a short blocker
  `code`, or `state: "observed"` with `profile`, `attempts` keyed by required
  role, `witnesses` keyed by required check, and applicable `effortAttempts` and
  `expectedRemoteClassification`. Use the native [proof schema](../README.md).
  A captured profile's role map comes from the phase's `capture` action.

The workflow accepts identifiers and memory capacity. Prepare the campaign's
synthetic text, UI Automation selectors and native witness arrangements on the
runner. A UI selector specifies the exact accessible name and type or automation
ID. Campaign operations include ordinary launch/restart/close, UI actions,
profile capture, snapshot verification, and the protected loopback responder.
The responder must use the existing frozen workload manifest. The exact approved
loopback destination must be visible for the ordinary owner approval action.
Use `selectLoopbackModel` to select `scripted-stream-0` from the registered
`DW-F22 Synthetic Preview` connection. The controller verifies its saved
endpoint against the live fixture, then the native picker confirms the selected
model label.

In the authorized synthetic mixed phase, start the frozen fixture before the
marked local reply. Mark and send a separate tagged prompt after selecting the
fixture model in the same conversation. Use `approveLoopback` with the
completed `localReply` name, remote `startedMark` and remote `promptTag`,
with `approveSyntheticLoopback` enabled in the reviewed phase configuration.
The controller checks the tagged reply's pending disclosure, opens its exact
approval detail, verifies the displayed review binding and checks the fixture
trace before invoking the approval. Use `awaitLoopbackReply` with the same mark
and tag to record the settled remote `name`. Stop the fixture after settlement.
After closing the profile, capture the local and remote `ownerReply` roles with
`"approval": "unique-approved-loopback"` to capture the exact reviewed approval
and all associated remote windows for the mixed verifier.

Use `DEVWORKS_CUDA_PROOF_WITNESS_DIR` on dev-host for independently observed
`DW-472Observation` and `DW-472Offline` witnesses under the exact source
directory. Plan and desktop hashes must match before the controller copies them
into the private evidence assembly directory. The published result retains the
verified attempt IDs, case states and final seal. The full profile, raw UI
values, installer and fixture inputs stay outside the artifact.

On package sources predating the JSON reply, explicit Thinking off, and durable
protected-route controls, use discovery. The learned controller checks those
requirements before launching the app. Neither workflow branch dispatches a
model run as part of ordinary CI or installer preparation.

## Windows campaign custody and controls

When the Windows local application data drive cannot hold an official
snapshot, add `--profile-storage-work` to the installed CUDA package
qualification command and pass the campaign's private work directory under
`DEV_HOST_ROOT`. After the MSI layout passes verification, the installer
wrapper assigns the disposable profile its own directory there. The Start
shortcut retains its profile argument and the controller measures the
resolved storage. The wrapper closes the exact app and uninstalls the MSI,
then removes its junction and data. It keeps the scope in the private work
directory if cleanup needs to be retried.

Discovery includes a boolean-only readiness receipt for the interactive desktop,
Base Filtering Engine, Windows Firewall, active profile coverage, WFP success and
failure auditing, and Security-log readability. Discovery does not exercise
network controls or load an installed model.

For a learned dispatch, place the reviewed `custody.json` beside the offline,
mixed, and observations files and add its SHA-256 to `manifest.json`.
The controller stages those four files and the manifest into a fresh owner-only
DACL directory, records the actual staged digests, and consumes only those copies.
`custody.json` contains `kind: "DW-592WindowsCustody"`,
`schemaVersion: 1`, `source`, `runtimeCommit`, `desktopSha256`,
`packageReceiptSha256`, the exact unsigned qualification `profileName`
(`DevWorks CUDA Qualification <package run ID>-<attempt> Data`),
`ownerApproved: true`, `firewallRule`, `offlineProbeSteps`,
`mixedProbeSteps`, and the approved `positionTableShard` filename from the
exact CUDA Qwen 4 Q4 catalogue.

The runner owner pre-provisions an enabled Windows Firewall rule named
`DevWorks-DW472-<reviewed identifier>` for the specific run/attempt MSI's
`devworks-desktop.exe` path. Use outbound Block on every profile, interface,
protocol, and port. Its remote addresses must cover all non-loopback IPv4
and IPv6. Filtering Platform Connection success and failure auditing and
read access to the Security log must already be active. Preserve log
retention over the entire job. The procedure queries the effective policy
and logs, and performs no Firewall, auditing, or system network changes.

If the interactive account cannot read Security, keep that account limited.
The operator can run an administrator-owned copy of
`windows-audit-witness.ps1` beside the same reviewed
`windows-egress.ps1`. Give it the installed desktop path and SHA-256, exact
profile and firewall rule, limited account SID and interactive session, a
fresh directory under this host's managed runner storage, a 32-character
lowercase hex session value, and a deadline in minutes. Bind the same
`directory` and `session` in the optional `auditWitness` object in
`custody.json` before sealing the campaign inputs. The operator owns the
response files. The test account can only read them and submit requests for
the bound install. The witness confirms the live process before the probes,
then checks the same audit interval after it exits.

Use `-HealthOnly` with a separate fresh directory for the preflight. A
`health` request must read a real marker and complete an empty scoped query
while auditing is off. This does not count as a positive or negative WFP
control. For the learned test, arrange a separate host-side deadline to
restore the original audit setting and remove the exact qualification
firewall rule if the controller or SSH session ends. Stop the witness and
remove its exchange directory after the test. Ordinary discovery uses
neither the exchange directory nor the operator witness.

The first desktop boot uses normal **Settings → Provider connections → Add
OpenAI-compatible endpoint**, then **New connection name**, **New connection
endpoint**, **Add connection**, and the exact row's **Test connection**.
Use the two synthetic names `DW-472 blocked control` and `DW-472 loopback control`.
Use `$controlBlocked` and `$controlLoopback` as the exact text values for
the two endpoints.
After adding a connection, use the `disclosure` action on its exact `Details of …`
button. Set `value` to `true` before **Test connection** and `false` before opening
the other row. The driver checks the resulting native state. An older installed
build may need one Space press on the exact focused button to reach that state.
The button's credential-free account inspection performs GET
`<endpoint>/models`. The negative target is the reserved TEST-NET address
`192.0.2.1` at a fixed unused port. The positive target is the controller's
loopback HTTP metadata responder. The installed PID, exact executable
device path and approved data-directory argument must match. The procedure
observes a native WFP Block for the negative target. It matches the native
loopback Permit's source port to a successful HTTP request accepted during
the same boot. An allowed non-loopback
event or missing audit boundary fails the campaign. For each offline case use
`egressWitness` after the last clean close to write that case's scope receipt
from the observed interval. The capture proof checks attempt times and PIDs.

For a campaign that restarts the desktop, include `restartProbeSteps` in
`custody.json` using the sequence in `windows-controller.py`'s
`restart_probe_steps`. It opens Settings and Provider connections, then
expands each existing synthetic probe row in turn and presses **Test
connection**. The responder keeps its original port across the campaign.
Each new process needs its own WFP events and loopback HTTP request. The
controller verifies fresh check results on the same two stored connection IDs
and endpoints before proceeding.

For the device case, use `verify` for Qwen 4 Q4 before the fault turn. Mark
the attempt's start and use `disturbPositionTable` with `startedMark` while that
same installed model shows **Streaming response**. The controller confirms
one live native dispatched attempt and renames just the approved, verified,
non-reparse, single-link shard within the disposable profile. The native fault
must settle, and a normal close and `capture` must show the same registration
as Missing. Use `awaitOwnerFault` with the marked turn, exact model and
`fault: "LocalSnapshotUnreadable"` before closing. Capture the observed
attempt with `{"ownerFault": "<observation name>"}`. The same wait can
observe `LocalMemoryUnavailable` on a verified model through a normal
owner request.

Restart the same profile, use **Repair by import** with the
original independently staged source and wait for Ready. `recordRepair`
takes `missingProfile`, `verifiedFile`, and `unreadableWitness` and checks
all restored bytes through the existing verifier. Complete a fresh turn,
close and capture, then call `repairWitness` with `restoredProfile`,
`attemptRole`, and `file`. The device case seal validates publication order and
identity. If Windows will not rename the active file or that turn does not
touch it, the proof cannot claim the fault; choose a real observed suitable
turn on the dedicated host. The procedure leaves the shared snapshot
source untouched.

The native log format is documented in Microsoft's
[Windows Filtering Platform audit reference](https://learn.microsoft.com/en-us/windows/security/threat-protection/auditing/audit-filtering-platform-connection).
