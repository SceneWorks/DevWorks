# Recorded evaluations and verification limits

Recorded evaluation measures durable evidence without running a model or mutating the work under test. The available `evals.grade` operation persists its own report; `evals.results` reads reports with current scope and bounded evidence. A supplied suite snapshot is the measurement for that run, not an activated gate or permission to rewrite acceptance criteria.

Choose the exact session/work, suite and evidence source supported by the current operation contract. Reports retain source identity, evaluator/suite versions, coverage and actual outcomes. Distinguish a failed behavior, a grader error, missing/unvalidated evidence, and an inconclusive result. A closed conversation or an agent's success statement is not verified completion.

Activate a suite to record the approved measurement. To grade a specific recorded session, submit its suite snapshot with `evals.grade`. Activating a managed suite does not schedule grading. Do not repeatedly grade mutable evidence and present it as a comparable historical measurement. Use the report's source/suite identity when comparing results.

## Inspect task costs

Open a recorded session result in Evals and choose **Show whole-task quality and cost**. Select a physical attempt to inspect its model, purpose, price basis, usage and gaps. The outcome belongs to the selected grade. For managed work, totals include the coordinator and child assignments under the same root through the grading boundary. Multiple session reports can describe the same root, so avoid adding their totals. Costs reflect the original grading snapshot. Older grades without a snapshot cannot provide this breakdown. Very large Home reports retain totals when individual attempts exceed the storage limit.

Elapsed time spans the task, including waits. Concurrent workers can overlap. Local inference time sums local transport durations. Input tokens already include cache reads and writes. Recovery costs are part of the total. Check whether prices are reported charges, estimates, subscription equivalents or local usage. A missing price leaves the total unavailable. A single unsuccessful task has no cost per success. Estimating break-even requires comparable runs, optimization expense and an observed task frequency.

Inspect individual trial and rubric evidence for separate execution and judge costs. Trial duration covers the execution that saved the receipt, which can reuse earlier work after interruption. Older receipts may lack timing and managed tool counts.

## External MCP command reports

Use `evals.grade_mcp_command` with the project, the command ID from History, and a suite snapshot. Use `evals.mcp_results` to read the saved reports for that command. Each report identifies the client, project, command and recorded decision. It keeps available historical client and server settings revisions and marks the overall revision context Mixed.

A tool-success check names the exact recorded DevWorks operation, such as `issues.edit`. Use `*` to check any recorded operation. The evaluator checks the command's linked journal for asynchronous effects and follows an indexing receipt to its client-owned runs when it can verify every repository in the receipt. Unresolved effects have explicit ungraded outcomes, and only passes and failures enter the rate. Historical-field checks can read the recorded operation, decision, schema revision and subject identity. Transcript-dependent checks report `evidence_unavailable`.

When the host configures an automatic suite, DevWorks grades completed and stopped command evidence across restart. An effect that is still running is revisited on a later pass. Repeated observation of the same command, suite and evidence reuses its report.

## Inspect suites and results

Open **Evals** under **Intelligence** and choose a suite. Enter a known suite ID in **Open suite history** to read authorized revisions and reports after a suite is retired. Pick a revision to see its exact definition, case files, graders and accepted exceptions. **Read this revision in Help** opens that revision's captured `SUITE.md`, including the instructions and reported limits that shipped with it.

Results follow the project selector. With no project selected, Evals shows reports from workspace sessions. Use **Selected revision only** to limit the report list, and **Older results** to extend the trend across more reports. Each row preserves its source and measurement digest. Two rows can share a suite revision and still use different supplied measurements. Compare graded and eligible counts before comparing rates.

Expand a result and its failing check to inspect the recorded evidence, the source entry and its revision attribution, and any exception accepted for that exact instance. The failure stays visible with its original outcome after an exception is accepted. The Approvals inspection shows the evaluated comparison, its coverage and its current evidence status when the proposal carries one.

Agent tools use the same `evals.suites`, `evals.suite`, `evals.suite_history`, `evals.suite_results`, `evals.grade`, `evals.grade_mcp_command` and `evals.draft_suite` operations. Their existing tool access and project reach govern which requests are available. An agent can propose its exact draft. A person's decision is required for adoption or an exception.

### Run an approved suite on demand

Select the project and the active suite revision. Choose a model, repetition count, output token ceiling and spending limit in **Run suite on demand**. **Get run estimate** shows the expected trial, rubric and recorded counts and the estimated cost. If an input changes, get a fresh estimate before starting. The same permitted operations are available to agents through `evals.suite_run_estimate`, `evals.start_suite_run` and `evals.suite_run`.

