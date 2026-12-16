# Harness optimization and evidence

The native Evals panel sends scoped commands to the engine's optimization worker. The worker owns the campaign and binds its journals, trials, budgets and evidence to the project, owner, approved suite and actual route. Use [Evals Help](../help/topics/evaluations.md) for the owner controls.

```mermaid
flowchart TD
    Usage["Task outcomes and physical attempt receipts"] --> Opportunity["Rank scoped recurring work"]
    Opportunity --> Authorize["Review estimates and authorize a bounded campaign"]
    Authorize --> Train["Isolated training trials and no-change control"]
    Train --> Train
    Train --> Scope["Freeze candidate and baseline fallback with training-derived scope"]
    Scope --> Validation["Select on separate validation cases"]
    Validation --> Seal["Reserve a fresh sealed split for confirmation"]
    Seal --> Qualification{"Quality, resource and critical gates pass"}
    Qualification -->|Yes| Review["Decisions reviews exact revision and scope"]
    Qualification -->|No or inconclusive| Retain["Keep approved baseline"]
    Review -->|Approve| Runtime["Apply to matching native decisions"]
    Review -->|Reject| Retain
    Runtime --> Monitor["Monitor comparable production cohorts"]
    Monitor -->|Measured harm| Notify["Notify and offer exact baseline restore"]
    Notify -->|Confirmed and compatible| Retain
    Monitor -->|Permitted evidence| Opportunity
    Train -->|Approved and eligible| Dataset["DW-F23 redaction, dataset freeze, replay and scored capture"]
    Qualification --> Compare["Explicit A–E run on a separate sealed suite"]
    Compare --> Evidence["Route-specific contrasts, costs and receipts"]
```

For policy delivery the engine resolves the approved scope from available public facts before the decision. The policy path checks route, role, build and effective revisions. Unknown or drifted inputs use the approved baseline. Keep explicit owner choices effective. Context projections represent authorized originals and preserve mandatory instructions, schemas and errors. If an observation becomes stale or unavailable, restore authorized fresh context and attribute recovery reads and inference. Compare context changes on the same route within a trial.

```mermaid
flowchart TD
    Plan["Model records fixed action arguments and typed prerequisite"] --> Guard{"Receipt and current state verify prerequisite"}
    Guard -->|Ambiguous or failed| Model["Return the decision to the model"]
    Guard -->|Verified| Broker["Broker rechecks scope, budgets, versions and approval"]
    Broker -->|Denied or cancelled| Stop["Stop dispatch"]
    Broker -->|Authorized| Dispatch["Record action identity and dispatch"]
    Dispatch -->|Receipt| Linked["Link physical receipt to prior decision"]
    Dispatch -->|Outcome uncertain| Check{"Can destination reconcile or guarantee idempotency"}
    Check -->|Yes| Reconcile["Reconcile original effect before any retry"]
    Check -->|No| Hold["Hold for human reconciliation across restart"]
```

## Native validation runbook

Run this procedure in a disposable native profile and retain the acceptance manifest and receipt IDs with the campaign evidence. Record the exact feature commit, installed build digest, profile type, project, route identity, suite revisions and policy request. Distinguish a scripted provider response through native code, live local inference and live hosted inference in every result row. Record which required scenario remains unmeasured if a route, artifact or acceptance input is unavailable.

1. **Reconcile economics and discovery (E1, E2).** In **Evals**, inspect whole-task quality and cost for overlapping child attempts, retries, fallback, missing pricing and a failed root. Reconcile physical attempt IDs against the usage ledger. Check cache treatment, tools, elapsed time, local inference duration, priced cost, recovery, cost per success and separate judging and optimization expense. A missing price, zero successes or a missing task frequency can leave a derived quantity undefined. Trace ranked repeated reads or graph calls through distinct successful and stopped tasks to the scoped revisions. Confirm required verification and changed inputs are excluded.
2. **Prove campaign isolation and recovery (E3).** Review the call and spend estimate. Use a harmless disposable repository and stateful substitutes for external writes and messages. Verify a forbidden production destination is refused even with the owner's ordinary permissions. Run at least two generations with a rejected alternative, retained parent and a no-change case. Record parent, hypothesis, diff, budget and outcome. Reopen after interruption and verify no duplicate trial effects or reset spend. Cover cancellation, denied access and budget exhaustion. For executable changes bind the reviewed managed build and use the native signed-artifact qualification separately.
3. **Freeze selection and eligibility (E4, E9).** Declare objectives, resource caps, critical checks, minimum gains, confidence, noninferiority and subgroup limits before running. Match lineage, seed capability, snapshots, fixtures, tool schemas, model, budgets and graders except for the declared treatment. Keep training, validation and confirmation disjoint, including related lineages. Learn scope on training from task family, phase, role, project and model, then test transfer on an independent project if available. Select on validation and reserve confirmation once. A critical loss, incomplete or inconclusive result blocks qualification. A scope edit consumes fresh confirmation. Keep validation and sealed outcomes outside recursive proposal feedback.
4. **Measure the five conditions (E5, E6, E9).** Use the completed text parent and a separate approved suite with fresh sealed sandbox cases labeled implementation, debugging, review, planning, delivery, Dreaming and recovery. Each label categorizes a fixture. Attach actual native workflow receipts to claims of live coverage and comparable production outcomes to claims of deployment gains. The suite structure also requires training and validation cases. Choose a nonempty context policy and review the separate comparison estimate and cap. Confirm that a changed estimate requires fresh authorization before any trial starts. Resume only the exact saved plan. Keep B's planning candidate fixed for C and D. Compare C with D using the same context policy and compare A with E using the same original harness. Report B−A, C−B, D−C and E−A separately per route, with paired wins and losses, coverage, uncertainty, measured cost and receipts. For DW-669, run only local Qwen 4 35B-A3B on MLX. Use BF16 throughout, or document why BF16 is infeasible and start the entire comparison with Q8. Exclude Q4 and hosted inference. Follow the [local campaign procedure](../../tools/validation/README.md#run-the-dw-669-local-campaign). Inspect original and delivered context, cache tokens and refetches, and exercise changed files, revocation and fallback. Resume interruption on the exact frozen plan before its remaining time or spend expires. Report a no-win result as such.
5. **Reconcile guarded execution (E6).** Inspect receipt linkage, fixed arguments, prerequisites and effective permission at dispatch. Cover success, failed prerequisite, changed evidence, revocation, approval, cancellation and restart after dispatch. Where a destination cannot prove the outcome or guarantee idempotency, resume twice and verify the original action stays visible without a second dispatch. Check that the broker preserves authority limits and that skipped decisions add no synthetic provider usage.
6. **Verify training eligibility (E7).** Trace one approved redacted training example to its frozen dataset, replay, qualified sampler and scored draw. Carry task, model, harness and dataset provenance. Check split relatives, sensitive material and revoked examples remain out. Reuse the four-condition harness-by-base-or-qualified-adapter evidence when available. Keep diagnostic trials, opt-in serving and production adoption distinct.
7. **Exercise exact review and restore (E8).** Record the reviewed binding, rejected proposal, approved revision, applicable turn, fallback turn, comparable monitoring result, notification and explicit restore. Check newer edits, build or data incompatibility and confounding prevent an unsafe restore. Keep owner overrides and EVAL-05 verdicts. If the candidate loses or the evidence is inconclusive, leave it inactive. For lifecycle coverage, use a separately labeled controlled approved fixture and report its receipts apart from learned provider evidence.

The five-condition report supports diagnosis. Production adoption uses the existing exact-revision approval and qualification flow. Keep signed execution evidence, provider economics, scripted scenario receipts and controlled lifecycle results attached to their own acceptance claims.