Use **Suite run history** to compare campaign verdicts and coverage by revision. Select a saved run or enter its ID to inspect it. Use **Inspect suite run** to check the saved state, usage, spending and available evidence references. The run shows whether it started on demand, for a proposal or from a scheduled job. Open a trial receipt, rubric vote or recorded report to read its verdict, coverage and durable source references. The same evidence is available through `evals.suite_run_evidence`. A spending-limited run may pause when the remaining budget cannot cover another attempt.

### Evaluate proposals and schedule a suite

In **Suite run policy**, select the model, repetitions, output token limit and spending limit for this project and suite. Enable the policy and select **Evaluate new matching proposals**, then save it. The policy applies when a new matching proposal is created. Add a live assignment ID for Managed Auto when the host has a qualified signed worker for the approved cases.

To schedule the suite, open **Jobs**, choose the same project and create a **Maintenance** job with capability `evals.schedule_suite_run`. Set the normal schedule and timezone. In **Arguments (JSON)**, provide `projectId`, `suiteId`, `suiteRevision`, `modelId`, `repetitions` and `maxTokens`. Use decimal strings for the revision, repetitions and output token limit. Scheduled runs report usage and cost and have no spending limit.

## Eval suites

An eval suite is a folder kept apart from the skills, roles and other subjects it measures. Shared suites are read in place from `~/.agents/evals` and never written. DevWorks keeps its own suites in the `evals` folder of its data folder. A suite folder holds:

- `SUITE.md`, its documentation, with four sections: `## What it measures`, `## Graders` (a `### <check id>` part for every check, with a `Checks:` line saying what it checks and a `Cannot check:` line saying what it cannot), `## How to run` and `## Reading results`;
- `suite.json`, the subjects it measures (`measures`) and its deterministic checks (`checks`);
- `exceptions.json`, the exceptions a person accepted, which only DevWorks writes;
- cases, graders, rubrics and fixtures under `cases/`, `graders/`, `rubrics/` and `fixtures/`. Any other file is a document.

A folder that is missing a section, a grader note or a valid `suite.json` is not recorded, and the listing does not show it. A suite never holds a skill (`SKILL.md`). A skill proposal whose files hold a suite (`SUITE.md` or `suite.json`) is refused, so one proposal never changes both a subject and the suite that measures it.

Every change makes a new, unchangeable revision. `evals.suites` lists each suite with its origin (shared, harness or package), its location, its active revision and its latest revision. `evals.suite` reads one revision, and `evals.suite_history` lists every revision with its author, rationale and approval outcome.

- **A person's change** (`evals.draft_suite`) is approved and active at once. A change to a shared suite becomes a DevWorks suite of the same name.
- **An agent's change** is a draft that changes nothing. The agent proposes its exact revision with `evals.propose_suite`. Only after a person approves that proposal in Approvals does `evals.activate_suite` make it active.
- **A change made in a suite folder on disk** is recorded as a revision that waits for a person to confirm it with `evals.activate_suite`. The previous revision stays active until then. A folder change that alters `exceptions.json` is never confirmed.
- **A person can restore** an earlier approved revision with `evals.activate_suite`. A package revision can be restored while its exact package version is enabled.

### Suites contributed by packages

A package author declares an `EvalSuite` contribution with its own qualified ID and a bundle-relative `directory` in manifest schema revision 4. List the directory's files and their digests in the normal manifest inventory. Use `PackageContribution` subjects in `suite.json` and give each subject the exact ID of a different, non-suite contribution in the same package version. Use a tool-success check naming one of those subjects so the recorded call identifies the contribution being measured. Package suite assets are read as data from the verified installation. Keep executable files, skill manifests, exception files and assets already used by the package's contributions, schemas or Help outside the suite directory.

The suite list shows the package version, manifest digest, contribution ID and bundle location in `packageOrigin` at eval schema revision 34. Installation makes the suite a draft. Use `evals.propose_suite` to review its exact revision separately, then approve it in Approvals. Each new package version starts with its own draft. Disabling the package, a project opt-out or uninstall removes it from the corresponding current list. History keeps the package version for every revision. Captured documents and fixtures remain workspace evidence governed by artifact permissions. Use `evals.accept_exception` to record a person's exception on an active package suite.

Only a person can accept an exception, with `evals.accept_exception`. It names the check, the matched instance (session, sequence, entry and kind) and a reason. DevWorks records the exception with the person as its approver in a new approved, active revision. An exception for an unknown check, or a second exception for the same instance, is refused. An agent's later draft keeps the accepted exceptions unchanged.

## Model-graded rubrics

An explicit rubric run sends each vote through the configured judge model. Its report identifies the rubric revision, judge settings, sampled population and vote split. Read the reasons for each output alongside the split. A missing or malformed ballot leaves the instance ineligible for an approval gate.

The judge sees the outputs in a random order that DevWorks records for each instance. Human calibration uses the same presentation. The report shows how many human labels agreed with the judge, how many were collected, and how many people gave their verdict blind. A change to the rubric, judge model or settings needs its own calibration. A model verdict with visible producer identity remains available for inspection and cannot gate approval.

Recorded automatic grading does not run live votes. Unit and integration tests use scripted model responses.

See [Git and delivery](help:git-delivery), [Readiness](help:features), [History](help:overview), and [Capability reference](help:capability-reference).

## Find improvement opportunities

Select a project in **Evals**, expand **Improvement opportunities**, and choose **Find recurring work**. The search covers closed sessions and stopped assignments. A pattern needs evidence from two distinct tasks. Multiple child sessions under one root contribute one task. The list ranks patterns by supporting tasks, then by reported spend, official estimates, configured estimates, result size and occurrence count.

Expand a pattern to inspect its calls, source sessions, outcomes, revision evidence and price coverage. The search compares recorded arguments and results. Changed inputs, different results mixed revision evidence and checks required by a relevant suite cannot establish an unchanged read. A result of at least 64 KiB can nominate a size investigation. A separate model attempt with a reported charge of at least one cent that repeats a fixed query can nominate an execution-policy experiment. Each amount covers the entire physical attempt, which may also have done other work. Matched trials must establish whether a proposed change saves money or preserves quality.

### Run an optimization

Expand a nominated pattern and choose **Configure optimization for this opportunity**. Select the active approved revision of a suite and one of its measured subjects. For a skill, role or procedure, enter the installed instruction ID. For a build, enter the approved managed update proposal ID. Choose the routed actor model. Use separate suite cases for training, validation and sealed confirmation. Place each case at `cases/<split>/<workflow>/<lineage>.json` using `train`, `validation` or `sealed` for the split. Prefix a critical workflow with `critical-`.

To evaluate where a revision helps, use `cases/<split>/<family>/<phase>/<role>/<lineage>.json`. For example, `cases/train/issue/implementation/worker/trace.json` identifies a worker implementing a standalone issue. Use public assignment facts you know before the turn. A native assignment identifies its family from its feature or task record. Use `feature` for a feature, `task` for a feature task and `issue` for a standalone task. Project Dreaming uses `dreaming/dreaming/dreaming` for the family, phase and role. One campaign holds the model fixed. Use a separate campaign and independent confirmation cases to compare the same edit on another model.

Training records wins, losses, resource savings and uncertainty for each group. A group needs the declared minimum number of paired cases and an improvement within the declared limits. Validation checks each eligible group again without changing its membership. You can include an explicitly shareable frozen fixture from another project in validation to check transfer. Its project and results stay visible separately. Only local cases determine the ranking for this project. A successful transfer check does not authorize use in that project. Confirmation binds the selected groups and reserves the sealed split before running eligible cases. A scope edit needs a fresh confirmation split.

An approved role revision applies only to matching native turns. An explicit model or effort choice, an ambiguous assignment, missing scope data or a change to the build, route or effective role keeps the current role instructions in effect. Suites using the shorter path still support controlled comparisons. They supply no role or phase evidence for scoped delivery.

Set the generation, time, output token and spending limits. One million USD millionths equals one dollar. Under **Qualification criteria**, choose the resource to measure, the maximum per task, the allowed average increase and the minimum saving. Specify the required quality gain, allowed quality and subgroup losses, confidence level and minimum paired cases before requesting an estimate.

Choose **Estimate calls and spend**. Review the exact request, estimated expense, maximum calls and case coverage. **Edit settings** returns to the form for a new estimate. **Authorize spending and start** creates the run under the reviewed limits.

Open **Compare execution policies** to test delivery with the active instructions. Choose retrievable references, deltas, relevant skill sections, resolved operation summaries, stable cache prefixes or compaction timing. The optimizer compares each selection and the combined selection against unchanged delivery. Later generations try adding the remaining strategies to the retained choice. Repeated reads count toward the cost. Provider cache savings require measured usage. Context strategies can apply in native agent turns and project Dreaming. Recapture an exact original under current permissions when a reference no longer resolves. Mandatory instructions, tool schemas and errors remain available. Clear all switches to generate text proposals or test a signed build.

Choose **Guarded actions** independently to compare preplanned tool calls. A dependent call uses fixed arguments and a verified result from an earlier call. The broker still checks permission and approval. Denial or cancellation stops the chain. An uncertain effect stays on hold across restarts when the destination cannot prove its outcome. Check the destination and reconcile the original action before attempting it again. Review receipts for the earlier decision and every dispatched action. A skipped decision has no model charge.

In **Optimization runs**, choose **Resume one optimization step** to advance the saved run. Inspect its generations, trial evidence, usage, scope and qualification result as it progresses. **Cancel optimization** requests a stop. After restarting DevWorks, select the same project and choose **Inspect latest optimization**, or enter the saved run ID and choose **Inspect run**. An optimization records proposed changes for separate review. Active instructions and builds continue to use their approved revisions.

### Capture an optimized training example

Under **Local training permissions**, select a successful training trial and approve its replay. A qualified example can supply a fresh draw through the original approved route. Select a trusted local directory with regular files named `policy.json` (the DW-F23 PolicyIdentity), `config.json` and `tokenizer.json`. Qwen 3.8 also uses `chat_template.jinja`. Qwen 4 uses the temporal patch size in its vision configuration. These files identify the sampler and verify its prompt. They do not load weights or switch the serving model.

Set a draw number and a separate spending limit in millionths of a US dollar. Choose **Capture fresh scored example**. Keep the number unchanged when checking a completed draw. After a failed draw, inspect usage before choosing a new number. A provider must attest to the same policy and report scored tokens for each turn. Ordinary chat responses cannot supply training data. Refusal or revocation blocks further use of the example. The handoff retains the task lineage, harness revision, dataset and scored sampler identity. Keep validation cases, sealed cases and relatives of their lineages out of training. DevWorks records a reason when an example is ineligible.

### Separate a harness change from an adapter change

Inspect a finished optimization made with the frozen local base. Expand **Compare harness and adapter effects**. Choose another approved suite that measures the same subject with fresh sealed cases. Enter the qualified adapter route ID. DevWorks checks the installed build, base and opt-in adapter before dispatch. It retains the original default model.

Each case runs four times. Read the arms in this order.

1. Original harness with the base model.
2. Candidate harness with the base model.
3. Original harness with the adapter.
4. Candidate harness with the adapter.

The interaction is the harness effect with the adapter minus the harness effect without it. A positive quality difference means more passes. A negative resource difference means less consumption. Check coverage, critical losses and uncertainty before interpreting a mean. The report cannot authorize adoption. If no harness qualified, **Run isolated diagnostic** freezes an exploratory candidate and reports measurements only.

### Compare planning, context and guarded actions

Inspect a finished instruction optimization and expand **Compare five matched policies**. Choose a separate active, approved suite for the same subject. Use fresh sealed sandbox cases labeled implementation, debugging, review, planning, delivery, Dreaming and recovery. Select the exact context strategies to test. Set the comparison spending limit and choose **Estimate comparison calls and spend**. Review the estimate and select **Authorize spending and run five matched conditions**. If DevWorks reports that the estimate has changed, inspect the run and request a new estimate before authorizing it. Trials use isolated fixtures and the parent's approved model route. Production writes and messages are unavailable.

| Condition | What runs |
| --- | --- |
| A | Original harness |
| B | Planning candidate |
| C | B with the selected context strategies |
| D | C with guarded actions |
| E | A with guarded actions |

Open **Five matched policies result** to inspect the planning effect (B−A), context effect (C−B), guarded actions after planning and context (D−C), and guarded actions alone (E−A). Read paired wins and losses, coverage, uncertainty, per-case receipts and usage together. Check the **Inference route** when reading an effect. Local and hosted inference require separate runs with independent sealed evidence. Cache, elapsed and cost measurements apply to the recorded route and fixtures. Workflow labels group sandbox cases. Demonstrating live workflow coverage requires native workflow receipts. Demonstrating deployment gains requires comparable production outcomes.

Use **Cancel comparison** to stop a running comparison. After an interruption, inspect the original run and choose **Resume five matched conditions** for its frozen plan while time and budget remain. A result marked **Diagnostic only** comes from a parent campaign without a qualified harness. A completed comparison supplies evidence for inspection. The active revision changes only through its separate approval path.

### Review, monitor and restore a revision

Choose **Open optimization reviews** and inspect the exact candidate, baseline, scope, limits and case evidence in **Decisions**. Approve the reviewed revision or reject the proposal. For a managed build, use **Review managed installation** and follow the normal install and restart approvals. An approval override keeps the recorded evaluation verdict and the reason for proceeding visible.

Check **Production monitoring** for comparable task counts, regressions and limits. Inspect a regression notification before choosing **Confirm restore of reviewed baseline**. Restore requires the exact reviewed state and a compatible baseline. A newer edit or an incomparable cohort can prevent a restore offer.
