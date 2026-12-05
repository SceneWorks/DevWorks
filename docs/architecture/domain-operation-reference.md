# Domain operation field reference

2 November 2026 · Candidate schemas, not production service acceptance. This reference is generated from the same explicit source as the native DTOs and coverage register. Read [the normative contracts](domain-operation-contracts.html) for scope, admission, results, faults and recovery. Optional fields use `?T`; all ordinary records/actions reject unknown fields. `Items`, `NonEmpty`, `Rows`, `Page`, text, counters, money and descriptor-bound JSON are defined there.

All 417 qualified operations have typed input/result candidates. Existing input selectors retain their earlier schemas. The host must apply selected operation/mode, current authority and semantic rules; schema validity alone cannot authorize or complete work.

## Operation families

### Projects

**Owner:** WorkService. Project boundaries and repository membership are revisioned. Archive fences work; delete only app records and requires concrete confirmation where destructive. Permanent purge uses a complete revision-bound manifest; only a native Human confirms, scoped managed-byte recovery completes honestly, shared history and source resources remain.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `projects.list` | **Query**<br>`scope`: `DataScope`<br>`page`: `PageRequest`<br>`lifecycle`: `?LifeState` | `Page<ProjectRecord>` |
| `projects.get` | **Query**<br>`projectId`: `ProjectId` | `ProjectRecord` |
| `projects.create` | **Command**<br>`name`: `Label`<br>`description`: `Content`<br>`repositoryIds`: `Items<Id>`<br>`initialPlan`: `?AtomicWorkPlan`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `ProjectRecord` |
| `projects.edit` | **Command**<br>`projectId`: `ProjectId`<br>`expectedRevision`: `Revision`<br>`changes`: `ProjectPatch` | `ProjectRecord` |
| `projects.membership` | **Command**<br>`projectId`: `ProjectId`<br>`expectedRevision`: `Revision`<br>`repositoryIds`: `Items<Id>` | `ProjectRecord` |
| `projects.archive` | **Command**<br>`projectId`: `ProjectId`<br>`expectedRevision`: `Revision`<br>`proposalId`: `?Id` | `ProjectRecord` |
| `projects.restore` | **Command**<br>`projectId`: `ProjectId`<br>`expectedRevision`: `Revision`<br>`proposalId`: `?Id` | `ProjectRecord` |
| `projects.delete` | **Command**<br>`projectId`: `ProjectId`<br>`expectedRevision`: `Revision`<br>`proposalId`: `?Id` | `ProjectRecord` |
| `projects.prepare_purge` | **Command**<br>`projectId`: `ProjectId`<br>`expectedRevision`: `Revision`<br><br>**Schema revisions** 6 ([revision 6 input](contracts/domain-request.r6.schema.json)) | `ProjectPurgeManifest` |
| `projects.purge_manifest` | **Query**<br>`projectId`: `ProjectId`<br>`manifestId`: `Id`<br>`expectedRevision`: `Revision`<br>`page`: `PageRequest`<br><br>**Schema revisions** 6 ([revision 6 input](contracts/domain-request.r6.schema.json)) | `ProjectPurgeManifestPage` |
| `projects.purge` | **Command**<br>`projectId`: `ProjectId`<br>`manifestId`: `Id`<br>`expectedRevision`: `Revision`<br>`expectedDigest`: `Digest`<br>`expectedProjectRevision`: `Revision`<br>`confirm`: `bool`<br><br>**Schema revisions** 6 ([revision 6 input](contracts/domain-request.r6.schema.json)) | `ProjectPurgeManifest` |
| `projects.purge_status` | **Query**<br>`projectId`: `ProjectId`<br>`manifestId`: `Id`<br><br>**Schema revisions** 6 ([revision 6 input](contracts/domain-request.r6.schema.json)) | `ProjectPurgeManifest` |

### Features

**Owner:** WorkService. Features own their plan. One active approved plan plus at most one pending revision; no independent plan work item or user-facing version management. Draft edits/approval requests/rejection preserve the active plan and eligible execution. Exact human approval atomically replaces it; current authority/controls and affected task checks still apply.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `features.list` | **Query**<br>`projectId`: `ProjectId`<br>`page`: `PageRequest`<br>`statusIds`: `Items<Id>`<br>`repositoryIds`: `Items<Id>`<br>`text`: `?Text`<br>`detailLevel`: `DetailLevel`<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `Page<WorkRecord>` |
| `features.get` | **Query**<br>`workId`: `Id`<br>`detailLevel`: `DetailLevel`<br>`detailPage`: `?PageRequest`<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `WorkRecord` |
| `features.create` | **Command**<br>`projectId`: `ProjectId`<br>`creation`: `FeatureCreation`<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `Page<WorkRecord>` |
| `features.edit_plan` | **Command**<br>`featureId`: `RootId`<br>`expectedRevision`: `Revision`<br>`plan`: `PlanDraft`<br>`budget`: `?FeatureBudgetInput`<br>`clearBudgetProposal`: `?bool`<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `WorkRecord` |
| `features.prioritize` | **Command**<br>`projectId`: `ProjectId`<br>`expectedQueueRevision`: `Revision`<br>`orderedWorkIds`: `?NonEmpty<Id>`<br>`placement`: `?QueuePlacement`<br><br>**Schema revisions** 1, 2 ([revision 2 input](contracts/domain-request.r2.schema.json)) | `MutationSummary` |
| `features.dependencies` | **Command**<br>`featureId`: `RootId`<br>`expectedRevision`: `Revision`<br>`replacement`: `DependencyReplacement`<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `WorkRecord` |
| `features.request_plan_approval` | **Command**<br>`featureId`: `RootId`<br>`expectedRevision`: `Revision`<br>`planRevision`: `Revision`<br>`planDigest`: `Digest` | `ProposalRecord` |
| `features.edit` | **Command**<br>`workId`: `Id`<br>`expectedRevision`: `Revision`<br>`changes`: `FeaturePatch`<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `WorkRecord` |

### Issues

**Owner:** WorkService. Clear standalone issues may implement immediately under explicit Start. Remote publish/link preserves exact issue/repository identity and conflict observations.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `issues.list` | **Query**<br>`projectId`: `ProjectId`<br>`page`: `PageRequest`<br>`statusIds`: `Items<Id>`<br>`repositoryIds`: `Items<Id>`<br>`text`: `?Text`<br>`detailLevel`: `DetailLevel`<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `Page<WorkRecord>` |
| `issues.get` | **Query**<br>`workId`: `Id`<br>`detailLevel`: `DetailLevel`<br>`detailPage`: `?PageRequest`<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `WorkRecord` |
| `issues.create` | **Command**<br>`projectId`: `ProjectId`<br>`title`: `Label`<br>`description`: `Content`<br>`repositoryIds`: `Items<Id>`<br>`statusId`: `Id`<br>`priority`: `i32`<br>`featureId`: `?RootId`<br>`taskType`: `?WorkItemType`<br>`labels`: `?Items<Label>`<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `WorkRecord` |
| `issues.edit` | **Command**<br>`workId`: `Id`<br>`expectedRevision`: `Revision`<br>`changes`: `IssuePatch`<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `WorkRecord` |
| `issues.prioritize` | **Command**<br>`projectId`: `ProjectId`<br>`expectedQueueRevision`: `Revision`<br>`orderedWorkIds`: `?NonEmpty<Id>`<br>`placement`: `?QueuePlacement`<br><br>**Schema revisions** 1, 2 ([revision 2 input](contracts/domain-request.r2.schema.json)) | `MutationSummary` |
| `issues.publish` | **Command**<br>`issueId`: `RootId`<br>`expectedRevision`: `Revision`<br>`repositoryId`: `Id`<br>`expectedRemoteRevision`: `?Text`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `GithubIssueLinkResult` |
| `issues.link` | **Command**<br>`issueId`: `RootId`<br>`expectedRevision`: `Revision`<br>`repositoryId`: `Id`<br>`remoteIssueNumber`: `PositiveCounter`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `GithubIssueLinkResult` |

### Tasks

**Owner:** WorkService. ProjectTask belongs to one project and has an optional feature relationship. Standalone tasks are shown as issues and share the same stable work identity across task/issue entry points. Task/Issue wire tags cannot establish feature membership or execution authority. Feature-linked work stays in feature allocation; standalone work uses issue allocation/execution/usage/delivery. Assignment parentage is separate; no manual child-assignment Pause/Continue. Humans and agents share task priority and project-wide blocking-link operations. Cross-feature links do not change membership. Eligibility precedes descending priority and ascending queue rank; graph-cycle and current controls apply on every claim/dispatch.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `tasks.list` | **Query**<br>`projectId`: `ProjectId`<br>`page`: `PageRequest`<br>`statusIds`: `Items<Id>`<br>`repositoryIds`: `Items<Id>`<br>`text`: `?Text`<br>`detailLevel`: `DetailLevel`<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `Page<WorkRecord>` |
| `tasks.get` | **Query**<br>`workId`: `Id`<br>`detailLevel`: `DetailLevel`<br>`detailPage`: `?PageRequest`<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `WorkRecord` |
| `tasks.create` | **Command**<br>`projectId`: `ProjectId`<br>`title`: `Label`<br>`description`: `Content`<br>`repositoryIds`: `Items<Id>`<br>`parentId`: `?RootId`<br>`statusId`: `Id`<br>`priority`: `i32`<br>`taskType`: `?WorkItemType`<br>`labels`: `?Items<Label>`<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `WorkRecord` |
| `tasks.edit` | **Command**<br>`workId`: `Id`<br>`expectedRevision`: `Revision`<br>`changes`: `TaskPatch`<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `WorkRecord` |
| `tasks.prioritize` | **Command**<br>`projectId`: `ProjectId`<br>`featureId`: `?RootId`<br>`expectedQueueRevision`: `Revision`<br>`priority`: `i32`<br>`orderedTaskIds`: `?NonEmpty<Id>`<br>`placement`: `?QueuePlacement`<br><br>**Schema revisions** 1, 2 ([revision 2 input](contracts/domain-request.r2.schema.json)) | `MutationSummary` |
| `tasks.move` | **Command**<br>`taskId`: `Id`<br>`expectedRevision`: `Revision`<br>`statusId`: `Id`<br>`expectedWorkflowRevision`: `Revision`<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `WorkRecord` |
| `tasks.assign` | **Command**<br>`taskId`: `Id`<br>`expectedRevision`: `Revision`<br>`assignmentId`: `?AssignmentId`<br>`clearAssignment`: `bool`<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `WorkRecord` |
| `tasks.dependency_links` | **Command**<br>`taskId`: `Id`<br>`expectedRevision`: `Revision`<br>`replacement`: `DependencyReplacement`<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `WorkRecord` |
| `tasks.acceptance_evidence` | **Command**<br>`taskId`: `Id`<br>`expectedRevision`: `Revision`<br>`criteria`: `NonEmpty<AcceptanceCriterion>`<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `WorkRecord` |
| `tasks.sync_plan` | **Command**<br>`featureId`: `RootId`<br>`expectedPlanRevision`: `Revision`<br>`expectedTaskSetRevision`: `Revision`<br>`tasks`: `PlanItems<TaskPlanEntry>`<br>`projectPlan`: `?AtomicWorkPlan`<br>`stagedProjectPlan`: `?ArtifactRef`<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `Page<WorkRecord>` |
| `tasks.set_feature` | **Command**<br>`taskId`: `Id`<br>`expectedRevision`: `Revision`<br>`featureId`: `?RootId`<br>`clearFeature`: `bool`<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `WorkRecord` |

### Workflows

**Owner:** ConfigurationService. Status identities are stable; occupied removal and reassignment is one transaction. Allocation reads the resulting current workflow.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `workflows.list` | **Query**<br>`projectId`: `ProjectId`<br>`page`: `PageRequest`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `Page<StatusRecord>` |
| `workflows.create_status` | **Command**<br>`projectId`: `ProjectId`<br>`expectedWorkflowRevision`: `Revision`<br>`label`: `Label`<br>`category`: `Label`<br>`afterStatusId`: `?Id`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `StatusRecord` |
| `workflows.rename_status` | **Command**<br>`projectId`: `ProjectId`<br>`statusId`: `Id`<br>`expectedRevision`: `Revision`<br>`label`: `Label`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `StatusRecord` |
| `workflows.order` | **Command**<br>`projectId`: `ProjectId`<br>`expectedWorkflowRevision`: `Revision`<br>`orderedStatusIds`: `NonEmpty<Id>`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `Page<StatusRecord>` |
| `workflows.reassign_and_remove` | **Command**<br>`projectId`: `ProjectId`<br>`expectedWorkflowRevision`: `Revision`<br>`removeStatusId`: `Id`<br>`destinationStatusId`: `Id`<br>`expectedAffectedWorkDigest`: `Digest` | `MutationSummary` |

### Next Work

**Owner:** WorkService. Atomically claim only eligible current work with host ownership/fence. Automatic feature claim requires approved implementation; claim is not Continue.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `next_work.claim_project_queue` | **Command**<br>`projectId`: `ProjectId`<br>`expectedQueueRevision`: `Revision`<br>`leaseMs`: `PositiveCounter`<br>`repositoryId`: `?Id`<br>`taskType`: `?WorkItemType`<br>`label`: `?Label`<br>`another`: `?bool`<br>`idempotencyKey`: `?Label`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `AllocationSelection` |
| `next_work.claim_feature_task` | **Command**<br>`rootId`: `RootId`<br>`expectedTaskSetRevision`: `Revision`<br>`leaseMs`: `PositiveCounter`<br>`repositoryId`: `?Id`<br>`taskType`: `?WorkItemType`<br>`label`: `?Label`<br>`another`: `?bool`<br>`idempotencyKey`: `?Label`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `AllocationSelection` |
| `next_work.inspect_claim` | **Query**<br>`claimId`: `Id`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `AllocationClaimRecord` |
| `next_work.release_claim` | **Command**<br>`claimId`: `Id`<br>`expectedFence`: `Counter`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `AllocationClaimRecord` |
| `next_work.inspect_queue` | **Query**<br>`projectId`: `ProjectId`<br>`featureId`: `?Id`<br><br>**Schema revisions** 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `AllocationQueueSnapshot` |

### Runs

**Owner:** ControlService. Only root controls change desired execution. No agent/schedule may resume a human pause without current explicit authorization.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `runs.start` | **Command**<br>[Existing input schema](contracts/command-request.schema.json)<br>{'pointer': '/command/kind', 'equals': 'runs.start'}<br><br>**Schema revisions** 1, 20 ([revision 20 input](contracts/command-request.schema.json)) | `RootSnapshot` |
| `runs.pause` | **Command**<br>[Existing input schema](contracts/command-request.schema.json)<br>{'pointer': '/command/kind', 'equals': 'runs.pause'}<br><br>**Schema revisions** 1, 20 ([revision 20 input](contracts/command-request.schema.json)) | `RootSnapshot` |
| `runs.continue` | **Command**<br>[Existing input schema](contracts/command-request.schema.json)<br>{'pointer': '/command/kind', 'equals': 'runs.continue'}<br><br>**Schema revisions** 1, 20 ([revision 20 input](contracts/command-request.schema.json)) | `RootSnapshot` |
| `runs.redirect` | **Command**<br>`rootId`: `RootId`<br>`expectedControlRevision`: `Revision`<br>`message`: `Content`<br>`attachments`: `Items<ArtifactRef>` | `MutationSummary` |
| `runs.inspect` | **Query**<br>[Existing input schema](contracts/query-request.schema.json)<br>{'pointer': '/query/kind', 'equals': 'runs.inspect'}<br><br>**Schema revisions** 1, 20 ([revision 20 input](contracts/query-request.r3.schema.json)) | `RootSnapshot` |
| `runs.stop` | **Command**<br>`rootId`: `RootId`<br>`expectedControlRevision`: `Revision` | `OperationRef` |
| `runs.eligibility` | **Query**<br>[Existing input schema](contracts/query-request.schema.json)<br>{'pointer': '/query/kind', 'equals': 'runs.eligibility'}<br><br>**Schema revisions** 1, 20 ([revision 20 input](contracts/query-request.r3.schema.json)) | `EligibilitySnapshot` |

### Agents

**Owner:** AgentSupervisor. Assignment ownership and parent scope are host-derived. Root cap is ten with no global cap. Inbox observation and acknowledgment confer no approval.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `agents.inspect` | **Query**<br>`assignmentId`: `AssignmentId` | `AgentRecord` |
| `agents.delegate` | **Command**<br>`rootId`: `RootId`<br>`expectedControlRevision`: `Revision`<br>`taskIds`: `Items<Id>`<br>`roleId`: `Id`<br>`instruction`: `Content`<br>`sourceCheckpointId`: `?Id` | `AgentRecord` |
| `agents.messages` | **Command**<br>`recipientAssignmentId`: `AssignmentId`<br>`messageClass`: `MessageClass`<br>`content`: `Content`<br>`attachments`: `Items<ArtifactRef>` | `AgentMessage` |
| `agents.post` | **Command**<br>`sessionId`: `?Id`<br>`projectId`: `?ProjectId`<br>`body`: `Content`<br>`messageKind`: `?RetainedMessageKind`<br>`itemId`: `?RootId`<br>`featureId`: `?RootId`<br>`resourceName`: `?Text`<br>`toSessionId`: `?Id`<br>`toHuman`: `?bool`<br>`blocking`: `?bool`<br>`inReplyToId`: `?Id`<br>`resolves`: `?RetainedMessageResolution`<br>`idempotencyKey`: `?Text`<br><br>**Schema revisions** 7 ([revision 7 input](contracts/domain-request.r7.schema.json)) | `RetainedPostResult` |
| `agents.receive` | **Command**<br>`sessionId`: `?Id`<br>`projectId`: `?ProjectId`<br>`cursor`: `?Cursor`<br>`includeRead`: `?bool`<br>`limit`: `?Revision`<br>`waitSeconds`: `?i32`<br><br>**Schema revisions** 7 ([revision 7 input](contracts/domain-request.r7.schema.json)) | `RetainedInboxResult` |
| `agents.ack` | **Command**<br>`sessionId`: `?Id`<br>`projectId`: `?ProjectId`<br>`messages`: `?Items<Id>`<br>`upTo`: `?Cursor`<br>`resolution`: `?RetainedMessageResolution`<br><br>**Schema revisions** 7 ([revision 7 input](contracts/domain-request.r7.schema.json)) | `RetainedAckResult` |
| `agents.history` | **Query**<br>`projectId`: `ProjectId`<br>`channel`: `?Text`<br>`itemId`: `?RootId`<br>`featureId`: `?RootId`<br>`resourceName`: `?Text`<br>`openOnly`: `?bool`<br>`toHuman`: `?bool`<br>`before`: `?Counter`<br>`limit`: `?Revision`<br><br>**Schema revisions** 7 ([revision 7 input](contracts/domain-request.r7.schema.json)) | `RetainedHistoryPage` |
| `agents.events` | **Query**<br>`projectId`: `ProjectId`<br>`after`: `?Counter`<br>`limit`: `?Revision`<br><br>**Schema revisions** 7 ([revision 7 input](contracts/domain-request.r7.schema.json)) | `RetainedEventPage` |
| `agents.inbox` | **Query**<br>`assignmentId`: `AssignmentId`<br>`page`: `PageRequest`<br>`unacknowledgedOnly`: `bool`<br>`direction`: `MessageDirection` | `Page<AgentMessage>` |
| `agents.acknowledge` | **Command**<br>`assignmentId`: `AssignmentId`<br>`messageId`: `Id`<br>`expectedRevision`: `Revision` | `AgentMessage` |
| `agents.checkpoint` | **Command**<br>`assignmentId`: `AssignmentId`<br>`expectedRevision`: `Revision`<br>`transcriptSequence`: `Counter`<br>`content`: `ArtifactRef` | `CheckpointRecord` |
| `agents.list` | **Query**<br>`projectId`: `ProjectId`<br>`liveOnly`: `bool`<br>`page`: `PageRequest`<br><br>**Schema revisions** 21 ([revision 21 input](contracts/domain-request.r21.schema.json)) | `AgentPage` |

### Sessions

**Owner:** ConversationService. Session identity, context epoch and native continuation belong to service. Query or conversation creation never starts/resumes work.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `sessions.list` | **Query**<br>`scope`: `DataScope`<br>`page`: `PageRequest`<br>`closed`: `?bool`<br><br>**Schema revisions** 1, 2, 33 ([revision 33 input](contracts/domain-request.r32.schema.json)) | `Page<SessionRecord>` |
| `sessions.get` | **Query**<br>`sessionId`: `Id`<br><br>**Schema revisions** 1, 2, 33 ([revision 33 input](contracts/domain-request.r32.schema.json)) | `SessionRecord` |
| `sessions.transcript` | **Query**<br>[Existing input schema](contracts/session-query-request.schema.json)<br>None<br><br>**Schema revisions** 1, 8 ([revision 8 input](contracts/session-query-request.schema.json)) | `TranscriptPage` |
| `sessions.briefing` | **Query**<br>`sessionId`: `Id`<br>`expectedContextEpoch`: `Counter`<br>`item`: `?RootId`<br>`paths`: `?PathSet`<br>`budgetTokens`: `?TokenBudget`<br><br>**Schema revisions** 1, 2 ([revision 2 input](contracts/domain-request.r2.schema.json)) | `Page<ContextSource>` |
| `sessions.append_message` | **Command**<br>[Existing input schema](contracts/session-command-request.schema.json)<br>None<br><br>**Schema revisions** 1, 2, 3, 33 ([revision 33 input](contracts/session-command-request.r3.schema.json)) | `SessionRecord` |
| `sessions.context_sources` | **Query**<br>`sessionId`: `Id`<br>`expectedContextEpoch`: `Counter`<br>`page`: `PageRequest` | `Page<ContextSource>` |
| `sessions.start` | **Command**<br>`scope`: `DataScope`<br>`rootId`: `?RootId`<br>`title`: `Label`<br><br>**Schema revisions** 1, 2, 33 ([revision 33 input](contracts/domain-request.r32.schema.json)) | `SessionRecord` |
| `sessions.end` | **Command**<br>`sessionId`: `Id`<br>`expectedRevision`: `Revision`<br><br>**Schema revisions** 1, 2, 33 ([revision 33 input](contracts/domain-request.r32.schema.json)) | `SessionRecord` |
| `sessions.append_screen_context` | **Command**<br>`sessionId`: `Id`<br>`screenId`: `Id`<br>`context`: `Text`<br><br>**Schema revisions** 23, 33 ([revision 33 input](contracts/domain-request.r32.schema.json)) | `SessionRecord` |

### Ui

**Owner:** NavigationContextService. Current screen context is bounded host observation, no hidden authority or inference call.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `ui.current_screen` | **Query**<br>No caller fields | `ScreenContext` |

### History

**Owner:** HistoryService. Append-only attributed lineage; scoped stable pagination. Receipt lookup uses exact durable result schema/artifact, never guesses unacknowledged completion.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `history.events` | **Query**<br>[Existing input schema](contracts/query-request.schema.json)<br>{'pointer': '/query/kind', 'equals': 'history.events'}<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/query-request.r3.schema.json)) | `HistoryPage<Event>` |
| `history.work_lineage` | **Query**<br>`rootId`: `RootId`<br>`page`: `PageRequest`<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `HistoryPage<LineageRecord>` |
| `history.git_links` | **Query**<br>`rootId`: `RootId`<br>`page`: `PageRequest`<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `HistoryPage<AttributedGitLink>` |
| `history.evidence_links` | **Query**<br>`rootId`: `RootId`<br>`page`: `PageRequest`<br><br>**Schema revisions** 1, 2 ([revision 2 input](contracts/domain-request.r2.schema.json)) | `HistoryPage<EvidenceLink>` |
| `history.operation_status` | **Query**<br>[Existing input schema](contracts/query-request.schema.json)<br>{'pointer': '/query/kind', 'equals': 'history.operation_status'} | `OperationRef` |
| `history.tool_usage` | **Query**<br>`rootId`: `?RootId`<br>`projectId`: `?ProjectId`<br>`workspace`: `?bool`<br>`page`: `PageRequest`<br><br>**Schema revisions** 1, 2 ([revision 2 input](contracts/domain-request.r2.schema.json)) | `UsagePage` |
| `history.command_receipt` | **Query**<br>[Existing input schema](contracts/query-request.schema.json)<br>{'pointer': '/query/kind', 'equals': 'history.command_receipt'}<br><br>**Schema revisions** 1, 6 ([revision 6 input](contracts/query-request.r3.schema.json)) | `ReceiptObservation` |

### Code

**Owner:** GraphService. Existing exact-view read DTOs and source result/citation contracts remain authoritative; visibility before traversal, no main/view fallback and no raw graph query escape.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `code.search` | **Query**<br>[Existing input schema](contracts/graph-read-request.schema.json)<br>{'pointer': '/query/kind', 'equals': 'Search'}<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/graph-read-request.r3.schema.json)) | `GraphPage` |
| `code.architecture` | **Query**<br>[Existing input schema](contracts/graph-read-request.schema.json)<br>{'pointer': '/query/kind', 'equals': 'Overview'}<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/graph-read-request.r3.schema.json)) | `GraphPage` |
| `code.dependency` | **Query**<br>[Existing input schema](contracts/graph-read-request.schema.json)<br>{'pointer': '/query/kind', 'equals': 'Traverse'}<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/graph-read-request.r3.schema.json)) | `GraphPage` |
| `code.impact` | **Query**<br>[Existing input schema](contracts/graph-read-request.schema.json)<br>{'pointer': '/query/kind', 'equals': 'NodeImpact'}<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/graph-read-request.r3.schema.json)) | `GraphPage` |
| `code.source` | **Query**<br>[Existing input schema](contracts/graph-read-request.schema.json)<br>{'pointer': '/query/kind', 'equals': 'Source'}<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/graph-read-request.r3.schema.json)) | `GraphPage` |
| `code.traverse` | **Query**<br>[Existing input schema](contracts/graph-read-request.schema.json)<br>{'pointer': '/query/kind', 'equals': 'Traverse'}<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/graph-read-request.r3.schema.json)) | `GraphPage` |
| `code.graph_scope_status` | **Query**<br>[Existing input schema](contracts/graph-read-request.schema.json)<br>{'pointer': '/query/kind', 'equals': 'ScopeStatus'}<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/graph-read-request.r3.schema.json)) | `GraphPage` |
| `code.overview` | **Query**<br>[Existing input schema](contracts/graph-read-request.schema.json)<br>{'pointer': '/query/kind', 'equals': 'Overview'}<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/graph-read-request.r3.schema.json)) | `GraphPage` |
| `code.nodes_by_file` | **Query**<br>[Existing input schema](contracts/graph-read-request.schema.json)<br>{'pointer': '/query/kind', 'equals': 'NodesByFile'}<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/graph-read-request.r3.schema.json)) | `GraphPage` |
| `code.node_detail` | **Query**<br>[Existing input schema](contracts/graph-read-request.schema.json)<br>{'pointer': '/query/kind', 'equals': 'Node'}<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/graph-read-request.r3.schema.json)) | `GraphPage` |
| `code.set_trust` | **Command**<br>[Existing input schema](contracts/index-command-request.schema.json)<br>{'pointer': '/command/kind', 'equals': 'SetTrust'}<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/index-command-request.r3.schema.json)) | `MutationSummary` |
| `code.file_impact` | **Query**<br>[Existing input schema](contracts/graph-read-request.schema.json)<br>{'pointer': '/query/kind', 'equals': 'FileImpact'}<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/graph-read-request.r3.schema.json)) | `GraphPage` |
| `code.graph_schema` | **Query**<br>[Existing input schema](contracts/graph-read-request.schema.json)<br>{'pointer': '/query/kind', 'equals': 'Schema'}<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/graph-read-request.r3.schema.json)) | `GraphPage` |
| `code.call_path` | **Query**<br>[Existing input schema](contracts/graph-read-request.schema.json)<br>{'pointer': '/query/kind', 'equals': 'Path'}<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/graph-read-request.r3.schema.json)) | `GraphPage` |
| `code.data_lineage` | **Query**<br>[Existing input schema](contracts/graph-read-request.schema.json)<br>{'pointer': '/query/kind', 'equals': 'DataLineage'}<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/graph-read-request.r3.schema.json)) | `GraphPage` |
| `code.consumers` | **Query**<br>[Existing input schema](contracts/graph-read-request.schema.json)<br>{'pointer': '/query/kind', 'equals': 'Consumers'}<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/graph-read-request.r3.schema.json)) | `GraphPage` |
| `code.publishers` | **Query**<br>[Existing input schema](contracts/graph-read-request.schema.json)<br>{'pointer': '/query/kind', 'equals': 'Publishers'}<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/graph-read-request.r3.schema.json)) | `GraphPage` |
| `code.snippet` | **Query**<br>[Existing input schema](contracts/graph-read-request.schema.json)<br>{'pointer': '/query/kind', 'equals': 'Source'}<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/graph-read-request.r3.schema.json)) | `GraphPage` |
| `code.repository_dependencies` | **Query**<br>[Existing input schema](contracts/graph-read-request.schema.json)<br>{'pointer': '/query/kind', 'equals': 'RepositoryDependencies'}<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/graph-read-request.r3.schema.json)) | `GraphPage` |

### Indexing

**Owner:** IndexCoordinator. Immutable staged views and current source fences; partial/canceled output cannot publish complete. Structural baseline survives optional semantic-tool absence.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `indexing.discover` | **Query**<br>`scope`: `DataScope`<br>`roots`: `Items<Id>`<br>`page`: `PageRequest` | `Page<RepositoryRecord>` |
| `indexing.index` | **Command**<br>`scope`: `DataScope`<br>`repositoryIds`: `NonEmpty<Id>`<br>`expectedSourceRevision`: `Revision`<br>`views`: `ViewSelection` | `IndexRunRecord` |
| `indexing.reindex` | **Command**<br>`scope`: `DataScope`<br>`repositoryIds`: `NonEmpty<Id>`<br>`expectedSourceRevision`: `Revision`<br>`views`: `ViewSelection` | `IndexRunRecord` |
| `indexing.refresh_overlay` | **Command**<br>[Existing input schema](contracts/index-command-request.schema.json)<br>{'pointer': '/command/kind', 'equals': 'RefreshOverlay'}<br><br>**Schema revisions** 1, 2 ([revision 2 input](contracts/index-command-request.r2.schema.json)) | `IndexRunRecord` |
| `indexing.retire_view` | **Command**<br>`viewId`: `Id`<br>`expectedRevision`: `Revision` | `MutationSummary` |
| `indexing.cancel` | **Command**<br>[Existing input schema](contracts/index-command-request.schema.json)<br>{'pointer': '/command/kind', 'equals': 'Cancel'} | `IndexRunRecord` |
| `indexing.status` | **Query**<br>`repositoryId`: `?Id`<br>`overlayId`: `?Id`<br><br>**Schema revisions** 1, 2 ([revision 2 input](contracts/domain-request.r2.schema.json)) | `RepositoryIndexStatus` |
| `indexing.runs` | **Query**<br>`scope`: `DataScope`<br>`repositoryId`: `?Id`<br>`states`: `?NonEmpty<IndexRunState>`<br>`kinds`: `?NonEmpty<IndexRunKind>`<br>`page`: `PageRequest`<br><br>**Schema revisions** 1, 2 ([revision 2 input](contracts/domain-request.r2.schema.json)) | `Page<IndexRunRecord>` |
| `indexing.configure_sources` | **Command**<br>`scope`: `DataScope`<br>`expectedRevision`: `Revision`<br>`config`: `IndexSourceConfig` | `MutationSummary` |

### Analysis

**Owner:** AnalysisService. All observations bind exact views and declared coverage; inferred links stay inferred. Model-assisted effects are explicit commands with usage.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `analysis.health` | **Query**<br>`scope`: `DataScope`<br>`views`: `ViewSelection`<br>`page`: `PageRequest`<br>`filters`: `Items<Label>`<br>`topHotspots`: `?Limit`<br>`runId`: `?Id`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `AnalysisRecord` |
| `analysis.cross_repo_links` | **Query**<br>`scope`: `DataScope`<br>`views`: `ViewSelection`<br>`page`: `PageRequest`<br>`filters`: `Items<Label>`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `AnalysisMetricPageResult` |
| `analysis.community_analysis` | **Command**<br>`scope`: `DataScope`<br>`views`: `ViewSelection`<br>`expectedSourceRevision`: `Revision`<br>`nodeIds`: `Items<Id>`<br>`batchLimit`: `Limit`<br>`resumeRunId`: `?Id`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `AnalysisRecord` |
| `analysis.status` | **Query**<br>`scope`: `DataScope`<br>`views`: `ViewSelection`<br>`page`: `PageRequest`<br>`filters`: `Items<Label>`<br>`runId`: `?Id`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `AnalysisRecord` |
| `analysis.clusters` | **Query**<br>`scope`: `DataScope`<br>`views`: `ViewSelection`<br>`page`: `PageRequest`<br>`filters`: `Items<Label>`<br>`projection`: `?AnalysisClusterProjection`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `AnalysisClusterPageResult` |
| `analysis.cluster_detail` | **Query**<br>`scope`: `DataScope`<br>`views`: `ViewSelection`<br>`page`: `PageRequest`<br>`clusterId`: `Id`<br>`filters`: `Items<Label>`<br>`legacyOrdinal`: `?Counter`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `ClusterRecord` |
| `analysis.link_and_detect` | **Command**<br>`scope`: `DataScope`<br>`views`: `ViewSelection`<br>`expectedSourceRevision`: `Revision`<br>`nodeIds`: `Items<Id>`<br>`batchLimit`: `Limit`<br>`resumeRunId`: `?Id`<br>`linkMode`: `?AnalysisLinkMode`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `AnalysisRecord` |
| `analysis.process_batch` | **Command**<br>`scope`: `DataScope`<br>`views`: `ViewSelection`<br>`expectedSourceRevision`: `Revision`<br>`nodeIds`: `Items<Id>`<br>`batchLimit`: `Limit`<br>`resumeRunId`: `?Id`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `AnalysisRecord` |
| `analysis.security` | **Query**<br>`scope`: `DataScope`<br>`views`: `ViewSelection`<br>`page`: `PageRequest`<br>`filters`: `Items<Label>`<br>`runId`: `?Id`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `AnalysisRecord` |
| `analysis.metrics` | **Query**<br>`scope`: `DataScope`<br>`views`: `ViewSelection`<br>`page`: `PageRequest`<br>`filters`: `Items<Label>`<br>`dotnetProject`: `?Label`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `AnalysisMetricPageResult` |
| `analysis.hotspots` | **Query**<br>`scope`: `DataScope`<br>`views`: `ViewSelection`<br>`page`: `PageRequest`<br>`filters`: `Items<Label>`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `AnalysisMetricPageResult` |
| `analysis.reanalyze` | **Command**<br>`scope`: `DataScope`<br>`views`: `ViewSelection`<br>`expectedSourceRevision`: `Revision`<br>`nodeIds`: `Items<Id>`<br>`batchLimit`: `Limit`<br>`resumeRunId`: `?Id`<br>`refreshMode`: `?AnalysisRefreshMode`<br>`includeAllSource`: `?bool`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `AnalysisRecord` |
| `analysis.synthesize` | **Command**<br>`scope`: `DataScope`<br>`views`: `ViewSelection`<br>`expectedSourceRevision`: `Revision`<br>`nodeIds`: `Items<Id>`<br>`batchLimit`: `Limit`<br>`resumeRunId`: `?Id`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `AnalysisRecord` |
| `analysis.fleet_health` | **Query**<br>`scope`: `DataScope`<br>`views`: `ViewSelection`<br>`page`: `PageRequest`<br>`filters`: `Items<Label>`<br>`maxHealth`: `?Finite`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `AnalysisMetricPageResult` |
| `analysis.archival_candidates` | **Query**<br>`scope`: `DataScope`<br>`views`: `ViewSelection`<br>`page`: `PageRequest`<br>`filters`: `Items<Label>`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `AnalysisMetricPageResult` |
| `analysis.file_hotspot` | **Query**<br>`scope`: `DataScope`<br>`views`: `ViewSelection`<br>`page`: `PageRequest`<br>`path`: `RelativePath`<br>`filters`: `Items<Label>`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `AnalysisMetricPageResult` |

### Schemas

**Owner:** SchemaService. Metadata-only structural persistence; native engine profile and credential capabilities explicit. No source row values retained.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `schemas.connections` | **Query**<br>`scope`: `DataScope`<br>`page`: `PageRequest`<br><br>**Schema revisions** 1, 5 ([revision 5 input](contracts/domain-request.r5.schema.json)) | `Page<SchemaConnection>` |
| `schemas.objects` | **Query**<br>`scope`: `DataScope`<br>`views`: `ViewSelection`<br>`connectionId`: `Id`<br>`kinds`: `Items<MetadataObjectKind>`<br>`parentId`: `?Id`<br>`text`: `?Text`<br>`page`: `PageRequest`<br>`objectId`: `?Id`<br><br>**Schema revisions** 1, 5 ([revision 5 input](contracts/domain-request.r5.schema.json)) | `Page<SchemaObject>` |
| `schemas.relationships` | **Query**<br>`scope`: `DataScope`<br>`views`: `ViewSelection`<br>`connectionId`: `Id`<br>`objectIds`: `Items<Id>`<br>`page`: `PageRequest`<br><br>**Schema revisions** 1, 5 ([revision 5 input](contracts/domain-request.r5.schema.json)) | `Page<SchemaRelation>` |
| `schemas.code_references` | **Query**<br>`scope`: `DataScope`<br>`views`: `ViewSelection`<br>`connectionId`: `Id`<br>`objectId`: `Id`<br>`page`: `PageRequest`<br><br>**Schema revisions** 8 ([revision 8 input](contracts/domain-request.r8.schema.json)) | `SchemaCodeReferencePage` |
| `schemas.index` | **Command**<br>`connectionId`: `Id`<br>`expectedRevision`: `Revision`<br>`testOnly`: `?bool`<br>`scope`: `?DataScope`<br><br>**Schema revisions** 1, 5 ([revision 5 input](contracts/domain-request.r5.schema.json)) | `IndexRunRecord` |
| `schemas.refresh` | **Command**<br>`connectionId`: `Id`<br>`expectedRevision`: `Revision`<br>`testOnly`: `?bool`<br>`scope`: `?DataScope`<br><br>**Schema revisions** 1, 5 ([revision 5 input](contracts/domain-request.r5.schema.json)) | `IndexRunRecord` |
| `schemas.remove_index` | **Command**<br>`connectionId`: `Id`<br>`expectedRevision`: `Revision`<br><br>**Schema revisions** 1, 5 ([revision 5 input](contracts/domain-request.r5.schema.json)) | `MutationSummary` |
| `schemas.configure` | **Command**<br>`scope`: `DataScope`<br>`connectionId`: `?Id`<br>`expectedRevision`: `?Revision`<br>`config`: `ConnectionConfig`<br>`action`: `?SchemaSourceAction`<br><br>**Schema revisions** 1, 5 ([revision 5 input](contracts/domain-request.r5.schema.json)) | `SchemaConnection` |

### Database

**Owner:** DataExecutor. Separate connection/role write authority; known read-only adapters, bounded sensitive results and observation-first uncertain commit handling.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `database.read` | **Query**<br>`scope`: `?DataScope`<br>`connectionId`: `Id`<br>`expectedConnectionRevision`: `Revision`<br>`statement`: `Content`<br>`parameters`: `Items<DbParameter>`<br>`rowLimit`: `Limit`<br>`timeoutMs`: `PositiveCounter`<br>`includeSchemaDigest`: `?bool`<br>`schemaPreview`: `?Content`<br><br>**Schema revisions** 1, 9 ([revision 9 input](contracts/domain-request.r9.schema.json)) | `DbReadResult` |
| `database.execute_write` | **Command**<br>`scope`: `?DataScope`<br>`connectionId`: `Id`<br>`expectedConnectionRevision`: `Revision`<br>`statement`: `Content`<br>`parameters`: `Items<DbParameter>`<br>`proposalId`: `?Id`<br>`timeoutMs`: `PositiveCounter`<br><br>**Schema revisions** 1, 9 ([revision 9 input](contracts/domain-request.r9.schema.json)) | `DbWriteResult` |
| `database.apply_migration` | **Command**<br>`scope`: `?DataScope`<br>`connectionId`: `Id`<br>`expectedConnectionRevision`: `Revision`<br>`migration`: `ArtifactRef`<br>`expectedSchemaDigest`: `Digest`<br>`proposalId`: `?Id`<br>`source`: `?DatabaseMigrationSource`<br><br>**Schema revisions** 1, 9 ([revision 9 input](contracts/domain-request.r9.schema.json)) | `DbWriteResult` |
| `database.direct_schema_change` | **Command**<br>`scope`: `?DataScope`<br>`connectionId`: `Id`<br>`expectedConnectionRevision`: `Revision`<br>`statement`: `Content`<br>`parameters`: `Items<DbParameter>`<br>`proposalId`: `?Id`<br>`timeoutMs`: `PositiveCounter`<br>`expectedSchemaDigest`: `?Digest`<br>`fallbackReason`: `?Content`<br><br>**Schema revisions** 1, 9 ([revision 9 input](contracts/domain-request.r9.schema.json)) | `DbWriteResult` |
| `database.configure_sensitive_columns` | **Command**<br>`connectionId`: `Id`<br>`expectedRevision`: `Revision`<br>`columnIds`: `Items<Id>`<br><br>**Schema revisions** 1, 5 ([revision 5 input](contracts/domain-request.r5.schema.json)) | `SchemaConnection` |
| `database.mysql_readonly_query` | **Query**<br>`scope`: `?DataScope`<br>`source`: `Text`<br>`sql`: `Content`<br>`limit`: `?i32`<br><br>**Schema revisions** 9, 10 ([revision 10 input](contracts/domain-request.r9.schema.json)) | `DatabaseLegacyRows` |
| `database.sensitive_columns` | **Query**<br>`connectionId`: `?Id`<br><br>**Schema revisions** 9 ([revision 9 input](contracts/domain-request.r9.schema.json)) | `DatabaseSensitiveRuleSet` |
| `database.edit_sensitive_column_rules` | **Command**<br>`connectionId`: `?Id`<br>`expectedRevision`: `Revision`<br>`edit`: `DatabaseSensitiveRuleEdit`<br><br>**Schema revisions** 9 ([revision 9 input](contracts/domain-request.r9.schema.json)) | `DatabaseSensitiveRuleSet` |

### Knowledge

**Owner:** KnowledgeService. Typed authored claims/entities/evidence with scope before traversal/ranking. Revisioned contradiction/retraction preserved; no raw internal SQL.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `knowledge.search` | **Query**<br>`scope`: `DataScope`<br>`text`: `Text`<br>`tags`: `Items<Label>`<br>`kinds`: `Items<KnowledgeKind>`<br>`page`: `PageRequest`<br>`entityLimit`: `Limit`<br>`claimLimit`: `Limit`<br>`states`: `?Items<KnowledgeLifecycle>`<br>`entryKinds`: `?Items<KnowledgeEntryKind>`<br>`source`: `?Label`<br>`stale`: `?bool`<br>`budgetTokens`: `?TokenBudget`<br><br>**Schema revisions** 1, 2, 3, 8, 30, 31 ([revision 31 input](contracts/domain-request.r31.schema.json)) | `KnowledgeSearchResult` |
| `knowledge.read` | **Query**<br>`scope`: `DataScope`<br>`claimId`: `Id`<br>`revision`: `?Revision`<br><br>**Schema revisions** 1, 2, 3, 8 ([revision 8 input](contracts/domain-request.r8.schema.json)) | `KnowledgeBundle` |
| `knowledge.record` | **Command**<br>`scope`: `DataScope`<br>`batch`: `KnowledgeBatch`<br><br>**Schema revisions** 1, 2 ([revision 2 input](contracts/domain-request.r2.schema.json)) | `KnowledgeWriteReceipt` |
| `knowledge.revise` | **Command**<br>`scope`: `DataScope`<br>`claimId`: `Id`<br>`expectedRevision`: `Revision`<br>`replacement`: `ClaimDraft`<br><br>**Schema revisions** 1, 2 ([revision 2 input](contracts/domain-request.r2.schema.json)) | `KnowledgeWriteReceipt` |
| `knowledge.relate` | **Command**<br>`scope`: `DataScope`<br>`subjectId`: `Id`<br>`predicate`: `Label`<br>`objectId`: `Id`<br>`evidenceIds`: `Items<Id>`<br><br>**Schema revisions** 1, 2 ([revision 2 input](contracts/domain-request.r2.schema.json)) | `KnowledgeWriteReceipt` |
| `knowledge.tag` | **Command**<br>`scope`: `DataScope`<br>`claimIds`: `NonEmpty<Id>`<br>`expectedRevisions`: `NonEmpty<RevisionedRef>`<br>`tags`: `Items<Label>`<br><br>**Schema revisions** 1, 2 ([revision 2 input](contracts/domain-request.r2.schema.json)) | `KnowledgeWriteReceipt` |
| `knowledge.verify` | **Command**<br>`scope`: `DataScope`<br>`claimId`: `Id`<br>`expectedRevision`: `Revision`<br>`reason`: `Content`<br>`evidenceIds`: `Items<Id>`<br>`sourceRevision`: `?Text`<br><br>**Schema revisions** 1, 2 ([revision 2 input](contracts/domain-request.r2.schema.json)) | `KnowledgeWriteReceipt` |
| `knowledge.retract` | **Command**<br>`scope`: `DataScope`<br>`claimId`: `Id`<br>`expectedRevision`: `Revision`<br>`reason`: `Content`<br>`evidenceIds`: `Items<Id>`<br><br>**Schema revisions** 1, 2 ([revision 2 input](contracts/domain-request.r2.schema.json)) | `KnowledgeWriteReceipt` |
| `knowledge.scope` | **Command**<br>`claimIds`: `NonEmpty<RevisionedRef>`<br>`destination`: `DataScope`<br><br>**Schema revisions** 1, 2 ([revision 2 input](contracts/domain-request.r2.schema.json)) | `KnowledgeWriteReceipt` |
| `knowledge.diagnostics` | **Query**<br>`scope`: `DataScope`<br>`sourceId`: `?Id`<br>`importSource`: `?ArtifactRef`<br>`importSchema`: `?SchemaRef`<br>`sourceLabel`: `?Label`<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `Page<Diagnostic>` |
| `knowledge.delete_by_source` | **Command**<br>`scope`: `DataScope`<br>`sourceId`: `?Id`<br>`expectedScopeRevision`: `Revision`<br>`previewDigest`: `Digest`<br>`proposalId`: `?Id`<br>`sourceLabel`: `?Label`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `MutationSummary` |
| `knowledge.delete_selected` | **Command**<br>`scope`: `DataScope`<br>`claims`: `NonEmpty<RevisionedRef>`<br>`proposalId`: `?Id` | `MutationSummary` |
| `knowledge.write_status` | **Query**<br>`writeId`: `Id`<br>`cursor`: `?Cursor`<br><br>**Schema revisions** 1, 2 ([revision 2 input](contracts/domain-request.r2.schema.json)) | `KnowledgeWriteReceipt` |
| `knowledge.subgraph` | **Query**<br>`scope`: `DataScope`<br>`query`: `KnowledgeQuery`<br><br>**Schema revisions** 1, 2, 3, 8 ([revision 8 input](contracts/domain-request.r8.schema.json)) | `KnowledgeBundle` |
| `knowledge.entity_bundle` | **Query**<br>`scope`: `DataScope`<br>`query`: `KnowledgeQuery`<br><br>**Schema revisions** 1, 2, 3, 8 ([revision 8 input](contracts/domain-request.r8.schema.json)) | `KnowledgeBundle` |
| `knowledge.entity_graph` | **Query**<br>`scope`: `DataScope`<br>`query`: `KnowledgeQuery`<br><br>**Schema revisions** 1, 2, 3, 8 ([revision 8 input](contracts/domain-request.r8.schema.json)) | `KnowledgeBundle` |
| `knowledge.claim_bundle` | **Query**<br>`scope`: `DataScope`<br>`query`: `KnowledgeQuery`<br><br>**Schema revisions** 1, 2, 3, 8 ([revision 8 input](contracts/domain-request.r8.schema.json)) | `KnowledgeBundle` |
| `knowledge.expand_frontier` | **Query**<br>`scope`: `DataScope`<br>`query`: `KnowledgeQuery`<br><br>**Schema revisions** 1, 2, 3, 8 ([revision 8 input](contracts/domain-request.r8.schema.json)) | `KnowledgeBundle` |
| `knowledge.render_summary` | **Query**<br>`scope`: `DataScope`<br>`query`: `KnowledgeQuery` | `ArtifactRef` |
| `knowledge.query` | **Query**<br>`scope`: `DataScope`<br>`query`: `KnowledgeQuery`<br><br>**Schema revisions** 1, 2, 3, 8 ([revision 8 input](contracts/domain-request.r8.schema.json)) | `KnowledgeBundle` |
| `knowledge.import_user_data` | **Command**<br>`scope`: `DataScope`<br>`source`: `ArtifactRef`<br>`schema`: `SchemaRef`<br>`previewDigest`: `Digest`<br><br>**Schema revisions** 1, 2 ([revision 2 input](contracts/domain-request.r2.schema.json)) | `KnowledgeWriteReceipt` |
| `knowledge.promote` | **Command**<br>`claimId`: `Id`<br>`expectedRevision`: `Revision`<br>`destination`: `DataScope`<br>`proposalId`: `?Id`<br>`action`: `?PromoteAction`<br>`address`: `?LessonAddress`<br>`reason`: `?Content`<br><br>**Schema revisions** 1, 2 ([revision 2 input](contracts/domain-request.r2.schema.json)) | `KnowledgeWriteReceipt` |
| `knowledge.challenge` | **Command**<br>`scope`: `DataScope`<br>`claimId`: `Id`<br>`expectedRevision`: `Revision`<br>`reason`: `Content`<br>`evidenceIds`: `Items<Id>`<br>`resolveChallengeId`: `?Id`<br>`outcome`: `?ChallengeOutcome`<br><br>**Schema revisions** 1, 2 ([revision 2 input](contracts/domain-request.r2.schema.json)) | `KnowledgeWriteReceipt` |
| `knowledge.tagged_lessons` | **Query**<br>`scope`: `DataScope`<br>`tags`: `NonEmpty<Label>`<br>`page`: `PageRequest`<br>`ruleStates`: `?Items<RuleState>`<br>`activity`: `?Label`<br>`view`: `?LessonView`<br><br>**Schema revisions** 1, 2, 3, 8 ([revision 8 input](contracts/domain-request.r8.schema.json)) | `Page<KnowledgeClaim>` |

### Dreaming

**Owner:** DreamingWorkflow. Checkpointed proposals, safe revert and no model polling while blocked. Human approval and root Continue remain distinct.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `dreaming.run` | **Command**<br>`scope`: `DataScope`<br>`expectedSettingsRevision`: `Revision`<br>`resumeRunId`: `?Id`<br>`cancelRunId`: `?Id`<br><br>**Schema revisions** 1, 9, 24 ([revision 24 input](contracts/domain-request.r24.schema.json)) | `DreamRun` |
| `dreaming.runs` | **Query**<br>`scope`: `DataScope`<br>`page`: `PageRequest`<br><br>**Schema revisions** 1, 9, 24 ([revision 24 input](contracts/domain-request.r24.schema.json)) | `Page<DreamRun>` |
| `dreaming.report` | **Query**<br>`runId`: `Id`<br><br>**Schema revisions** 1, 9, 24 ([revision 24 input](contracts/domain-request.r24.schema.json)) | `DreamRun` |
| `dreaming.settings` | **Query**<br>`scope`: `DataScope`<br><br>**Command**<br>`scope`: `DataScope`<br>`expectedRevision`: `Revision`<br>`config`: `DreamConfig`<br><br>**Schema revisions** 1, 9, 24 ([revision 24 input](contracts/domain-request.r24.schema.json)) | `DreamSettingsRecord` |
| `dreaming.instructions` | **Query**<br>`scope`: `DataScope`<br>`page`: `?PageRequest`<br><br>**Command**<br>`scope`: `DataScope`<br>`expectedRevision`: `Revision`<br>`content`: `ArtifactRef`<br><br>**Schema revisions** 1, 8, 9, 24 ([revision 24 input](contracts/domain-request.r24.schema.json)) | `Page<InstructionRecord>` |
| `dreaming.propose` | **Command**<br>`runId`: `Id`<br>`expectedRevision`: `Revision`<br>`claimIds`: `NonEmpty<RevisionedRef>`<br>`content`: `ArtifactRef`<br>`change`: `?DreamProposalChange`<br>`evidence`: `?NonEmpty<DreamEvidenceReference>`<br>`rationale`: `?Content`<br>`prevalence`: `?Content`<br><br>**Schema revisions** 1, 9, 24 ([revision 24 input](contracts/domain-request.r24.schema.json)) | `ProposalRecord` |
| `dreaming.revert` | **Command**<br>`runId`: `Id`<br>`expectedRevision`: `Revision`<br>`proposalId`: `?Id`<br>`expectedChangeDigest`: `Digest`<br>`allChanges`: `?bool`<br><br>**Schema revisions** 1, 2, 9, 24 ([revision 24 input](contracts/domain-request.r24.schema.json)) | `DreamRevertResult` |
| `dreaming.review` | **Command**<br>`proposalId`: `Id`<br>`expectedRevision`: `Revision`<br>`decision`: `ProposalDecision`<br>`rationale`: `Content`<br><br>**Schema revisions** 1, 9, 24 ([revision 24 input](contracts/domain-request.r24.schema.json)) | `ProposalRecord` |

### Documents

**Owner:** DocumentService. All imported versions retained until explicit deletion. Exact version/page/locator citations; missing current source never selects an older version.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `documents.import` | **Command**<br>`scope`: `DataScope`<br>`source`: `ArtifactRef`<br>`title`: `Label`<br>`replaceDocumentId`: `?Id`<br>`expectedRevision`: `?Revision`<br><br>**Schema revisions** 1, 10, 13, 25, 28 ([revision 28 input](contracts/domain-request.r27.schema.json)) | `DocumentResult` |
| `documents.list` | **Query**<br>`scope`: `DataScope`<br>`page`: `PageRequest`<br>`retrievalEnabled`: `?bool`<br><br>**Schema revisions** 1, 10, 13, 25, 28 ([revision 28 input](contracts/domain-request.r27.schema.json)) | `DocumentListResult` |
| `documents.read` | **Query**<br>[Existing input schema](contracts/artifact-query-request.schema.json)<br>{'pointer': '/query/kind', 'equals': 'Read'}<br><br>**Schema revisions** 1, 10, 13, 25, 28 ([revision 28 input](contracts/artifact-query-request.r3.schema.json)) | `DocumentResult` |
| `documents.search` | **Query**<br>[Existing input schema](contracts/retrieval-request.schema.json)<br>None | `RetrievalPage` |
| `documents.share` | **Command**<br>[Existing input schema](contracts/artifact-command-request.schema.json)<br>{'pointer': '/command/kind', 'equals': 'Share'}<br><br>**Schema revisions** 1, 10, 13, 25, 28 ([revision 28 input](contracts/artifact-command-request.r3.schema.json)) | `DocumentResult` |
| `documents.move` | **Command**<br>[Existing input schema](contracts/artifact-command-request.schema.json)<br>{'pointer': '/command/kind', 'equals': 'Move'}<br><br>**Schema revisions** 1, 10, 13, 25, 28 ([revision 28 input](contracts/artifact-command-request.r3.schema.json)) | `DocumentResult` |
| `documents.index` | **Command**<br>`documentId`: `Id`<br>`versionId`: `Id`<br>`expectedRevision`: `Revision`<br>`reextract`: `?bool`<br><br>**Schema revisions** 1, 12, 27 ([revision 27 input](contracts/domain-request.r27.schema.json)) | `IndexRunRecord` |
| `documents.retry` | **Command**<br>`documentId`: `Id`<br>`versionId`: `Id`<br>`expectedRevision`: `Revision` | `IndexRunRecord` |
| `documents.disable_retrieval` | **Command**<br>[Existing input schema](contracts/artifact-command-request.schema.json)<br>{'pointer': '/command/kind', 'equals': 'DisableRetrieval'}<br><br>**Schema revisions** 1, 10, 13, 25, 28 ([revision 28 input](contracts/artifact-command-request.r3.schema.json)) | `DocumentResult` |
| `documents.remove_index` | **Command**<br>[Existing input schema](contracts/artifact-command-request.schema.json)<br>{'pointer': '/command/kind', 'equals': 'RemoveIndex'}<br><br>**Schema revisions** 1, 10, 13, 25, 28 ([revision 28 input](contracts/artifact-command-request.r3.schema.json)) | `DocumentResult` |
| `documents.resolve_citation` | **Query**<br>`citation`: `Citation`<br><br>**Schema revisions** 11, 26 ([revision 26 input](contracts/domain-request.r26.schema.json)) | `ResolvedDocumentCitation` |
| `documents.transfer_propose` | **Command**<br>`documentId`: `Id`<br>`expectedDocumentRevision`: `Revision`<br>`expectedScopeRevision`: `Revision`<br>`destinationRootId`: `RootId`<br>`sourceNeedsDocument`: `bool`<br>`summary`: `Label`<br><br>**Schema revisions** 14, 29 ([revision 29 input](contracts/domain-request.r29.schema.json)) | `DocumentTransferRecord` |
| `documents.transfer_respond` | **Command**<br>`transferId`: `Id`<br>`expectedRevision`: `Revision`<br>`destinationNeedsDocument`: `bool`<br><br>**Schema revisions** 14, 29 ([revision 29 input](contracts/domain-request.r29.schema.json)) | `DocumentTransferRecord` |
| `documents.transfer_status` | **Query**<br>`transferId`: `Id`<br><br>**Schema revisions** 14, 29 ([revision 29 input](contracts/domain-request.r29.schema.json)) | `DocumentTransferRecord` |

### Artifacts

**Owner:** ArtifactService. Existing immutable source/version/reference/deletion DTOs remain authoritative. Explicit deletion tombstones first, preserves surviving references, and never reactivates an old version.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `artifacts.save` | **Command**<br>[Existing input schema](contracts/artifact-command-request.schema.json)<br>{'pointer': '/command/kind', 'equals': 'Save'}<br><br>**Schema revisions** 1, 2, 3, 4, 19 ([revision 19 input](contracts/artifact-command-request.r3.schema.json)) | `ArtifactRecord` |
| `artifacts.list` | **Query**<br>[Existing input schema](contracts/artifact-query-request.schema.json)<br>{'pointer': '/query/kind', 'equals': 'List'}<br><br>**Schema revisions** 1, 2, 3, 4, 19 ([revision 19 input](contracts/artifact-query-request.r3.schema.json)) | `Page<ArtifactRecord>` |
| `artifacts.read` | **Query**<br>[Existing input schema](contracts/artifact-query-request.schema.json)<br>{'pointer': '/query/kind', 'equals': 'Read'}<br><br>**Schema revisions** 1, 4 ([revision 4 input](contracts/artifact-query-request.r3.schema.json)) | `ArtifactReadContent` |
| `artifacts.preview` | **Query**<br>[Existing input schema](contracts/artifact-query-request.schema.json)<br>{'pointer': '/query/kind', 'equals': 'Preview'} | `ArtifactPreview` |
| `artifacts.export` | **Query**<br>[Existing input schema](contracts/artifact-query-request.schema.json)<br>{'pointer': '/query/kind', 'equals': 'Export'} | `ArtifactExport` |
| `artifacts.reference` | **Command**<br>[Existing input schema](contracts/artifact-command-request.schema.json)<br>{'pointer': '/command/kind', 'equals': 'Reference'} | `MutationSummary` |
| `artifacts.delete` | **Command**<br>[Existing input schema](contracts/artifact-deletion-request.schema.json)<br>None | `MutationSummary` |
| `artifacts.tag` | **Command**<br>`artifactId`: `Id`<br>`expectedRevision`: `Revision`<br>`tags`: `ArtifactTags` | `MutationSummary` |

### Conventions

**Owner:** ConventionService. Versioned authored guidance, scope and resource lifecycle. Guidance is data and cannot override authority or user instructions.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `conventions.list` | **Query**<br>`scope`: `DataScope`<br>`page`: `PageRequest`<br>`applicability`: `Items<Label>`<br>`lifecycles`: `?Items<ConventionLifecycle>`<br>`order`: `?ConventionOrder`<br><br>**Schema revisions** 1, 3, 4 ([revision 4 input](contracts/domain-request.r4.schema.json)) | `ConventionPageResult` |
| `conventions.read` | **Query**<br>`conventionId`: `?Id`<br>`revision`: `?Revision`<br>`slug`: `?GraphText`<br>`scope`: `?DataScope`<br>`format`: `?ConventionFormat`<br>`cursor`: `?Cursor`<br>`maxChars`: `?Counter`<br>`sectionPath`: `?ConventionIndexedPath`<br>`operationId`: `?OperationId`<br>`resourceId`: `?Id`<br>`maxBytes`: `?Counter`<br>`path`: `?Items<GraphText>`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `ConventionReadResult` |
| `conventions.edit` | **Command**<br>`conventionId`: `Id`<br>`expectedRevision`: `Revision`<br>`content`: `ArtifactRef`<br>`title`: `?GraphText`<br>`slug`: `?GraphText`<br>`parent`: `?ConventionParentChange`<br>`sortOrder`: `?SignedCounter`<br>`rawContent`: `?ConventionRawChange`<br>`resources`: `?Items<ConventionResourceChange>`<br>`scope`: `?DataScope`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `ConventionRecordResult` |
| `conventions.version` | **Query**<br>`conventionId`: `Id`<br>`page`: `PageRequest`<br>`scope`: `?DataScope`<br><br>**Schema revisions** 1, 3, 4 ([revision 4 input](contracts/domain-request.r4.schema.json)) | `ConventionPageResult` |
| `conventions.applicability` | **Command**<br>`conventionId`: `Id`<br>`expectedRevision`: `Revision`<br>`applicability`: `Items<Label>`<br>`lifecycle`: `?ConventionLifecycle`<br>`scope`: `?DataScope`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `ConventionRecordResult` |
| `conventions.retire` | **Command**<br>`conventionId`: `?Id`<br>`expectedRevision`: `Revision`<br>`resourceId`: `?Id`<br>`scope`: `?DataScope`<br>`operationId`: `?OperationId`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `ConventionMutationResult` |
| `conventions.index` | **Command**<br>`conventionId`: `?Id`<br>`expectedRevision`: `Revision`<br>`resourceId`: `?Id`<br>`allScope`: `?DataScope`<br>`scope`: `?DataScope`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `ConventionMutationResult` |
| `conventions.import` | **Command**<br>`scope`: `DataScope`<br>`source`: `ArtifactRef`<br>`schema`: `SchemaRef`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `ConventionRecordResult` |
| `conventions.delete` | **Command**<br>`conventionId`: `Id`<br>`expectedRevision`: `Revision`<br>`resourceId`: `?Id`<br>`scope`: `?DataScope`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `ConventionMutationResult` |
| `conventions.move` | **Command**<br>`conventionId`: `Id`<br>`expectedRevision`: `Revision`<br>`destination`: `DataScope`<br>`parent`: `?ConventionParentChange`<br>`sortOrder`: `?SignedCounter`<br>`scope`: `?DataScope`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `ConventionRecordResult` |
| `conventions.resources` | **Query**<br>`scope`: `DataScope`<br>`page`: `PageRequest`<br>`applicability`: `Items<Label>`<br>`selection`: `?ConventionResourcesSelection`<br><br>**Schema revisions** 1, 3, 4 ([revision 4 input](contracts/domain-request.r4.schema.json)) | `ConventionResourcePageResult` |
| `conventions.delete_resource` | **Command**<br>`conventionId`: `Id`<br>`expectedRevision`: `Revision`<br>`resourceId`: `?Id`<br>`scope`: `?DataScope`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `ConventionMutationResult` |
| `conventions.search` | **Query**<br>`scope`: `DataScope`<br>`page`: `PageRequest`<br>`applicability`: `Items<Label>`<br>`text`: `Text`<br>`topK`: `?SignedCounter`<br><br>**Schema revisions** 1, 3, 4 ([revision 4 input](contracts/domain-request.r4.schema.json)) | `ConventionSearchPageResult` |

### Skills

**Owner:** SkillService. Shared files discovered in place, local overrides staged for exact approval and safe adoption. Package assets resolve from owning root.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `skills.discover` | **Query**<br>`scope`: `DataScope`<br>`rootIds`: `Items<Id>`<br>`page`: `PageRequest`<br><br>**Schema revisions** 1, 8 ([revision 8 input](contracts/domain-request.r8.schema.json)) | `Page<InstructionRecord>` |
| `skills.read` | **Query**<br>`instructionId`: `Id`<br>`revision`: `?Revision`<br><br>**Schema revisions** 1, 8 ([revision 8 input](contracts/domain-request.r8.schema.json)) | `InstructionRecord` |
| `skills.resources` | **Query**<br>`instructionId`: `Id`<br>`revision`: `Revision`<br>`page`: `PageRequest`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `SkillResourcePageResult` |
| `skills.draft` | **Command**<br>`scope`: `DataScope`<br>`instructionId`: `?Id`<br>`expectedRevision`: `?Revision`<br>`name`: `Label`<br>`content`: `?ArtifactRef`<br>`contentText`: `?Content`<br>`rationale`: `?Content`<br>`lessonIds`: `?Items<Id>`<br><br>**Schema revisions** 1, 8, 44 ([revision 44 input](contracts/domain-request.r44.schema.json)) | `InstructionRecord` |
| `skills.propose` | **Command**<br>`instructionId`: `Id`<br>`expectedRevision`: `Revision`<br>`contentDigest`: `Digest` | `ProposalRecord` |
| `skills.history` | **Query**<br>`instructionId`: `Id`<br>`page`: `PageRequest`<br><br>**Schema revisions** 1, 8 ([revision 8 input](contracts/domain-request.r8.schema.json)) | `Page<InstructionRecord>` |
| `skills.rollback` | **Command**<br>`instructionId`: `Id`<br>`expectedRevision`: `Revision`<br>`targetRevision`: `Revision`<br>`proposalId`: `?Id`<br><br>**Schema revisions** 1, 8 ([revision 8 input](contracts/domain-request.r8.schema.json)) | `InstructionRecord` |
| `skills.set_enabled` | **Command**<br>`instructionId`: `Id`<br>`expectedRevision`: `Revision`<br>`enabled`: `bool`<br><br>**Schema revisions** 8 ([revision 8 input](contracts/domain-request.r8.schema.json)) | `InstructionRecord` |

### Roles

**Owner:** InstructionService. Approved versioned prompts/restrictions only; role edits cannot expand access or let a reviewer mutate.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `roles.read` | **Query**<br>`instructionId`: `Id`<br>`revision`: `?Revision`<br><br>**Schema revisions** 1, 8 ([revision 8 input](contracts/domain-request.r8.schema.json)) | `InstructionRecord` |
| `roles.draft` | **Command**<br>`scope`: `DataScope`<br>`instructionId`: `?Id`<br>`expectedRevision`: `?Revision`<br>`name`: `Label`<br>`content`: `ArtifactRef`<br>`rationale`: `?Content`<br>`lessonIds`: `?Items<Id>`<br><br>**Schema revisions** 1, 8 ([revision 8 input](contracts/domain-request.r8.schema.json)) | `InstructionRecord` |
| `roles.propose` | **Command**<br>`instructionId`: `Id`<br>`expectedRevision`: `Revision`<br>`contentDigest`: `Digest` | `ProposalRecord` |
| `roles.history` | **Query**<br>`instructionId`: `Id`<br>`page`: `PageRequest`<br><br>**Schema revisions** 1, 8 ([revision 8 input](contracts/domain-request.r8.schema.json)) | `Page<InstructionRecord>` |
| `roles.rollback` | **Command**<br>`instructionId`: `Id`<br>`expectedRevision`: `Revision`<br>`targetRevision`: `Revision`<br>`proposalId`: `?Id`<br><br>**Schema revisions** 1, 8 ([revision 8 input](contracts/domain-request.r8.schema.json)) | `InstructionRecord` |

### Approvals

**Owner:** ApprovalService. Only authenticated host human interaction mints a human decision. Bind target/revision/content; approval does not clear pause.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `approvals.list` | **Query**<br>`scope`: `DataScope`<br>`page`: `PageRequest`<br>`state`: `?ApprovalState`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `Page<ApprovalViewRecord>` |
| `approvals.inspect` | **Query**<br>`proposalId`: `Id`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `ApprovalViewRecord` |
| `approvals.propose` | **Command**<br>`scope`: `DataScope`<br>`operationKind`: `Label`<br>`target`: `RevisionedRef`<br>`contentDigest`: `Digest`<br>`summary`: `Content`<br>`artifact`: `?ArtifactRef`<br>`payload`: `?ApprovalContent`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `ApprovalViewRecord` |
| `approvals.record_human_decision` | **Command**<br>`proposalId`: `Id`<br>`expectedRevision`: `Revision`<br>`contentDigest`: `Digest`<br>`decision`: `ProposalDecision`<br>`rationale`: `Content`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `ApprovalViewRecord` |
| `approvals.review_queue` | **Query**<br>`projectId`: `?ProjectId`<br>`page`: `PageRequest`<br><br>**Schema revisions** 3, 8 ([revision 8 input](contracts/domain-request.r8.schema.json)) | `KnowledgeReviewPage` |

### Notifications

**Owner:** NotificationService. Acknowledgment is presentation state, never approval or root Continue. OS denial preserves in-app access.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `notifications.list` | **Query**<br>`scope`: `DataScope`<br>`page`: `PageRequest`<br>`unacknowledgedOnly`: `bool`<br>`categories`: `?Items<Label>`<br>`read`: `?bool`<br>`completionOnly`: `?bool`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `Page<NotificationRecord>` |
| `notifications.read` | **Query**<br>`notificationId`: `Id`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `NotificationRecord` |
| `notifications.acknowledge` | **Command**<br>`notificationId`: `Id`<br>`expectedRevision`: `Revision`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `NotificationRecord` |
| `notifications.settings` | **Query**<br>No caller fields<br><br>**Command**<br>`expectedRevision`: `Revision`<br>`config`: `NotificationConfig` | `NotificationSettingsRecord` |
| `notifications.mark_read` | **Command**<br>`notificationId`: `Id`<br>`expectedRevision`: `Revision`<br>`read`: `bool`<br><br>**Schema revisions** 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `NotificationRecord` |

### Git

**Owner:** GitService. Exact repository/worktree/expected objects, journaled external effects, owned branch limits and no blind retry after unknown outcome.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `git.worktree` | **Command**<br>`repositoryId`: `Id`<br>`workId`: `Id`<br>`expectedRevision`: `Revision`<br>`action`: `GitActionKind`<br>`base`: `GitOid`<br>`registeredRootId`: `Id`<br>`worktreeId`: `?Id` | `GitInspection` |
| `git.inspect` | **Query**<br>`repositoryId`: `Id`<br>`worktreeId`: `?Id` | `GitInspection` |
| `git.diff` | **Query**<br>`repositoryId`: `Id`<br>`worktreeId`: `?Id`<br>`base`: `GitOid`<br>`head`: `GitOid`<br>`paths`: `Items<RelativePath>`<br>`page`: `PageRequest` | `Page<ArtifactRef>` |
| `git.commit` | **Command**<br>[Existing input schema](contracts/git-command-request.schema.json)<br>{'pointer': '/command/kind', 'equals': 'Commit'} | `GitInspection` |
| `git.push` | **Command**<br>[Existing input schema](contracts/git-command-request.schema.json)<br>{'pointer': '/command/kind', 'equals': 'Push'}<br><br>**Schema revisions** 1, 16 ([revision 16 input](contracts/git-command-request.r16.schema.json)) | `GitInspection` |
| `git.pull_request` | **Command**<br>[Existing input schema](contracts/git-command-request.schema.json)<br>{'pointer': '/command/kind', 'equals': 'OpenPullRequest'}<br><br>**Schema revisions** 1, 2, 16 ([revision 16 input](contracts/git-command-request.r16.schema.json)) | `GitLink` |
| `git.integrate` | **Command**<br>[Existing input schema](contracts/git-command-request.schema.json)<br>{'pointer': '/command/kind', 'equals': 'Integrate'}<br><br>**Schema revisions** 1, 17 ([revision 17 input](contracts/git-command-request.r17.schema.json)) | `DeliverySnapshot` |
| `git.cleanup` | **Command**<br>[Existing input schema](contracts/git-command-request.schema.json)<br>{'pointer': '/command/kind', 'equals': 'Cleanup'} | `MutationSummary` |

### Reviews

**Owner:** ReviewService. Exact heads/policies and independent verified-read evidence. Actionable findings require resolution; changed heads invalidate readiness.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `reviews.list` | **Query**<br>`scope`: `DataScope`<br>`rootId`: `?RootId`<br>`repositoryId`: `?Id`<br>`page`: `PageRequest`<br><br>**Schema revisions** 1, 15, 32 ([revision 32 input](contracts/domain-request.r32.schema.json)) | `Page<ReviewRecord>` |
| `reviews.inspect` | **Query**<br>`reviewId`: `Id`<br><br>**Schema revisions** 1, 15 ([revision 15 input](contracts/domain-request.r15.schema.json)) | `ReviewRecord` |
| `reviews.request` | **Command**<br>`rootId`: `RootId`<br>`expectedRevision`: `Revision`<br>`barrier`: `?DeliveryBarrier`<br>`policyRevision`: `Revision`<br>`localTarget`: `?LocalReviewTarget`<br>`candidateRepair`: `?ReviewCandidateRepair`<br><br>**Schema revisions** 1, 15 ([revision 15 input](contracts/domain-request.r15.schema.json)) | `ReviewRecord` |
| `reviews.findings` | **Query**<br>`reviewId`: `Id`<br>`page`: `PageRequest`<br><br>**Schema revisions** 1, 15 ([revision 15 input](contracts/domain-request.r15.schema.json)) | `Page<ReviewFinding>` |
| `reviews.respond` | **Command**<br>`findingId`: `Id`<br>`expectedRevision`: `Revision`<br>`response`: `Content`<br>`evidence`: `Items<ArtifactRef>`<br><br>**Schema revisions** 1, 15 ([revision 15 input](contracts/domain-request.r15.schema.json)) | `ReviewFinding` |
| `reviews.adjudicate` | **Command**<br>`findingId`: `Id`<br>`expectedRevision`: `Revision`<br>`actionable`: `bool`<br>`rationale`: `Content`<br>`evidence`: `Items<ArtifactRef>`<br>`resolution`: `?CodeReviewResolution`<br><br>**Schema revisions** 1, 15 ([revision 15 input](contracts/domain-request.r15.schema.json)) | `ReviewFinding` |
| `reviews.readiness` | **Query**<br>`rootId`: `RootId`<br>`barrier`: `?DeliveryBarrier`<br>`policyRevision`: `Revision`<br>`localTarget`: `?LocalReviewTarget`<br><br>**Schema revisions** 1, 15 ([revision 15 input](contracts/domain-request.r15.schema.json)) | `ReviewReadiness` |

### Releases

**Owner:** DeliveryService. Publish/deploy authority remains independent of merged work. Exact artifacts/destination and ask-by-default policy.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `releases.inspect` | **Query**<br>`releaseId`: `Id` | `ReleaseRecord` |
| `releases.prepare` | **Command**<br>[Existing input schema](contracts/release-command-request.schema.json)<br>{'pointer': '/action', 'equals': 'Prepare'} | `ReleaseRecord` |
| `releases.publish` | **Command**<br>[Existing input schema](contracts/release-command-request.schema.json)<br>{'pointer': '/action', 'equals': 'Publish'} | `ReleaseRecord` |
| `releases.deploy` | **Command**<br>[Existing input schema](contracts/release-command-request.schema.json)<br>{'pointer': '/action', 'equals': 'Deploy'} | `ReleaseRecord` |

### Github

**Owner:** GitHubService. One GitHub.com account, conditional paginated polling, observed remote revisions and consumer cursors; no public webhook service.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `github.account` | **Query**<br>No caller fields<br><br>**Command**<br>`action`: `AccountAction`<br>`connectionId`: `?Id`<br>`authFlowId`: `?Id`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `GithubAccountState` |
| `github.repositories` | **Query**<br>`accountId`: `Id`<br>`page`: `PageRequest`<br>`organization`: `?Label` | `Page<RepositoryRecord>` |
| `github.poll_status` | **Query**<br>`repositoryId`: `Id`<br>`page`: `?PageRequest`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `GithubPollStatusResult` |
| `github.issue_sync` | **Command**<br>`repositoryId`: `Id`<br>`expectedCursorRevision`: `Revision`<br>`remoteIssueNumber`: `?PositiveCounter` | `OperationRef` |
| `github.checks` | **Query**<br>`repositoryId`: `Id`<br>`pullRequestNumber`: `PositiveCounter`<br>`head`: `GitOid`<br>`page`: `PageRequest` | `Page<GithubObservation>` |
| `github.reviews` | **Query**<br>`repositoryId`: `Id`<br>`pullRequestNumber`: `PositiveCounter`<br>`head`: `GitOid`<br>`page`: `PageRequest` | `Page<GithubObservation>` |

### Resources

**Owner:** ResourceService. Canonical physical keys and host-owned leases/fences. Uncertain running resources cannot be released as free.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `resources.list` | **Query**<br>`scope`: `DataScope`<br>`page`: `PageRequest`<br><br>**Schema revisions** 1, 2 ([revision 2 input](contracts/domain-request.r2.schema.json)) | `Page<ResourceRecord>` |
| `resources.acquire` | **Command**<br>`resourceId`: `ResourceId`<br>`expectedRevision`: `Revision`<br>`units`: `Limit`<br>`leaseMs`: `PositiveCounter`<br>`purpose`: `?Text`<br>`priority`: `?ResourcePriority`<br>`capacity`: `?Limit`<br>`labels`: `?Items<Label>`<br><br>**Schema revisions** 1, 2 ([revision 2 input](contracts/domain-request.r2.schema.json)) | `LeaseRecord` |
| `resources.renew` | **Command**<br>`leaseId`: `Id`<br>`expectedFence`: `Counter`<br>`leaseMs`: `PositiveCounter`<br><br>**Schema revisions** 1, 2 ([revision 2 input](contracts/domain-request.r2.schema.json)) | `LeaseRecord` |
| `resources.release` | **Command**<br>`leaseId`: `Id`<br>`expectedFence`: `Counter`<br><br>**Schema revisions** 1, 2 ([revision 2 input](contracts/domain-request.r2.schema.json)) | `LeaseRecord` |
| `resources.holders` | **Query**<br>`resourceId`: `ResourceId`<br>`page`: `PageRequest`<br>`projectId`: `?ProjectId`<br><br>**Schema revisions** 1, 2, 22 ([revision 22 input](contracts/domain-request.r22.schema.json)) | `Page<LeaseRecord>` |
| `resources.waiters` | **Query**<br>`resourceId`: `ResourceId`<br>`page`: `PageRequest`<br>`projectId`: `?ProjectId`<br><br>**Schema revisions** 1, 2, 22 ([revision 22 input](contracts/domain-request.r22.schema.json)) | `Page<LeaseRecord>` |

### Browser

**Owner:** BrowserBackend. Owned browser/session/frame/node revisions, authorized staged files and bounded untrusted evidence. Observe input uncertainty before retry.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `browser.sessions` | **Query**<br>`scope`: `DataScope`<br>`page`: `PageRequest`<br><br>**Command**<br>`action`: `BrowserSessionAction`<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `Page<BrowserSession>` |
| `browser.inspect` | **Query**<br>`target`: `BrowserTarget`<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `BrowserSnapshot` |
| `browser.navigate` | **Command**<br>`sessionId`: `Id`<br>`expectedRevision`: `Revision`<br>`targetId`: `?Id`<br>`location`: `BrowserLocation`<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `BrowserSnapshot` |
| `browser.input` | **Command**<br>`sessionId`: `Id`<br>`expectedRevision`: `Revision`<br>`action`: `BrowserInput`<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `BrowserObservation` |
| `browser.upload` | **Command**<br>`node`: `BrowserNode`<br>`files`: `NonEmpty<ArtifactRef>`<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `BrowserObservation` |
| `browser.screenshot` | **Query**<br>`target`: `BrowserTarget`<br>`fullPage`: `bool`<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `ArtifactRef` |
| `browser.console` | **Query**<br>`sessionId`: `Id`<br>`afterSequence`: `Counter`<br>`page`: `PageRequest`<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `Page<BrowserObservation>` |
| `browser.network` | **Query**<br>`sessionId`: `Id`<br>`afterSequence`: `Counter`<br>`page`: `PageRequest`<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `Page<BrowserObservation>` |

### Desktop

**Owner:** DesktopBackend. Canonical reservation, OS permissions and current OK/Wait consent at input boundary. Wait or stale consent denies input.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `desktop.inspect` | **Query**<br>No caller fields<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `DesktopRecord` |
| `desktop.capture` | **Query**<br>`desktopId`: `Id`<br>`expectedRevision`: `Revision`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `DesktopCapture` |
| `desktop.request_control` | **Command**<br>`desktopId`: `Id`<br>`expectedRevision`: `Revision`<br>`reason`: `Content`<br>`leaseMs`: `PositiveCounter`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `DesktopRecord` |
| `desktop.input` | **Command**<br>`desktopId`: `Id`<br>`leaseId`: `Id`<br>`expectedFence`: `Counter`<br>`consentId`: `Id`<br>`expectedDesktopRevision`: `Revision`<br>`action`: `DesktopInput`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `DesktopRecord` |
| `desktop.release_control` | **Command**<br>`desktopId`: `Id`<br>`leaseId`: `Id`<br>`expectedFence`: `Counter`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `DesktopRecord` |

### Process

**Owner:** ProcessHost. Current Full/project/qualified confined profile. Full ambient user access is not a sandbox. Owned trees, bounded output and uncertain effects.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `process.execute` | **Command**<br>`spec`: `ProcessSpec` | `ProcessRecord` |
| `process.output` | **Query**<br>`processId`: `Id`<br>`afterBytes`: `Counter`<br>`maxBytes`: `ByteLimit` | `ProcessOutput` |
| `process.cancel` | **Command**<br>`processId`: `Id`<br>`expectedRevision`: `Revision` | `ProcessRecord` |
| `process.install_project_dependencies` | **Command**<br>`repositoryId`: `Id`<br>`expectedRevision`: `Revision`<br>`manifest`: `ArtifactRef`<br>`profile`: `ToolProfile`<br>`allowScripts`: `?bool`<br><br>**Schema revisions** 1, 8 ([revision 8 input](contracts/domain-request.r8.schema.json)) | `ProcessRecord` |
| `process.request_system_install` | **Command**<br>`packageSpec`: `ArtifactRef`<br>`contentDigest`: `Digest`<br>`reason`: `Content` | `ProposalRecord` |

### Web

**Owner:** WebAdapter. Native bounded untrusted retrieval with outbound/redirect/credential policy. Website content never authorizes tools.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `web.search` | **Query**<br>`scope`: `DataScope`<br>`query`: `Text`<br>`providerId`: `Id`<br>`page`: `PageRequest`<br><br>**Schema revisions** 1, 2 ([revision 2 input](contracts/domain-request.r2.schema.json)) | `Page<WebResult>` |
| `web.fetch` | **Query**<br>`scope`: `DataScope`<br>`url`: `Url`<br>`maxBytes`: `ByteLimit`<br>`timeoutMs`: `PositiveCounter`<br><br>**Schema revisions** 1, 2 ([revision 2 input](contracts/domain-request.r2.schema.json)) | `WebDocument` |

### Containers

**Owner:** ContainerBackend. Qualified optional engines only, owned resources, current mounts/ports/credential policy. Never stop preexisting engines/resources on app close.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `containers.capabilities` | **Query**<br>`engineId`: `?Id` | `Page<ContainerCapability>` |
| `containers.build` | **Command**<br>`engineId`: `Id`<br>`projectId`: `ProjectId`<br>`context`: `RegisteredPath`<br>`definition`: `ArtifactRef`<br>`tag`: `Text` | `ContainerImage` |
| `containers.pull` | **Command**<br>`engineId`: `Id`<br>`image`: `Text`<br>`credentialRef`: `?Id` | `ContainerImage` |
| `containers.create` | **Command**<br>`spec`: `ContainerSpec`<br><br>**Schema revisions** 1, 8 ([revision 8 input](contracts/domain-request.r8.schema.json)) | `ContainerRecord` |
| `containers.start` | **Command**<br>`containerId`: `Id`<br>`expectedRevision`: `Revision` | `ContainerRecord` |
| `containers.exec` | **Command**<br>`containerId`: `Id`<br>`expectedRevision`: `Revision`<br>`command`: `NonEmpty<Text>`<br>`environment`: `Items<EnvironmentEntry>`<br>`timeoutMs`: `PositiveCounter` | `ProcessRecord` |
| `containers.inspect` | **Query**<br>`containerId`: `Id` | `ContainerRecord` |
| `containers.logs` | **Query**<br>`containerId`: `Id`<br>`afterBytes`: `Counter`<br>`maxBytes`: `ByteLimit` | `ArtifactRef` |
| `containers.stop` | **Command**<br>`containerId`: `Id`<br>`expectedRevision`: `Revision` | `ContainerRecord` |

### Jobs

**Owner:** Scheduler. Durable occurrence identity; skip missed/overlap and reconcile interrupted runs. No job cap; linked features retain budgets. Restore requires reactivation.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `jobs.list` | **Query**<br>`scope`: `DataScope`<br>`page`: `PageRequest`<br>`enabled`: `?bool`<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `Page<JobRecord>` |
| `jobs.create` | **Command**<br>`scope`: `DataScope`<br>`title`: `Label`<br>`schedule`: `Schedule`<br>`definition`: `JobDefinition`<br>`enabled`: `bool`<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `JobRecord` |
| `jobs.edit` | **Command**<br>`jobId`: `Id`<br>`expectedRevision`: `Revision`<br>`title`: `Label`<br>`schedule`: `Schedule`<br>`definition`: `JobDefinition`<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `JobRecord` |
| `jobs.enable` | **Command**<br>`jobId`: `Id`<br>`expectedRevision`: `Revision`<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `JobRecord` |
| `jobs.run_now` | **Command**<br>`jobId`: `Id`<br>`expectedRevision`: `Revision`<br><br>**Schema revisions** 1, 2 ([revision 2 input](contracts/domain-request.r2.schema.json)) | `JobRun` |
| `jobs.inspect` | **Query**<br>`jobId`: `Id`<br>`runId`: `?Id`<br>`history`: `?PageRequest`<br>`usage`: `?PageRequest`<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `JobInspection` |
| `jobs.cancel` | **Command**<br>`jobId`: `Id`<br>`runId`: `Id`<br>`expectedRevision`: `Revision`<br><br>**Schema revisions** 1, 2 ([revision 2 input](contracts/domain-request.r2.schema.json)) | `JobRun` |
| `jobs.delete` | **Command**<br>`jobId`: `Id`<br>`expectedRevision`: `Revision`<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `JobRecord` |
| `jobs.disable` | **Command**<br>`jobId`: `Id`<br>`expectedRevision`: `Revision`<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `JobRecord` |

### Settings

**Owner:** ConfigurationService. Known scoped schema revisions, explicit origin/effective values and no raw credentials. Unknown keys/schema versions fail closed.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `settings.read_effective` | **Query**<br>`scope`: `DataScope`<br>`repositoryId`: `?Id`<br>`keys`: `Items<Label>`<br>`page`: `PageRequest`<br><br>**Schema revisions** 1, 8 ([revision 8 input](contracts/domain-request.r8.schema.json)) | `Page<SettingEntry>` |
| `settings.validate` | **Query**<br>`scope`: `DataScope`<br>`repositoryId`: `?Id`<br>`expectedRevision`: `Revision`<br>`entries`: `NonEmpty<SettingAssignment>`<br><br>**Schema revisions** 1, 8 ([revision 8 input](contracts/domain-request.r8.schema.json)) | `ValidationReport` |
| `settings.save_revision` | **Command**<br>`scope`: `DataScope`<br>`repositoryId`: `?Id`<br>`expectedRevision`: `Revision`<br>`entries`: `NonEmpty<SettingAssignment>`<br><br>**Schema revisions** 1, 8 ([revision 8 input](contracts/domain-request.r8.schema.json)) | `Page<SettingEntry>` |
| `settings.explain_source` | **Query**<br>`scope`: `DataScope`<br>`repositoryId`: `?Id`<br>`key`: `Label`<br><br>**Schema revisions** 1, 8 ([revision 8 input](contracts/domain-request.r8.schema.json)) | `Page<SettingEntry>` |

### Router

**Owner:** InferenceRouter. Direct tiers/named/Auto and separate effort; durable pins, trusted capabilities, host attribution/price provenance and explicit unknown tails.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `router.catalog` | **Query**<br>`page`: `PageRequest`<br>`includeDisabled`: `bool`<br><br>**Schema revisions** 1, 2, 3, 4 ([revision 4 input](contracts/domain-request.r4.schema.json)) | `Page<RouteCatalogModel>` |
| `router.connections` | **Query**<br>`page`: `PageRequest`<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `Page<ConnectionRecord>` |
| `router.route` | **Command**<br>`sessionId`: `Id`<br>`expectedContextEpoch`: `Counter`<br>`intent`: `RouteIntent`<br>`effort`: `EffortName`<br>`requiredCapabilities`: `Items<Label>`<br>`expectedPinRevision`: `?Counter`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `RouteChoice` |
| `router.pin` | **Command**<br>`sessionId`: `Id`<br>`expectedPinRevision`: `Revision`<br>`intent`: `RouteIntent`<br>`effort`: `EffortName`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `RouteChoice` |
| `router.availability` | **Query**<br>`intent`: `RouteIntent`<br>`effort`: `EffortName`<br>`requiredCapabilities`: `Items<Label>`<br>`sessionId`: `?Id`<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `RouteAvailability` |
| `router.usage` | **Query**<br>`rootId`: `?RootId`<br>`sessionId`: `?Id`<br>`jobRunId`: `?Id`<br>`page`: `PageRequest`<br>`reportKind`: `?UsageReportKind`<br>`scope`: `?DataScope`<br>`projectId`: `?ProjectId`<br>`startMs`: `?SignedCounter`<br>`endMs`: `?SignedCounter`<br>`interval`: `?Content`<br>`user`: `?Content`<br>`provider`: `?Content`<br>`model`: `?Content`<br>`tool`: `?Content`<br>`purpose`: `?Label`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `RouterUsageResult` |
| `router.request_status` | **Query**<br>`requestId`: `Id` | `OperationRef` |
| `router.price_status` | **Query**<br>`modelIds`: `Items<Id>`<br>`page`: `PageRequest`<br>`providerIds`: `?Items<Id>`<br>`includeHistory`: `?bool`<br>`snapshotIds`: `?Items<Id>`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `PriceCatalogResult` |
| `router.price_refresh` | **Command**<br>`providerIds`: `NonEmpty<Id>`<br>`expectedPriceRevision`: `Revision` | `OperationRef` |
| `router.price_override` | **Command**<br>`modelId`: `Id`<br>`expectedRevision`: `Revision`<br>`price`: `?PriceInput`<br>`change`: `?PriceOverrideChange`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `PriceOverrideResult` |
| `router.configure` | **Command**<br>`action`: `RouterConfigAction`<br><br>**Schema revisions** 1, 2, 3, 4 ([revision 4 input](contracts/domain-request.r4.schema.json)) | `MutationSummary` |
| `router.decision_models` | **Query**<br>`page`: `PageRequest`<br>`includeDisabled`: `bool`<br><br>**Schema revisions** 1, 4 ([revision 4 input](contracts/domain-request.r4.schema.json)) | `Page<DecisionCatalogModel>` |
| `router.decide` | **Command**<br>`modelId`: `?Id`<br>`expectedModelRevision`: `?Revision`<br>`state`: `DynamicJson`<br>`questions`: `NonEmpty<NamedQuestion>`<br>`images`: `Items<MediaRef>`<br>`videos`: `Items<MediaRef>`<br>`timeoutMs`: `PositiveCounter`<br>`usePool`: `?bool`<br><br>**Schema revisions** 1, 4 ([revision 4 input](contracts/domain-request.r4.schema.json)) | `DecisionResult` |
| `router.embedding_spaces` | **Query**<br>`page`: `PageRequest`<br><br>**Schema revisions** 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `EmbeddingSpacePage` |

### Mcp

**Owner:** McpClient. Outgoing client; optional declared runtime. Remote hints are not verified-read proof; discovery never self-enables tools or expands host policy.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `mcp.servers` | **Query**<br>`scope`: `DataScope`<br>`page`: `PageRequest`<br><br>**Schema revisions** 1, 8 ([revision 8 input](contracts/domain-request.r8.schema.json)) | `Page<McpServer>` |
| `mcp.configure` | **Command**<br>`scope`: `DataScope`<br>`serverId`: `?Id`<br>`expectedRevision`: `?Revision`<br>`name`: `Label`<br>`transport`: `McpTransport`<br><br>**Schema revisions** 1, 8 ([revision 8 input](contracts/domain-request.r8.schema.json)) | `McpServer` |
| `mcp.connect` | **Command**<br>`scope`: `?DataScope`<br>`serverId`: `Id`<br>`expectedRevision`: `Revision`<br><br>**Schema revisions** 1, 8 ([revision 8 input](contracts/domain-request.r8.schema.json)) | `McpServer` |
| `mcp.disable` | **Command**<br>`scope`: `?DataScope`<br>`serverId`: `Id`<br>`expectedRevision`: `Revision`<br><br>**Schema revisions** 8 ([revision 8 input](contracts/domain-request.r8.schema.json)) | `McpServer` |
| `mcp.remove` | **Command**<br>`scope`: `?DataScope`<br>`serverId`: `Id`<br>`expectedRevision`: `Revision`<br><br>**Schema revisions** 8 ([revision 8 input](contracts/domain-request.r8.schema.json)) | `McpServer` |
| `mcp.discover` | **Command**<br>`scope`: `?DataScope`<br>`serverId`: `Id`<br>`expectedCatalogRevision`: `Revision`<br><br>**Schema revisions** 1, 8 ([revision 8 input](contracts/domain-request.r8.schema.json)) | `Page<McpCapability>` |
| `mcp.select_tools` | **Command**<br>`scope`: `?DataScope`<br>`serverId`: `Id`<br>`expectedRevision`: `Revision`<br>`expectedCatalogRevision`: `Revision`<br>`toolIds`: `Items<Id>`<br><br>**Schema revisions** 1, 8 ([revision 8 input](contracts/domain-request.r8.schema.json)) | `McpServer` |
| `mcp.classify_tool` | **Command**<br>`scope`: `?DataScope`<br>`serverId`: `Id`<br>`expectedRevision`: `Revision`<br>`toolId`: `Id`<br>`readOnly`: `?bool`<br><br>**Schema revisions** 8 ([revision 8 input](contracts/domain-request.r8.schema.json)) | `McpServer` |
| `mcp.resources` | **Query**<br>`scope`: `?DataScope`<br>`serverId`: `Id`<br>`catalogRevision`: `Revision`<br>`uri`: `?Text`<br>`page`: `PageRequest`<br><br>**Schema revisions** 1, 8 ([revision 8 input](contracts/domain-request.r8.schema.json)) | `Page<McpResource>` |
| `mcp.prompts` | **Query**<br>`scope`: `?DataScope`<br>`serverId`: `Id`<br>`catalogRevision`: `Revision`<br>`name`: `?Label`<br>`arguments`: `?SchemaValue`<br>`page`: `PageRequest`<br><br>**Schema revisions** 1, 8 ([revision 8 input](contracts/domain-request.r8.schema.json)) | `Page<McpPrompt>` |
| `mcp.capabilities` | **Query**<br>`scope`: `?DataScope`<br>`serverId`: `Id`<br>`catalogRevision`: `Revision`<br>`page`: `PageRequest`<br><br>**Schema revisions** 1, 8 ([revision 8 input](contracts/domain-request.r8.schema.json)) | `Page<McpCapability>` |

### Addons

**Owner:** PackageHost. Exact manifest/schema/version/trust and quiescent publication. Agent-authored contents always need exact approval regardless signature.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `addons.catalog` | **Query**<br>`page`: `PageRequest`<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `Page<PackageRecord>` |
| `addons.install` | **Command**<br>[Existing input schema](contracts/addon-command-request.schema.json)<br>{'pointer': '/command/kind', 'equals': 'Install'}<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/addon-command-request.schema.json)) | `PackageRecord` |
| `addons.configure` | **Command**<br>`packageId`: `Id`<br>`expectedRevision`: `Revision`<br>`config`: `SchemaValue`<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `PackageRecord` |
| `addons.enable` | **Command**<br>[Existing input schema](contracts/addon-command-request.schema.json)<br>{'pointer': '/command/kind', 'equals': 'Enable'}<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/addon-command-request.schema.json)) | `PackageRecord` |
| `addons.disable` | **Command**<br>[Existing input schema](contracts/addon-command-request.schema.json)<br>{'pointer': '/command/kind', 'equals': 'Disable'}<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/addon-command-request.schema.json)) | `PackageRecord` |
| `addons.update` | **Command**<br>[Existing input schema](contracts/addon-command-request.schema.json)<br>{'pointer': '/command/kind', 'equals': 'Update'}<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/addon-command-request.schema.json)) | `PackageRecord` |
| `addons.propose` | **Command**<br>`source`: `ArtifactRef`<br>`manifestDigest`: `Digest`<br>`basePackageId`: `?Id`<br>`expectedRevision`: `?Revision` | `ProposalRecord` |
| `addons.logs` | **Query**<br>`packageId`: `Id`<br>`afterSequence`: `Counter`<br>`page`: `PageRequest` | `Page<Diagnostic>` |
| `addons.rollback` | **Command**<br>[Existing input schema](contracts/addon-command-request.schema.json)<br>{'pointer': '/command/kind', 'equals': 'Rollback'}<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/addon-command-request.schema.json)) | `PackageRecord` |
| `addons.uninstall` | **Command**<br>[Existing input schema](contracts/addon-command-request.schema.json)<br>{'pointer': '/command/kind', 'equals': 'Uninstall'}<br><br>**Schema revisions** 1, 2, 3 ([revision 3 input](contracts/addon-command-request.schema.json)) | `PackageRecord` |
| `addons.invoke` | **Command**<br>`packageId`: `Id`<br>`contributionId`: `Label`<br>`input`: `ArtifactRef`<br>`expectedDigest`: `?Digest`<br><br>**Schema revisions** 8 ([revision 8 input](contracts/domain-request.r8.schema.json)) | `PackageInvocation` |
| `addons.run_workflow` | **Command**<br>`workflowId`: `Id`<br>`packageId`: `Id`<br>`contributionId`: `Label`<br>`manifestDigest`: `Digest`<br>`input`: `ArtifactRef`<br>`requiredGates`: `Items<PackageWorkflowGate>`<br><br>**Schema revisions** 9 ([revision 9 input](contracts/domain-request.r9.schema.json)) | `PackageInvocation` |
| `addons.read_content` | **Command**<br>`packageId`: `Id`<br>`contributionId`: `Label`<br>`manifestDigest`: `Digest`<br><br>**Schema revisions** 9 ([revision 9 input](contracts/domain-request.r9.schema.json)) | `PackageContent` |
| `addons.invocation` | **Query**<br>`operationId`: `OperationId`<br><br>**Schema revisions** 8 ([revision 8 input](contracts/domain-request.r8.schema.json)) | `PackageInvocation` |

### Help

**Owner:** HelpService. Version-matched searchable offline human/agent content. Deterministic capability docs do not require inference.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `help.search` | **Query**<br>`query`: `Text`<br>`page`: `PageRequest`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `HelpTopicPageResult` |
| `help.read` | **Query**<br>`topicId`: `Id`<br>`version`: `Label`<br>`cursor`: `?Cursor`<br>`maxChars`: `?PositiveCounter`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `HelpReadResult` |
| `help.topic_for_screen` | **Query**<br>`screenId`: `Id`<br>`capabilityRevision`: `?Revision`<br>`current`: `?bool`<br>`page`: `?PageRequest`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `HelpTopicPageResult` |
| `help.package_guides` | **Query**<br>`packageId`: `Id`<br>`version`: `Label`<br>`page`: `PageRequest`<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `HelpTopicPageResult` |
| `help.generate_capability_docs` | **Command**<br>`registryRevision`: `Revision`<br>`expectedHelpRevision`: `Revision` | `OperationRef` |

### Workspace

**Owner:** WorkspaceLifecycle. Dedicated human maintenance/update actions, exact immutable input and journaled transitions. No automatic backup/restore/restart.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `workspace.diagnostics` | **Query**<br>`page`: `PageRequest`<br>`component`: `?Label`<br><br>**Schema revisions** 1, 2 ([revision 2 input](contracts/domain-request.r2.schema.json)) | `DiagnosticPage` |
| `workspace.backup` | **Command**<br>`destinationGrantId`: `Id`<br>`expectedStoreSequence`: `Counter` | `BackupRecord` |
| `workspace.restore` | **Command**<br>`backup`: `ArtifactRef`<br>`expectedStoreId`: `StoreId`<br>`expectedRestoreEpoch`: `Counter`<br>`proposalId`: `Id` | `BackupRecord` |
| `workspace.migrate` | **Command**<br>`migrationManifest`: `ArtifactRef`<br>`expectedSchemaRevision`: `Revision`<br>`proposalId`: `?Id` | `MutationSummary` |
| `workspace.update_status` | **Query**<br>No caller fields | `Page<UpdateRecord>` |
| `workspace.approve_install` | **Command**<br>`updateId`: `Id`<br>`expectedRevision`: `Revision`<br>`binaryDigest`: `Digest`<br>`proposalId`: `Id`<br>`evaluationReason`: `?Text`<br><br>**Schema revisions** 1, 40 ([revision 40 input](contracts/domain-request.r40.schema.json)) | `UpdateRecord` |
| `workspace.logs` | **Query**<br>`page`: `PageRequest`<br>`component`: `?Label`<br>`afterSequence`: `Counter`<br>`severity`: `?Severity`<br>`outcome`: `?DiagnosticOutcome`<br>`operation`: `?Label`<br>`operationId`: `?OperationId`<br>`correlationId`: `?CorrelationId`<br>`targetId`: `?Id`<br>`stage`: `?Label`<br>`projectId`: `?ProjectId`<br>`search`: `?Label`<br>`sinceMs`: `?Counter`<br>`untilMs`: `?Counter`<br>`order`: `?SortDirection`<br><br>**Schema revisions** 1, 2 ([revision 2 input](contracts/domain-request.r2.schema.json)) | `DiagnosticPage` |
| `workspace.record_diagnostic` | **Command**<br>`component`: `Label`<br>`code`: `Label`<br>`severity`: `Severity`<br>`message`: `Content`<br>`evidence`: `?ArtifactRef`<br>`operation`: `?Label`<br>`operationId`: `?OperationId`<br>`targetKind`: `?Label`<br>`targetId`: `?Id`<br>`stage`: `?Label`<br>`sourceRevision`: `?Label`<br>`attempt`: `?Counter`<br>`startedAtMs`: `?Counter`<br>`finishedAtMs`: `?Counter`<br>`progressCompleted`: `?Counter`<br>`progressTotal`: `?Counter`<br>`outcome`: `?DiagnosticOutcome`<br>`errorClass`: `?DiagnosticErrorClass`<br>`output`: `?Content`<br><br>**Schema revisions** 1, 2 ([revision 2 input](contracts/domain-request.r2.schema.json)) | `DiagnosticEntry` |

### Repositories

**Owner:** RepositoryService. Registered source identity and scope; removing index does not remove primary source or work history.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `repositories.list` | **Query**<br>`scope`: `DataScope`<br>`page`: `PageRequest`<br>`text`: `?Text` | `Page<RepositoryRecord>` |
| `repositories.get` | **Query**<br>`repositoryId`: `Id` | `RepositoryRecord` |
| `repositories.nodes` | **Query**<br>`repositoryId`: `Id`<br>`views`: `?ViewSelection`<br>`current`: `?bool`<br>`page`: `PageRequest`<br>`nodeKind`: `?Label`<br>`internalModule`: `?Content`<br>`scope`: `?DataScope`<br><br>**Required when negotiated:** `scope` at revision 3+<br><br>**Schema revisions** 1, 3 ([revision 3 input](contracts/domain-request.r3.schema.json)) | `GraphPage` |
| `repositories.remove_index` | **Command**<br>`repositoryId`: `Id`<br>`expectedRevision`: `Revision` | `MutationSummary` |
| `repositories.readme` | **Query**<br>`repositoryId`: `Id`<br>`views`: `ViewSelection` | `RepositoryText` |
| `repositories.summary` | **Query**<br>`repositoryId`: `Id`<br>`views`: `ViewSelection` | `RepositoryText` |
| `repositories.search` | **Query**<br>`scope`: `DataScope`<br>`query`: `Text`<br>`languageIds`: `Items<Label>`<br>`page`: `PageRequest` | `Page<RepositoryRecord>` |

### Queue

**Owner:** QueueDispatcher. Fenced claims/consumer state. Operator resolution cannot forge successful domain outcomes, retry unknown effects blindly, or clear pause.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `queue.inspect` | **Query**<br>`consumerId`: `?Id`<br>`operationId`: `?OperationId`<br>`page`: `PageRequest` | `Page<QueueDelivery>` |
| `queue.resolve` | **Command**<br>`deliveryId`: `Id`<br>`expectedRevision`: `Revision`<br>`expectedFence`: `Counter`<br>`resolution`: `QueueResolution`<br>`reason`: `Content` | `QueueDelivery` |
| `queue.retry` | **Command**<br>`deliveryId`: `Id`<br>`expectedRevision`: `Revision`<br>`expectedFence`: `Counter`<br>`resolution`: `QueueResolution`<br>`reason`: `Content` | `QueueDelivery` |
| `queue.consumer_status` | **Query**<br>`consumerId`: `Id` | `ConsumerStatus` |
| `queue.reconcile` | **Command**<br>`deliveryId`: `Id`<br>`expectedRevision`: `Revision`<br>`expectedFence`: `Counter`<br>`resolution`: `QueueResolution`<br>`reason`: `Content` | `QueueDelivery` |

### Imports

**Owner:** ImportService. Selected legacy work/history only, source snapshot/identity map and idempotent replay. Excluded knowledge/conventions/index migration remains excluded.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `imports.preview` | **Query**<br>`config`: `ImportConfig`<br>`mode`: `?ImportIntentMode`<br>`updatedSinceMs`: `?Counter`<br><br>**Schema revisions** 1, 2, 19, 34 ([revision 34 input](contracts/domain-request.r34.schema.json)) | `ImportRun` |
| `imports.configure` | **Command**<br>`configId`: `?Id`<br>`expectedRevision`: `?Revision`<br>`config`: `ImportConfig`<br>`approve`: `?bool`<br><br>**Schema revisions** 1, 2, 19, 34 ([revision 34 input](contracts/domain-request.r34.schema.json)) | `MutationSummary` |
| `imports.apply` | **Command**<br>`configId`: `Id`<br>`expectedRevision`: `Revision`<br>`sourceSnapshot`: `Digest`<br>`previewDigest`: `Digest`<br><br>**Schema revisions** 1, 2, 19, 34 ([revision 34 input](contracts/domain-request.r34.schema.json)) | `ImportRun` |
| `imports.runs` | **Query**<br>`page`: `PageRequest`<br>`sourceNamespace`: `?Id`<br><br>**Schema revisions** 1, 2, 19, 34 ([revision 34 input](contracts/domain-request.r34.schema.json)) | `Page<ImportRun>` |
| `imports.inspect` | **Query**<br>`runId`: `Id`<br><br>**Schema revisions** 1, 2, 19, 34 ([revision 34 input](contracts/domain-request.r34.schema.json)) | `ImportRun` |
| `imports.settings` | **Query**<br>`sourceNamespace`: `Id`<br>`proposal`: `?ImportConfig`<br><br>**Schema revisions** 1, 2, 19, 34 ([revision 34 input](contracts/domain-request.r34.schema.json)) | `ImportSettingsView` |
| `imports.history` | **Query**<br>`workId`: `?Id`<br>`projectId`: `?ProjectId`<br>`page`: `PageRequest`<br><br>**Schema revisions** 1, 19, 34 ([revision 34 input](contracts/domain-request.r34.schema.json)) | `ImportedWorkEvidencePage` |
| `imports.cancel` | **Command**<br>`runId`: `Id`<br>`expectedRevision`: `Revision`<br><br>**Schema revisions** 1, 19, 34 ([revision 34 input](contracts/domain-request.r34.schema.json)) | `MutationSummary` |
| `imports.sync` | **Command**<br>`configId`: `Id`<br>`expectedRevision`: `Revision`<br><br>**Schema revisions** 1, 2, 19, 34 ([revision 34 input](contracts/domain-request.r34.schema.json)) | `ImportRun` |

### Maintenance

**Owner:** MaintenanceService. Exact preview/revisions and retention/reference holds; no pressure-driven deletion of retained documents or authored history.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `maintenance.prune_diagnostics` | **Command**<br>`previewOnly`: `bool`<br>`previewId`: `?Id`<br>`expectedRevision`: `?Revision`<br>`olderThanMs`: `Counter`<br>`maxItems`: `Limit` | `PrunePreview` |
| `maintenance.prune_index_runs` | **Command**<br>`previewOnly`: `bool`<br>`previewId`: `?Id`<br>`expectedRevision`: `?Revision`<br>`olderThanMs`: `Counter`<br>`maxItems`: `Limit` | `PrunePreview` |
| `maintenance.prune_messages` | **Command**<br>`previewOnly`: `bool`<br>`previewId`: `?Id`<br>`expectedRevision`: `?Revision`<br>`olderThanMs`: `Counter`<br>`maxItems`: `Limit` | `PrunePreview` |
| `maintenance.prune_sessions` | **Command**<br>`previewOnly`: `bool`<br>`previewId`: `?Id`<br>`expectedRevision`: `?Revision`<br>`olderThanMs`: `Counter`<br>`maxItems`: `Limit` | `PrunePreview` |
| `maintenance.inspect` | **Query**<br>`previewId`: `Id`<br><br>**Schema revisions** 1, 19, 34 ([revision 34 input](contracts/domain-request.r34.schema.json)) | `PruneInspection` |
| `maintenance.scheduled_prune` | **Command**<br>`target`: `PruneKind`<br>`retentionDays`: `?Limit`<br>`maxItems`: `Limit`<br><br>**Schema revisions** 1, 19, 34 ([revision 34 input](contracts/domain-request.r34.schema.json)) | `PruneInspection` |
| `maintenance.cancel` | **Command**<br>`previewId`: `Id`<br>`expectedRevision`: `Revision`<br><br>**Schema revisions** 1, 19, 34 ([revision 34 input](contracts/domain-request.r34.schema.json)) | `PruneInspection` |

### Repository Docs

**Owner:** DocumentationService. Source/version-bound generated repository docs with scoped writes and ordinary router/approval/completion rules.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `repository_docs.generate` | **Command**<br>`repositoryId`: `Id`<br>`views`: `ViewSelection`<br>`expectedRevision`: `Revision`<br>`outputRootId`: `Id`<br>`topics`: `NonEmpty<Label>`<br>`analysisRunId`: `?Id`<br>`delivery`: `?RepositoryDocsDelivery`<br><br>**Schema revisions** 1, 14, 35 ([revision 35 input](contracts/domain-request.r35.schema.json)) | `OperationRef` |

### Mcp Server

**Owner:** McpServerAdapter and ConfigurationService. Incoming MCP adapter uses shared application services. Internal human configuration only; not automatically MCP-exposed. stdio/loopback HTTP, current principal/grant, explicit scope, read-default policy, receipts and publication revocation apply. Protocol/session/client labels never mint authority.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `mcp_server.status` | **Query**<br>No caller fields | `McpInboundStatus` |
| `mcp_server.configure` | **Command**<br>`expectedRevision`: `Revision`<br>`enabled`: `bool`<br>`bindings`: `Items<McpServerBinding>`<br>`httpPort`: `?Port` | `McpInboundStatus` |
| `mcp_server.clients` | **Query**<br>`page`: `PageRequest` | `Page<McpClientAccess>` |
| `mcp_server.set_client_access` | **Command**<br>`action`: `McpClientAccessAction` | `McpClientAccess` |

### Evals

**Owner:** EvaluationService. Shared gateway host authority validates current session/project visibility on admission and publication. Supplied snapshots are draft measurements, never active suites or approval evidence. Deterministic evaluation reads immutable durable records and writes only evaluation reports, receipts and their audit history; no work, repository or Knowledge mutation. Only passed and failed enter rates; preserve all explicit ungraded outcomes and reason counts at every level. Per-step complete effective revision manifests are required for Exact attribution; missing attribution is Mixed, never stamped with current revisions.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `evals.grade` | **Command**<br>`sessionId`: `Id`<br>`suite`: `EvalSuiteSnapshot` | `EvalReport` |
| `evals.results` | **Query**<br>`sessionId`: `Id`<br>`page`: `PageRequest` | `EvalReportPage` |
| `evals.suites` | **Query**<br>`page`: `PageRequest`<br><br>**Schema revisions** 23, 34, 37, 38 ([revision 38 input](contracts/domain-request.r38.schema.json)) | `EvalSuitePage` |
| `evals.suite` | **Query**<br>`suiteId`: `Id`<br>`revision`: `?Revision`<br><br>**Schema revisions** 23, 34, 37, 38 ([revision 38 input](contracts/domain-request.r38.schema.json)) | `EvalSuiteRecord` |
| `evals.suite_history` | **Query**<br>`suiteId`: `Id`<br>`page`: `PageRequest`<br><br>**Schema revisions** 23, 34, 37, 38 ([revision 38 input](contracts/domain-request.r38.schema.json)) | `EvalSuitePage` |
| `evals.draft_suite` | **Command**<br>`suiteId`: `?Id`<br>`expectedRevision`: `?Revision`<br>`name`: `Label`<br>`documentation`: `ArtifactRef`<br>`measures`: `NonEmpty<EvalSubjectRef>`<br>`checks`: `NonEmpty<EvalDeterministicCheck>`<br>`resources`: `Items<EvalSuiteResourceInput>`<br>`rationale`: `?Content`<br><br>**Schema revisions** 23, 34, 37, 38 ([revision 38 input](contracts/domain-request.r38.schema.json)) | `EvalSuiteRecord` |
| `evals.propose_suite` | **Command**<br>`suiteId`: `Id`<br>`expectedRevision`: `Revision`<br>`contentDigest`: `Digest`<br><br>**Schema revisions** 23, 34, 37, 38 ([revision 38 input](contracts/domain-request.r38.schema.json)) | `ProposalRecord` |
| `evals.activate_suite` | **Command**<br>`suiteId`: `Id`<br>`expectedRevision`: `Revision`<br>`targetRevision`: `Revision`<br>`proposalId`: `?Id`<br><br>**Schema revisions** 23, 34, 37, 38 ([revision 38 input](contracts/domain-request.r38.schema.json)) | `EvalSuiteRecord` |
| `evals.accept_exception` | **Command**<br>`suiteId`: `Id`<br>`expectedRevision`: `Revision`<br>`checkId`: `Id`<br>`matchedInstance`: `EvalStepSource`<br>`reason`: `Content`<br><br>**Schema revisions** 23, 34, 37, 38 ([revision 38 input](contracts/domain-request.r38.schema.json)) | `EvalSuiteRecord` |
| `evals.grade_mcp_command` | **Command**<br>`projectId`: `ProjectId`<br>`commandId`: `Id`<br>`suite`: `EvalSuiteSnapshot`<br><br>**Schema revisions** 35, 39 ([revision 39 input](contracts/domain-request.r39.schema.json)) | `EvalMcpCommandReport` |
| `evals.mcp_results` | **Query**<br>`projectId`: `ProjectId`<br>`commandId`: `Id`<br>`page`: `PageRequest`<br><br>**Schema revisions** 35, 39 ([revision 39 input](contracts/domain-request.r39.schema.json)) | `EvalMcpCommandPage` |
| `evals.suite_results` | **Query**<br>`suiteId`: `Id`<br>`projectId`: `?ProjectId`<br>`suiteRevision`: `?Revision`<br>`page`: `PageRequest`<br><br>**Schema revisions** 41 ([revision 41 input](contracts/domain-request.r41.schema.json)) | `EvalSuiteResultsPage` |
| `evals.suite_run_evidence` | **Query**<br>`projectId`: `ProjectId`<br>`runId`: `Id`<br>`evidenceKind`: `EvalSuiteEvidenceKind`<br>`evidenceId`: `Id`<br>`instanceIndex`: `?Counter`<br><br>**Schema revisions** 41 ([revision 41 input](contracts/domain-request.r41.schema.json)) | `EvalSuiteRunEvidence` |
| `evals.suite_run_history` | **Query**<br>`projectId`: `ProjectId`<br>`suiteId`: `Id`<br>`suiteRevision`: `?Revision`<br>`page`: `PageRequest`<br><br>**Schema revisions** 41 ([revision 41 input](contracts/domain-request.r41.schema.json)) | `EvalSuiteRunHistoryPage` |
| `evals.suite_run_policy` | **Query**<br>`projectId`: `ProjectId`<br>`suiteId`: `Id`<br><br>**Schema revisions** 41 ([revision 41 input](contracts/domain-request.r41.schema.json)) | `EvalSuiteRunPolicyStatus` |
| `evals.suite_run_estimate` | **Query**<br>`projectId`: `ProjectId`<br>`suiteId`: `Id`<br>`suiteRevision`: `Revision`<br>`modelId`: `Id`<br>`repetitions`: `Counter`<br>`maxTokens`: `Counter`<br>`limitMicroUsd`: `?Counter`<br><br>**Schema revisions** 41 ([revision 41 input](contracts/domain-request.r41.schema.json)) | `EvalSuiteRunEstimate` |
| `evals.start_suite_run` | **Command**<br>`projectId`: `ProjectId`<br>`suiteId`: `Id`<br>`suiteRevision`: `Revision`<br>`modelId`: `Id`<br>`repetitions`: `Counter`<br>`maxTokens`: `Counter`<br>`limitMicroUsd`: `?Counter`<br>`expectedEstimate`: `Digest`<br><br>**Schema revisions** 41 ([revision 41 input](contracts/domain-request.r41.schema.json)) | `EvalSuiteRun` |
| `evals.suite_run` | **Query**<br>`projectId`: `ProjectId`<br>`runId`: `Id`<br><br>**Schema revisions** 41 ([revision 41 input](contracts/domain-request.r41.schema.json)) | `EvalSuiteRun` |
| `evals.schedule_suite_run` | **Command**<br>`projectId`: `ProjectId`<br>`suiteId`: `Id`<br>`suiteRevision`: `Revision`<br>`modelId`: `Id`<br>`repetitions`: `Counter`<br>`maxTokens`: `Counter`<br><br>**Schema revisions** 41 ([revision 41 input](contracts/domain-request.r41.schema.json)) | `EvalSuiteRun` |
| `evals.configure_suite_runs` | **Command**<br>`projectId`: `ProjectId`<br>`suiteId`: `Id`<br>`expectedRevision`: `Revision`<br>`enabled`: `bool`<br>`autoRunProposals`: `bool`<br>`modelId`: `Id`<br>`repetitions`: `Counter`<br>`maxTokens`: `Counter`<br>`limitMicroUsd`: `Counter`<br>`managedAssignmentId`: `?AssignmentId`<br><br>**Schema revisions** 41 ([revision 41 input](contracts/domain-request.r41.schema.json)) | `EvalSuiteRunPolicy` |
| `evals.skill_delivery_report` | **Query**<br>`scope`: `DataScope`<br>`startMs`: `Counter`<br>`endMs`: `Counter`<br>`page`: `PageRequest`<br><br>**Schema revisions** 36 ([revision 36 input](contracts/domain-request.r36.schema.json)) | `EvalSkillDeliveryPage` |

### Watch

**Owner:** WatchService. Watchers observe a source on an agent's behalf and wake its session with the observed outcome; no agent polling. Watcher messages are a host-only input class no agent or package can create. Launching (a process or a probe command) and stopping reuse the process.execute and process.cancel services and their authority; reviewer roles may create observing watchers but cannot launch or stop processes through a watcher. Outcomes are only what the process supervisor or the host clock observed.

| Operation | Mode and input fields | Typed result value |
| --- | --- | --- |
| `watch.create` | **Command**<br>`process`: `?ProcessSpec`<br>`probe`: `?WatchProbe`<br>`timer`: `?WatchTimer`<br>`file`: `?WatchFile`<br>`github`: `?WatchGithubTarget`<br>`matching`: `?WatchMatch`<br>`tailBytes`: `?ByteLimit`<br>`maxLifetimeMs`: `?Counter`<br>`attachedProcess`: `?WatchAttachedProcess`<br>`assignmentId`: `?AssignmentId`<br><br>**Schema revisions** 8, 9, 18 ([revision 18 input](contracts/domain-request.r18.schema.json)) | `WatcherRecord` |
| `watch.list` | **Query**<br>`sessionId`: `?Id`<br>`featureId`: `?RootId`<br>`states`: `?Items<WatcherState>`<br>`page`: `PageRequest`<br><br>**Schema revisions** 8, 9, 18 ([revision 18 input](contracts/domain-request.r18.schema.json)) | `WatcherPage` |
| `watch.inspect` | **Query**<br>`watcherId`: `Id`<br><br>**Schema revisions** 8, 9, 18 ([revision 18 input](contracts/domain-request.r18.schema.json)) | `WatcherRecord` |
| `watch.cancel` | **Command**<br>`watcherId`: `Id`<br>`expectedRevision`: `Revision`<br>`stopProcess`: `bool`<br><br>**Schema revisions** 8, 9, 18 ([revision 18 input](contracts/domain-request.r18.schema.json)) | `WatcherRecord` |

## Domain types

Reference names reused from earlier shared/provider/data contracts retain their existing schema definitions; they are not redeclared here. Other types below are closed records, enumerations or `kind`-tagged unions. Generic lists/pages and scalar bounds are native checked support types. A field marked *revision N+* was introduced at schema revision N: callers that negotiated an earlier revision never receive it and may not send it.

### RepositoryDocsDelivery

`Stage`, `Commit`, `CommitAndPush`.

### PackageContent

| Field | Type |
| --- | --- |
| `packageId` | `Id` |
| `contributionId` | `Label` |
| `contentKind` | `Label` |
| `manifestDigest` | `Digest` |
| `artifact` | `ArtifactRef` |

### PackageWorkflowGate

| Field | Type |
| --- | --- |
| `packageId` | `Id` |
| `contributionId` | `Label` |
| `manifestDigest` | `Digest` |
| `reason` | `Content` |

### LifeState

`Active`, `Archived`, `Deleted`.

### WorkKind

`Feature`, `Issue`, `Task`.

### AccessMode

`Full`, `Project`.

### ApprovalState

`Pending`, `Approved`, `Rejected`, `Superseded`, `Expired`.

### InstructionState

`Draft`, `Proposed`, `Approved`, `Rejected`.

### ReviewState

`Pending`, `Running`, `ChangesRequired`, `Ready`, `Blocked`.

### TrustLevel

`Trusted`, `Untrusted`, `Inferred`, `Unresolved`.

### ItemState

`Enabled`, `Disabled`, `Unavailable`, `Partial`, `Healthy`, `Failed`.

### UsagePriceKind

`Reported`, `Estimated`, `Free`, `Untracked`.

### Severity

`Info`, `Warning`, `Error`.

### DiagnosticOutcome

`Running`, `Succeeded`, `Partial`, `Stale`, `Cancelled`, `Retryable`, `Failed`.

### DiagnosticErrorClass

`Transient`, `Timeout`, `Cancelled`, `Configuration`, `Authentication`, `Permission`, `NotFound`, `InvalidInput`, `ResourceExhausted`, `Dependency`, `Corruption`, `Internal`, `Unknown`.

### HealthState

`Healthy`, `Degraded`, `Failed`, `Unavailable`.

### DiagnosticOrigin

`Host`, `Reported`.

### MetricAvailability

`Available`, `Unavailable`.

### TierName

`Max`, `High`, `Mid`, `Low`.

### EffortName

`Default`, `Minimal`, `Low`, `Medium`, `High`, `XHigh`, `Max`.

### DbEngine

`Sqlite`, `MariaDb`, `MySql`, `Postgres`, `SqlServer`.

### JobKind

`Native`, `Inference`.

### ProposalDecision

`Approve`, `Reject`.

### GitActionKind

`Create`, `Attach`, `Inspect`.

### LeaseState

`Waiting`, `Held`, `Releasing`, `Uncertain`, `Released`.

### ResourcePriority

`Low`, `Medium`, `High`, `Critical`.

### ResourceScope

`Machine`, `Project`.

### LeaseEnd

`Released`, `Expired`, `Cancelled`, `Reconciled`.

### DeliveryMode

`ReadOnly`, `WriteEnabled`.

### PriceOrigin

`OfficialSnapshot`, `ProviderReported`, `UserConfigured`, `LocalFree`, `Untracked`.

### DecisionQuestionType

`choice`, `noul`, `score`, `box`.

### AccountAction

`BeginSignIn`, `CompleteSignIn`, `Refresh`, `Disconnect`, `Inspect`.

### EndpointKind

`OpenAiResponses`, `CodexSubscriptionResponses`, `AnthropicMessages`, `ClaudeSubscriptionMessages`, `OpenRouterChat`, `CompatibleChat`, `Embedding`, `SystemOne`.

### ToolProfile

`VerifiedRead`, `Full`, `Project`, `Confined`.

### PruneKind

`Diagnostics`, `IndexRuns`, `Messages`, `Sessions`.

### QueueResolution

`Retry`, `Reconcile`, `AcknowledgePoison`, `CancelBeforeDispatch`.

### UpdateChannel

`Stable`, `Prerelease`.

### ReleasePolicy

`Automatic`, `AskMe`, `Disabled`.

### SortDirection

`Ascending`, `Descending`.

### MetadataObjectKind

`Catalog`, `Schema`, `Table`, `View`, `Column`, `Index`, `Constraint`, `Procedure`, `Type`, `GraphEntity`, `GraphEdge`.

### KnowledgeKind

`Fact`, `Decision`, `Lesson`, `Constraint`, `Finding`, `Proposal`.

### KnowledgeState

`Active`, `Challenged`, `Verified`, `Retracted`.

### MessageClass

`Instruction`, `Status`, `Question`, `Evidence`.

### RetainedMessageKind

`Info`, `Question`, `Request`, `Blocker`, `Announcement`.

### RetainedMessageState

`Open`, `Answered`, `Declined`.

### RetainedMessageResolution

`Answered`, `Declined`.

### RetainedDeliveryState

`Pending`, `Delivered`, `Read`, `Answered`, `Declined`.

### PageRequest

| Field | Type |
| --- | --- |
| `limit` | `Limit` |
| `cursor` | `?Cursor` |

### RevisionedRef

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |

### RegisteredPath

| Field | Type |
| --- | --- |
| `rootId` | `Id` |
| `relative` | `RelativePath` |

### FileSource

| Field | Type |
| --- | --- |
| `artifact` | `ArtifactRef` |

### OperationRef

| Field | Type |
| --- | --- |
| `operationId` | `OperationId` |
| `state` | `OperationState` |

### MutationSummary

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |
| `changed` | `bool` |

### PlanApproval

| Field | Type |
| --- | --- |
| `proposalId` | `Id` |
| `planRevision` | `Revision` |
| `planDigest` | `Digest` |
| `state` | `ApprovalState` |

### ProjectRecord

| Field | Type |
| --- | --- |
| `id` | `ProjectId` |
| `revision` | `Revision` |
| `name` | `Label` |
| `description` | `Content` |
| `repositoryIds` | `Items<Id>` |
| `lifecycle` | `LifeState` |
| `accessMode` | `AccessMode` |

### WorkRecord

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |
| `projectId` | `ProjectId` |
| `kind` | `WorkKind` |
| `title` | `Label` |
| `description` | `Content` |
| `statusId` | `Id` |
| `priority` | `i32` |
| `repositoryIds` | `Items<Id>` |
| `parentId` | `?Id` |
| `plan` | `?ArtifactRef` |
| `approval` | `?PlanApproval` |
| `dependencyIds` | `Items<Id>` |
| `assignedAgentId` | `?Id` |
| `callerRef` | `?Id` |
| `goals` | `Items<Content>` |
| `requirements` | `Items<RequirementItem>` |
| `acceptance` | `Items<AcceptanceCriterion>` |
| `inheritsRequirementIds` | `Items<Id>` |
| `touches` | `Items<TouchRef>` |
| `links` | `Items<WorkLink>` |
| `comments` | `Rows<WorkComment>` |
| `handoffs` | `Rows<HandoffRecord>` |
| `attempts` | `Rows<WorkAttempt>` |
| `claim` | `?ClaimRecord` |
| `mergedAwaitingAcceptance` | `bool` |
| `acceptanceReport` | `?ArtifactRef` |
| `detailCursor` | `?Cursor` |
| `detailCoverage` | `Coverage` |
| `commentCount` | `Counter` |
| `handoffCount` | `Counter` |
| `attemptCount` | `Counter` |
| `pendingPlan` | `?PendingFeaturePlan` |
| `dependentIds` | `Items<Id>` |
| `manualOrder` | `?Counter` |
| `githubIssue` | `?GithubIssueTracking` |
| `readiness` | `?ReadinessAssessment` · *revision 2+* |
| `queueRevision` | `?Revision` · *revision 2+* |
| `workflowRevision` | `?Revision` · *revision 2+* |
| `acceptanceTests` | `?Items<AcceptanceCriterion>` · *revision 2+* |
| `pendingReadiness` | `?ReadinessAssessment` · *revision 2+* |
| `taskType` | `?WorkItemType` · *revision 3+* |
| `labels` | `?Items<Label>` · *revision 3+* |
| `previousInheritance` | `?WorkInheritanceOrigin` · *revision 3+* |
| `budget` | `?FeatureBudgetView` · *revision 3+* |

### PlanDraft

| Field | Type |
| --- | --- |
| `content` | `ArtifactRef` |
| `acceptance` | `Items<AcceptanceCriterion>` |
| `repositoryIds` | `Items<Id>` |
| `goals` | `Items<Content>` |
| `requirements` | `Items<RequirementItem>` |
| `acceptanceTests` | `Items<AcceptanceCriterion>` |

### AcceptanceCriterion

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `text` | `Content` |
| `evidenceIds` | `Items<Id>` |
| `state` | `CriterionState` |

### ProjectPatch

| Field | Type |
| --- | --- |
| `name` | `?Label` |
| `description` | `?Content` |
| `accessMode` | `?AccessMode` |

### DependencyEdge

| Field | Type |
| --- | --- |
| `predecessor` | `Id` |
| `successor` | `Id` |

### DependencyReplacement

| Field | Type |
| --- | --- |
| `edges` | `Items<DependencyEdge>` |

### EvidenceLink

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `targetId` | `Id` |
| `artifact` | `ArtifactRef` |
| `summary` | `Content` |
| `actorId` | `?ActorId` · *revision 2+* |
| `occurredAtMs` | `?Counter` · *revision 2+* |
| `repositoryId` | `?Id` · *revision 2+* |
| `revision` | `?Text` · *revision 2+* |

### StatusRecord

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |
| `label` | `Label` |
| `category` | `Label` |
| `rank` | `Counter` |
| `workflowRevision` | `?Revision` · *revision 3+* |
| `affectedWorkDigest` | `?Digest` · *revision 3+* |
| `affectedWorkCount` | `?Counter` · *revision 3+* |

### ClaimRecord

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `workId` | `Id` |
| `ownerId` | `ActorId` |
| `fence` | `Counter` |
| `expiresAtMs` | `Counter` |
| `state` | `LeaseState` |

### LineageRecord

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `parentId` | `?Id` |
| `kind` | `Label` |
| `relatedId` | `Id` |
| `summary` | `Content` |
| `actorId` | `?ActorId` · *revision 2+* |
| `occurredAtMs` | `?Counter` · *revision 2+* |
| `repositoryId` | `?Id` · *revision 2+* |
| `revision` | `?Text` · *revision 2+* |
| `actorAttribution` | `?ActorAttribution` · *revision 3+* |

### ActorAttribution

`Recorded`, `Unknown`.

### AgentPage

| Field | Type |
| --- | --- |
| `items` | `Rows<AgentSummary>` |
| `nextCursor` | `?Cursor` |

### AgentSummary

| Field | Type |
| --- | --- |
| `assignmentId` | `AssignmentId` |
| `rootId` | `RootId` |
| `workId` | `RootId` |
| `parentId` | `?AssignmentId` |
| `roleId` | `Id` |
| `state` | `OperationState` |
| `sessionId` | `Id` |
| `revision` | `Revision` |
| `createdAtMs` | `Counter` |

### AgentRecord

| Field | Type |
| --- | --- |
| `assignmentId` | `AssignmentId` |
| `rootId` | `RootId` |
| `revision` | `Revision` |
| `roleId` | `Id` |
| `state` | `OperationState` |
| `checkpoint` | `?ArtifactRef` |
| `blockers` | `Items<Id>` |

### AgentMessage

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |
| `fromAssignmentId` | `?AssignmentId` |
| `toAssignmentId` | `AssignmentId` |
| `messageClass` | `MessageClass` |
| `content` | `Content` |
| `artifactRefs` | `Items<ArtifactRef>` |
| `acknowledged` | `bool` |

### RetainedMessage

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `projectId` | `ProjectId` |
| `channel` | `Label` |
| `kind` | `RetainedMessageKind` |
| `fromActorId` | `ActorId` |
| `fromSessionId` | `?Id` |
| `from` | `RetainedActor` |
| `body` | `Content` |
| `createdAtMs` | `Counter` |
| `state` | `?RetainedMessageState` |
| `blocking` | `bool` |
| `toSessionId` | `?Id` |
| `toHuman` | `bool` |
| `itemId` | `?RootId` |
| `featureId` | `?RootId` |
| `resourceName` | `?Text` |
| `inReplyToId` | `?Id` |
| `resolvedByActorId` | `?ActorId` |
| `resolvedBy` | `?RetainedActor` |
| `resolvedAtMs` | `?Counter` |
| `delivery` | `?RetainedDeliveryState` |
| `handedOver` | `?bool` |

### RetainedActor

| Field | Type |
| --- | --- |
| `name` | `Text` |
| `kind` | `Text` |
| `sessionId` | `?Id` |
| `harness` | `?Text` |
| `model` | `?Text` |
| `host` | `?Text` |

### RetainedPostResult

| Field | Type |
| --- | --- |
| `created` | `bool` |
| `message` | `RetainedMessage` |
| `recipients` | `Counter` |
| `resolved` | `?RetainedMessage` |
| `itemVersions` | `?Items<RetainedItemVersion>` |

### RetainedInboxResult

| Field | Type |
| --- | --- |
| `items` | `Rows<RetainedMessage>` |
| `nextCursor` | `Cursor` |

### RetainedAckResult

| Field | Type |
| --- | --- |
| `acked` | `Counter` |
| `messages` | `Rows<RetainedMessageLine>` |
| `itemVersions` | `?Items<RetainedItemVersion>` |

### RetainedItemVersion

| Field | Type |
| --- | --- |
| `key` | `Id` |
| `version` | `Revision` |

### RetainedHistoryPage

| Field | Type |
| --- | --- |
| `items` | `Rows<RetainedMessage>` |
| `nextBefore` | `?Counter` |

### RetainedMessageLine

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `kind` | `RetainedMessageKind` |
| `from` | `Text` |
| `summary` | `Text` |
| `createdAtMs` | `Counter` |
| `fromSessionId` | `?Id` |
| `itemId` | `?RootId` |
| `state` | `?RetainedMessageState` |
| `blocking` | `?bool` |
| `delivery` | `?RetainedDeliveryState` |
| `handedOver` | `?bool` |

### RetainedMessageEvent

| Field | Type |
| --- | --- |
| `sequence` | `Counter` |
| `projectId` | `ProjectId` |
| `messageId` | `Id` |
| `kind` | `Text` |
| `actor` | `RetainedActor` |
| `createdAtMs` | `Counter` |
| `recipient` | `?Text` |
| `message` | `?RetainedMessageLine` |

### RetainedEventPage

| Field | Type |
| --- | --- |
| `items` | `Rows<RetainedMessageEvent>` |
| `nextSequence` | `Counter` |

### CheckpointRecord

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |
| `assignmentId` | `AssignmentId` |
| `transcriptSequence` | `Counter` |
| `content` | `ArtifactRef` |

### SessionRecord

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |
| `title` | `Label` |
| `rootId` | `?RootId` |
| `contextEpoch` | `Counter` |
| `closed` | `bool` |
| `createdAtMs` | `?Counter` · *revision 2+* |
| `lastActivityMs` | `?Counter` · *revision 2+* |
| `projectId` | `?ProjectId` · *revision 33+* |
| `acceptsInput` | `?bool` · *revision 33+* |

### ContextSource

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `kind` | `Label` |
| `sourceRevision` | `Revision` |
| `artifact` | `?ArtifactRef` |
| `tokenEstimate` | `Counter` |

### ScreenContext

| Field | Type |
| --- | --- |
| `screenId` | `Id` |
| `projectId` | `?ProjectId` |
| `rootId` | `?RootId` |
| `selectedIds` | `Items<Id>` |
| `helpTopicId` | `Id` |
| `revision` | `Revision` |

### RepositoryRecord

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |
| `name` | `Label` |
| `remoteUrl` | `?Url` |
| `projectIds` | `Items<ProjectId>` |
| `primary` | `bool` |
| `lifecycle` | `LifeState` |
| `coverage` | `Coverage` |
| `indexedViewIds` | `Items<Id>` |

### RepositoryText

| Field | Type |
| --- | --- |
| `repositoryId` | `Id` |
| `viewId` | `Id` |
| `content` | `ArtifactRef` |
| `coverage` | `Coverage` |

### IndexRunRecord

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |
| `repositoryIds` | `Items<Id>` |
| `stage` | `Label` |
| `state` | `OperationState` |
| `completedUnits` | `Counter` |
| `totalUnits` | `?Counter` |
| `outputViews` | `Items<Id>` |
| `diagnostics` | `Items<Diagnostic>` |

### IndexSourceConfig

| Field | Type |
| --- | --- |
| `structuralLanguages` | `Items<Label>` |
| `semanticPackageIds` | `Items<Id>` |
| `excludePatterns` | `Items<Text>` |
| `maxFileBytes` | `Counter` |

### AnalysisRecord

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |
| `views` | `ViewSelection` |
| `kind` | `Label` |
| `state` | `OperationState` |
| `report` | `?ArtifactRef` |
| `coverage` | `Coverage` |
| `observation` | `?AnalysisObservation` · *revision 3+* |

### ClusterRecord

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `viewId` | `Id` |
| `name` | `Label` |
| `memberNodeIds` | `Items<Id>` |
| `score` | `Finite` |
| `details` | `?AnalysisClusterDetails` · *revision 3+* |

### MetricRecord

| Field | Type |
| --- | --- |
| `name` | `Label` |
| `value` | `Finite` |
| `unit` | `Label` |
| `sourceId` | `Id` |
| `inferred` | `bool` |

### AnalysisAvailability

`Available`, `NoData`, `Pending`, `Stale`, `Partial`, `Failed`, `Unavailable`.

### AnalysisLinkMode

`LinksOnly`, `LinksAndCommunities`.

### AnalysisRefreshMode

`VitalsOnly`, `WithProjectAnalysis`, `WithSynthesis`.

### AnalysisClusterProjection

`Overview`, `Graph`.

### AnalysisViewBinding

| Field | Type |
| --- | --- |
| `repositoryId` | `Id` |
| `viewId` | `Id` |
| `viewDigest` | `Digest` |
| `snapshot` | `RepositorySnapshot` |

### AnalysisPhaseStatus

| Field | Type |
| --- | --- |
| `phase` | `Label` |
| `state` | `OperationState` |
| `diagnostic` | `?Label` |
| `completedAtMs` | `?Counter` |

### AnalysisTrendPoint

| Field | Type |
| --- | --- |
| `view` | `AnalysisViewBinding` |
| `computedAtMs` | `Counter` |
| `baseScore` | `Finite` |
| `adjustedScore` | `?Finite` |

### AnalysisFileMetrics

| Field | Type |
| --- | --- |
| `health` | `Finite` |
| `risk` | `Finite` |
| `concern` | `Finite` |
| `trust` | `Finite` |
| `complexity` | `Counter` |
| `maxNesting` | `Counter` |
| `deepLines` | `Counter` |
| `functionCount` | `Counter` |
| `longestFunction` | `Counter` |
| `branches` | `Counter` |
| `linesAdded_90d` | `Counter` |
| `linesRemoved_90d` | `Counter` |
| `changes_90d` | `Counter` |
| `churn_30d` | `Finite` |
| `churn_90d` | `Finite` |
| `churn_365d` | `Finite` |
| `lastChangeAtMs` | `?Counter` |
| `bugFixRatio` | `Finite` |
| `recurringChurn` | `Finite` |
| `couplingStrength` | `Finite` |
| `couplingPartners` | `Counter` |
| `truckFactor` | `Counter` |
| `lintErrors` | `?Counter` |
| `lintWarnings` | `?Counter` |
| `role` | `Label` |
| `dotnetProject` | `?Label` |

### AnalysisHealthSummary

| Field | Type |
| --- | --- |
| `repositoryId` | `Id` |
| `viewId` | `Id` |
| `dotnetProject` | `?Label` |
| `baseScore` | `Finite` |
| `adjustedScore` | `?Finite` |
| `files` | `Counter` |
| `hotspots` | `Counter` |
| `alerts` | `Counter` |

### AnalysisSecuritySummary

| Field | Type |
| --- | --- |
| `repositoryId` | `Id` |
| `viewId` | `Id` |
| `score` | `Finite` |
| `complete` | `bool` |
| `critical` | `Counter` |
| `high` | `Counter` |
| `medium` | `Counter` |
| `low` | `Counter` |
| `scannedFiles` | `Counter` |

### AnalysisNarrative

| Field | Type |
| --- | --- |
| `repositoryId` | `Id` |
| `viewId` | `Id` |
| `project` | `?Label` |
| `summary` | `Content` |
| `confidence` | `Label` |
| `model` | `Label` |
| `computedAtMs` | `Counter` |
| `evidence` | `ArtifactRef` |

### AnalysisObservation

| Field | Type |
| --- | --- |
| `availability` | `AnalysisAvailability` |
| `bindings` | `Rows<AnalysisViewBinding>` |
| `computedAtMs` | `?Counter` |
| `coverage` | `Coverage` |
| `diagnostics` | `Items<Label>` |
| `phases` | `?Items<AnalysisPhaseStatus>` |
| `baseScore` | `?Finite` |
| `adjustedScore` | `?Finite` |
| `trends` | `?Items<AnalysisTrendPoint>` |
| `relatedWorkIds` | `?Items<Id>` |
| `topHotspots` | `?Rows<AnalysisMetricItem>` |
| `health` | `?Rows<AnalysisHealthSummary>` |
| `security` | `?Rows<AnalysisSecuritySummary>` |
| `nextCursor` | `?Cursor` |
| `hasMore` | `?bool` |
| `missingRepositories` | `?Rows<Id>` |
| `indexedBindings` | `?Rows<AnalysisViewBinding>` |
| `narratives` | `?Rows<AnalysisNarrative>` |

### AnalysisLinkEndpoint

| Field | Type |
| --- | --- |
| `repositoryId` | `Id` |
| `viewId` | `Id` |
| `nodeId` | `Id` |

### AnalysisLinkEvidence

| Field | Type |
| --- | --- |
| `relationship` | `Label` |
| `source` | `AnalysisLinkEndpoint` |
| `target` | `?AnalysisLinkEndpoint` |
| `targetLabel` | `?Label` |
| `resolution` | `Label` |
| `confidence` | `Finite` |
| `matchedBy` | `Label` |

### AnalysisMetricItem

| Field | Type |
| --- | --- |
| `metric` | `MetricRecord` |
| `repositoryId` | `Id` |
| `viewId` | `Id` |
| `path` | `?RelativePath` |
| `computedAtMs` | `?Counter` |
| `namespace` | `?Label` |
| `language` | `?Label` |
| `languageIndexed` | `?bool` |
| `historyCoverage` | `?Label` |
| `link` | `?AnalysisLinkEvidence` |
| `fileMetrics` | `?AnalysisFileMetrics` |

### AnalysisFleetTotals

| Field | Type |
| --- | --- |
| `repositoryCount` | `Counter` |
| `averageHealth` | `?Finite` |
| `hotspotCount` | `Counter` |
| `alertCount` | `Counter` |
| `belowHotspot` | `Counter` |
| `belowAlert` | `Counter` |

### AnalysisMetricPage

| Field | Type |
| --- | --- |
| `items` | `Rows<AnalysisMetricItem>` |
| `nextCursor` | `?Cursor` |
| `hasMore` | `bool` |
| `observation` | `AnalysisObservation` |
| `fleet` | `?AnalysisFleetTotals` |
| `found` | `?bool` |
| `language` | `?Label` |
| `languageIndexed` | `?bool` |

### AnalysisMetricPageResult

Before revision 3: exact legacy `Page<MetricRecord>`. Revision 3 and later: `AnalysisMetricPage`. Each item projects to its `metric` member, keeping item order and the continuation.

### AnalysisClusterMember

| Field | Type |
| --- | --- |
| `repositoryId` | `Id` |
| `viewId` | `Id` |
| `name` | `Label` |
| `centrality` | `Finite` |
| `internalEdges` | `Counter` |
| `externalEdges` | `Counter` |
| `foundational` | `?bool` |
| `sourceGroup` | `?Label` |
| `language` | `?Label` |
| `framework` | `?Label` |
| `clusterId` | `?Id` |

### AnalysisClusterConnection

| Field | Type |
| --- | --- |
| `clusterId` | `Id` |
| `edgeCount` | `Counter` |
| `types` | `Items<Label>` |

### AnalysisClusterDetails

| Field | Type |
| --- | --- |
| `legacyOrdinal` | `Counter` |
| `internalEdges` | `Counter` |
| `externalEdges` | `Counter` |
| `density` | `Finite` |
| `members` | `Rows<AnalysisClusterMember>` |
| `bridges` | `Items<Id>` |
| `connections` | `Rows<AnalysisClusterConnection>` |
| `nextCursor` | `?Cursor` |
| `hasMore` | `?bool` |

### AnalysisClusterItem

| Field | Type |
| --- | --- |
| `cluster` | `ClusterRecord` |

### AnalysisClusterRelationshipCount

| Field | Type |
| --- | --- |
| `relationship` | `Label` |
| `count` | `Counter` |

### AnalysisClusterGraphEdge

| Field | Type |
| --- | --- |
| `sourceRepositoryId` | `Id` |
| `sourceViewId` | `Id` |
| `targetRepositoryId` | `Id` |
| `targetViewId` | `Id` |
| `edgeCount` | `Counter` |
| `relationshipCounts` | `Items<AnalysisClusterRelationshipCount>` |
| `crossCluster` | `bool` |

### AnalysisClusterPage

| Field | Type |
| --- | --- |
| `items` | `Rows<AnalysisClusterItem>` |
| `nextCursor` | `?Cursor` |
| `hasMore` | `bool` |
| `observation` | `AnalysisObservation` |
| `modularity` | `?Finite` |
| `totalRepositories` | `?Counter` |
| `clusteredRepositories` | `?Counter` |
| `repositories` | `?Rows<AnalysisClusterMember>` |
| `links` | `?Rows<AnalysisLinkEvidence>` |
| `graphEdges` | `?Rows<AnalysisClusterGraphEdge>` |

### AnalysisClusterPageResult

Before revision 3: exact legacy `Page<ClusterRecord>`. Revision 3 and later: `AnalysisClusterPage`. Each item projects to its `cluster` member, keeping item order and the continuation.

### SchemaConnection

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |
| `name` | `Label` |
| `engine` | `DbEngine` |
| `credentialRef` | `?Id` |
| `state` | `ItemState` |
| `currentViewId` | `?Id` |
| `writesEnabled` | `bool` |
| `metadataOnly` | `bool` |
| `config` | `?ConnectionConfig` · *revision 5+* |
| `ownerId` | `?ActorId` · *revision 5+* |
| `profile` | `?SchemaAdapterProfile` · *revision 5+* |
| `coverage` | `?Coverage` · *revision 5+* |
| `lastSyncedAtMs` | `?Counter` · *revision 5+* |
| `lastError` | `?Text` · *revision 5+* |
| `activeOperationId` | `?Id` · *revision 5+* |
| `readView` | `?ResolvedViewSet` · *revision 5+* |

### ConnectionConfig

| Field | Type |
| --- | --- |
| `name` | `Label` |
| `engine` | `DbEngine` |
| `endpoint` | `Text` |
| `credentialRef` | `?Id` |
| `catalogs` | `Items<Label>` |
| `schemas` | `Items<Label>` |
| `includePatterns` | `Items<Text>` |
| `excludePatterns` | `Items<Text>` |
| `writesEnabled` | `bool` |
| `enabled` | `?bool` · *revision 5+* |
| `projectAccess` | `?Items<SchemaProjectAccess>` · *revision 5+* |
| `workspaceExposed` | `?bool` · *revision 5+* |
| `authentication` | `?SchemaAuthMode` · *revision 5+* |
| `username` | `?Label` · *revision 5+* |
| `tls` | `?SchemaTlsMode` · *revision 5+* |
| `caCertificate` | `?ArtifactRef` · *revision 5+* |
| `exposureMode` | `?SchemaExposureMode` · *revision 5+* |
| `displayName` | `?Label` · *revision 5+* |
| `environment` | `?Label` · *revision 5+* |

### SchemaObject

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `viewId` | `Id` |
| `kind` | `MetadataObjectKind` |
| `qualifiedName` | `Text` |
| `definition` | `?ArtifactRef` |
| `parentId` | `?Id` |
| `coverage` | `Coverage` |
| `metadata` | `?SchemaObjectMetadata` · *revision 5+* |

### SchemaRelation

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `viewId` | `Id` |
| `fromObjectId` | `Id` |
| `toObjectId` | `Id` |
| `relation` | `Label` |
| `inferred` | `bool` |

### SchemaCodeReference

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `objectId` | `Id` |
| `repositoryId` | `Id` |
| `graphViewId` | `Id` |
| `unitKey` | `GraphUnitKey` |
| `nodeId` | `Id` |
| `nodeName` | `Content` |
| `nodeKind` | `Label` |
| `edgeKind` | `Label` |
| `table` | `Text` |
| `column` | `?Text` |
| `extractor` | `Label` |
| `line` | `Counter` |
| `snippet` | `Content` |
| `statement` | `?Label` |

### SchemaCodeReferencePage

| Field | Type |
| --- | --- |
| `items` | `Rows<SchemaCodeReference>` |
| `hasMore` | `bool` |
| `nextCursor` | `?Cursor` |

### DbScalar

| Kind | Fields |
| --- | --- |
| `Null` | No caller fields |
| `Boolean` | `value`: `bool` |
| `Integer` | `value`: `SignedCounter` |
| `Decimal` | `value`: `Text` |
| `Text` | `value`: `Content` |
| `Bytes` | `value`: `ArtifactRef` |

### DbParameter

| Field | Type |
| --- | --- |
| `name` | `Label` |
| `value` | `DbScalar` |

### DbColumn

| Field | Type |
| --- | --- |
| `name` | `Label` |
| `dataType` | `Label` |
| `sensitive` | `bool` |

### DbRow

| Field | Type |
| --- | --- |
| `cells` | `Items<DbScalar>` |

### DatabaseLegacyRows

| Field | Type |
| --- | --- |
| `rows` | `Rows<DynamicJson>` |
| `rowCount` | `i32` |
| `columns` | `?Items<DbColumn>` · *revision 10+* |
| `truncated` | `?bool` · *revision 10+* |

### DatabaseSensitiveColumnRule

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `catalog` | `?Label` |
| `schema` | `?Label` |
| `table` | `?Label` |
| `column` | `Label` |
| `allow` | `bool` |
| `reason` | `?Content` |

### DatabaseSensitiveRuleSet

| Field | Type |
| --- | --- |
| `connectionId` | `?Id` |
| `revision` | `Revision` |
| `rules` | `Rows<DatabaseSensitiveColumnRule>` |

### DatabaseSensitiveRuleEdit

| Kind | Fields |
| --- | --- |
| `Upsert` | `rule`: `DatabaseSensitiveColumnRule` |
| `Delete` | `id`: `Id` |

### DatabaseMigrationSource

| Field | Type |
| --- | --- |
| `repositoryId` | `Id` |
| `commit` | `GitOid` |
| `path` | `RelativePath` |

### DbReadResult

| Field | Type |
| --- | --- |
| `columns` | `Items<DbColumn>` |
| `rows` | `Rows<DbRow>` |
| `truncated` | `bool` |
| `nextCursor` | `?Cursor` |
| `sourceRevision` | `?Revision` |
| `schemaDigest` | `?Digest` · *revision 9+* |

### DbWriteResult

| Field | Type |
| --- | --- |
| `connectionId` | `Id` |
| `affectedRows` | `?Counter` |
| `transactionId` | `?Id` |
| `state` | `OperationState` |
| `diagnostics` | `Items<Diagnostic>` |

### SourceEvidence

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `claimId` | `?Id` |
| `source` | `EvidenceLocator` |
| `snippet` | `Content` |
| `metadata` | `?SchemaValue` |
| `sourceRevision` | `?Text` · *revision 2+* |

### KnowledgeEntity

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |
| `label` | `Label` |
| `entityType` | `Label` |
| `aliases` | `Items<Label>` |
| `scope` | `DataScope` |
| `canonicalName` | `?Label` · *revision 2+* |
| `externalId` | `?Text` · *revision 2+* |
| `source` | `?Label` · *revision 2+* |
| `authorId` | `?ActorId` · *revision 2+* |
| `createdAtMs` | `?Counter` · *revision 2+* |
| `updatedAtMs` | `?Counter` · *revision 2+* |
| `deleted` | `?bool` · *revision 2+* |

### KnowledgeClaim

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |
| `kind` | `KnowledgeKind` |
| `subjectId` | `Id` |
| `predicate` | `Label` |
| `objectId` | `?Id` |
| `value` | `?Content` |
| `confidence` | `Probability` |
| `state` | `KnowledgeState` |
| `evidenceIds` | `Items<Id>` |
| `tags` | `Items<Label>` |
| `scope` | `DataScope` |
| `valueJson` | `?DynamicJson` |
| `normalizedText` | `?Content` |
| `effectiveAtMs` | `?Counter` |
| `supersedes` | `?Id` |
| `source` | `?Label` |
| `entryKind` | `?KnowledgeEntryKind` · *revision 2+* |
| `lifecycle` | `?KnowledgeLifecycle` · *revision 2+* |
| `origin` | `?KnowledgeOrigin` · *revision 2+* |
| `originRef` | `?Text` · *revision 2+* |
| `autonomous` | `?bool` · *revision 2+* |
| `authorId` | `?ActorId` · *revision 2+* |
| `sessionId` | `?Id` · *revision 2+* |
| `createdAtMs` | `?Counter` · *revision 2+* |
| `updatedAtMs` | `?Counter` · *revision 2+* |
| `verifiedAtMs` | `?Counter` · *revision 2+* |
| `verifiedSourceRevision` | `?Text` · *revision 2+* |
| `stale` | `?bool` · *revision 2+* |
| `supersededBy` | `?Id` · *revision 2+* |
| `lesson` | `?LessonRecord` · *revision 2+* |
| `challenges` | `?Items<LessonChallenge>` · *revision 3+* |

### ClaimDraft

| Field | Type |
| --- | --- |
| `kind` | `KnowledgeKind` |
| `subjectId` | `Id` |
| `predicate` | `Label` |
| `objectId` | `?Id` |
| `value` | `?Content` |
| `confidence` | `Probability` |
| `evidenceIds` | `Items<Id>` |
| `tags` | `Items<Label>` |
| `valueJson` | `?DynamicJson` |
| `normalizedText` | `?Content` |
| `effectiveAtMs` | `?Counter` |
| `supersedes` | `?Id` |
| `source` | `?Label` |
| `entryKind` | `?KnowledgeEntryKind` · *revision 2+* |
| `origin` | `?KnowledgeOrigin` · *revision 2+* |
| `originRef` | `?Text` · *revision 2+* |
| `lesson` | `?LessonDraft` · *revision 2+* |
| `sourceRevision` | `?Text` · *revision 2+* |

### KnowledgeBatch

| Field | Type |
| --- | --- |
| `entities` | `Items<KnowledgeEntityDraft>` |
| `claims` | `Items<ClaimDraft>` |
| `evidence` | `Items<SourceEvidence>` |

### KnowledgeEntityDraft

| Field | Type |
| --- | --- |
| `clientId` | `Id` |
| `label` | `Label` |
| `entityType` | `Label` |
| `aliases` | `Items<Label>` |
| `canonicalName` | `?Label` |
| `externalId` | `?Text` |
| `source` | `?Label` |

### KnowledgeBundle

| Field | Type |
| --- | --- |
| `entities` | `Rows<KnowledgeEntity>` |
| `claims` | `Rows<KnowledgeClaim>` |
| `evidence` | `Rows<SourceEvidence>` |
| `frontier` | `Items<Id>` |
| `nextCursor` | `?Cursor` |
| `truncated` | `bool` |
| `conflicts` | `Rows<KnowledgeConflict>` |
| `supersessionIds` | `Items<Id>` |
| `summary` | `?Content` |
| `relations` | `?Rows<KnowledgeRelation>` · *revision 2+* |
| `revisions` | `?Rows<KnowledgeRevisionEntry>` · *revision 2+* |
| `scopeRevision` | `?Revision` · *revision 2+* |

### KnowledgeQuery

| Field | Type |
| --- | --- |
| `entityIds` | `Items<Id>` |
| `claimIds` | `Items<Id>` |
| `predicates` | `Items<Label>` |
| `tags` | `Items<Label>` |
| `states` | `Items<KnowledgeState>` |
| `text` | `?Text` |
| `maxDepth` | `Depth` |
| `page` | `PageRequest` |
| `entityLimit` | `Limit` |
| `claimLimit` | `Limit` |
| `evidenceLimit` | `Limit` |
| `neighborLimit` | `Limit` |
| `includeSuperseded` | `bool` |
| `includeConflicts` | `bool` |
| `includeSupersessionChain` | `bool` |
| `includeEvidence` | `bool` |
| `confidenceMin` | `?Probability` |

### KnowledgeWriteReceipt

| Field | Type |
| --- | --- |
| `writeId` | `Id` |
| `state` | `OperationState` |
| `entityIds` | `Items<Id>` |
| `claimIds` | `Items<Id>` |
| `revision` | `Revision` |
| `diagnostics` | `Items<Diagnostic>` |
| `entityCount` | `?Counter` · *revision 2+* |
| `claimCount` | `?Counter` · *revision 2+* |
| `nextCursor` | `?Cursor` · *revision 2+* |

### DreamRun

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |
| `scope` | `DataScope` |
| `state` | `OperationState` |
| `checkpoint` | `?ArtifactRef` |
| `report` | `?ArtifactRef` |
| `proposalIds` | `Items<Id>` |
| `detail` | `?DreamRunDetail` · *revision 24+* |

### DreamRunStatus

`Queued`, `Running`, `Disabled`, `Busy`, `TooSoon`, `NoSignal`, `Blocked`, `BudgetExhausted`, `Partial`, `Failed`, `Cancelled`, `OutcomeUnknown`, `ScheduledFanout`, `Completed`.

### DreamRunTrigger

`Manual`, `Scheduled`, `Resume`.

### DreamRunDetail

| Field | Type |
| --- | --- |
| `status` | `DreamRunStatus` |
| `trigger` | `DreamRunTrigger` |
| `initiator` | `ActorId` |
| `startedAtMs` | `Counter` |
| `endedAtMs` | `?Counter` |
| `settingsRevision` | `Revision` |
| `baseInstructionRevision` | `?Revision` |
| `projectInstructionRevision` | `?Revision` |
| `modelId` | `?Id` |
| `connectionId` | `?Id` |
| `inputTokens` | `Counter` |
| `outputTokens` | `Counter` |
| `costMicroUsd` | `Counter` |
| `usageUncertain` | `bool` |
| `continuedFrom` | `?Id` |
| `canContinue` | `bool` |
| `reason` | `?Label` |
| `journalDigest` | `?Digest` |
| `evidence` | `?ArtifactRef` |

### DreamConfig

| Field | Type |
| --- | --- |
| `enabled` | `bool` |
| `instructions` | `ArtifactRef` |
| `scheduleId` | `?Id` |
| `batchLimit` | `Limit` |
| `modelId` | `?Id` · *revision 24+* |
| `effort` | `?EffortName` · *revision 24+* |
| `minimumIntervalMs` | `?Counter` · *revision 24+* |
| `maxTurns` | `?PositiveCounter` · *revision 24+* |
| `maxTokens` | `?PositiveCounter` · *revision 24+* |
| `maxElapsedMs` | `?PositiveCounter` · *revision 24+* |
| `maxMicroUsd` | `?Counter` · *revision 24+* |

### DreamEvidenceKind

`Knowledge`, `Lesson`, `Review`, `RepositorySource`, `Graph`, `Work`, `PriorAction`.

### DreamEvidenceReference

| Field | Type |
| --- | --- |
| `kind` | `DreamEvidenceKind` |
| `reference` | `Text` |
| `fingerprint` | `Digest` |
| `summary` | `Content` |

### DreamProposalChange

| Kind | Fields |
| --- | --- |
| `Retract` | No caller fields |
| `Supersede` | `replacement`: `ClaimDraft` |
| `Merge` | `other`: `RevisionedRef` |
| `SkillDraft` | No caller fields |
| `HookDraft` | No caller fields |
| `TestDraft` | No caller fields |

### DreamRevertOutcome

| Field | Type |
| --- | --- |
| `runId` | `Id` |
| `applied` | `Rows<Id>` |
| `conflicts` | `Rows<DreamRevertConflict>` |
| `remaining` | `Counter` |

### DreamRevertConflict

| Field | Type |
| --- | --- |
| `actionId` | `Id` |
| `targetId` | `Id` |
| `expectedRevision` | `Revision` |
| `currentRevision` | `?Revision` |

### DreamRevertResult

Before revision 24: exact legacy `KnowledgeWriteReceipt`. Revision 24 and later: `DreamRevertOutcome`. Successful selection outcomes project to the legacy claim; an outcome without a claim cannot be represented by a fabricated legacy record.

### DocumentTransferState

`Pending`, `Shared`, `Moved`, `Declined`.

### DocumentTransferRecord

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |
| `state` | `DocumentTransferState` |

### DocumentRecord

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |
| `scope` | `DataScope` |
| `title` | `Label` |
| `currentVersion` | `ArtifactRef` |
| `retainedVersions` | `Rows<ArtifactRef>` |
| `retrievalEnabled` | `bool` |
| `extractionState` | `ItemState` |
| `coverage` | `Coverage` |

### DocumentIndexAttempt

| Field | Type |
| --- | --- |
| `attemptId` | `Id` |
| `projectId` | `?ProjectId` |
| `purpose` | `Id` |
| `modelId` | `Id` |
| `connectionId` | `Id` |
| `endpointProfile` | `Id` |
| `providerModel` | `?Label` |
| `inputTokens` | `?Counter` |
| `outputTokens` | `?Counter` |
| `pricedMicroUsd` | `?Counter` |
| `pricingClassification` | `Id` |
| `monetaryComplete` | `bool` |
| `state` | `Id` |

### DocumentIndexActivity

| Field | Type |
| --- | --- |
| `runId` | `Id` |
| `stage` | `Id` |
| `indexedAtMs` | `?Counter` |
| `chunkCount` | `?Counter` |
| `attempts` | `Items<DocumentIndexAttempt>` |
| `moreAttempts` | `bool` |

### DocumentVisionOccurrence

| Field | Type |
| --- | --- |
| `location` | `Label` |
| `status` | `Id` |

### DocumentInspection

| Field | Type |
| --- | --- |
| `originalName` | `?Label` |
| `originalSource` | `?Label` |
| `tags` | `ArtifactTags` |
| `shares` | `Items<ProjectId>` |
| `moreShares` | `bool` |
| `visionStatus` | `Id` |
| `visionModel` | `?Id` |
| `visionConnection` | `?Id` |
| `visionOccurrences` | `Items<DocumentVisionOccurrence>` |
| `moreVisionOccurrences` | `bool` |

### DocumentDetail

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |
| `scopeRevision` | `Revision` |
| `referenceRevision` | `Revision` |
| `scope` | `DataScope` |
| `title` | `Label` |
| `currentVersion` | `?ArtifactRef` |
| `selectedVersion` | `?ArtifactRef` |
| `deletedSelectedVersionId` | `?Id` |
| `deletedSelectedAtMs` | `?Counter` |
| `deletedCurrentVersionId` | `?Id` |
| `deletedCurrentAtMs` | `?Counter` |
| `retainedVersions` | `Rows<ArtifactRef>` |
| `retainedVersionCount` | `Counter` |
| `nextVersionCursor` | `?Cursor` |
| `retrievalEnabled` | `bool` |
| `extractionState` | `ItemState` |
| `coverage` | `Coverage` |
| `indexActivity` | `?DocumentIndexActivity` · *revision 28+* |
| `inspection` | `?DocumentInspection` · *revision 28+* |

### DocumentLibraryPage

| Field | Type |
| --- | --- |
| `items` | `Rows<DocumentDetail>` |
| `nextCursor` | `?Cursor` |
| `hasMore` | `bool` |
| `snapshotRevision` | `Revision` |

### DocumentResult

Before revision 25: exact legacy `DocumentRecord`. Revision 25 and later: `DocumentDetail`. Successful selection outcomes project to the legacy claim; an outcome without a claim cannot be represented by a fabricated legacy record.

### DocumentListResult

Before revision 25: exact legacy `Page<DocumentRecord>`. Revision 25 and later: `DocumentLibraryPage`. Successful selection outcomes project to the legacy claim; an outcome without a claim cannot be represented by a fabricated legacy record.

### ResolvedDocumentCitation

| Field | Type |
| --- | --- |
| `citation` | `Citation` |
| `text` | `Text` |

### InstructionRecord

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |
| `name` | `Label` |
| `scope` | `DataScope` |
| `content` | `ArtifactRef` |
| `sourcePath` | `?RegisteredPath` |
| `approved` | `bool` |
| `applicability` | `Items<Label>` |
| `author` | `?ActorId` · *revision 8+* |
| `sessionId` | `?Id` · *revision 8+* |
| `rationale` | `?Content` · *revision 8+* |
| `state` | `?InstructionState` · *revision 8+* |
| `approvalOutcome` | `?ApprovalState` · *revision 8+* |
| `lessonIds` | `?Items<Id>` · *revision 8+* |

### ProposalRecord

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |
| `contentDigest` | `Digest` |
| `state` | `ApprovalState` |
| `operationKind` | `Label` |
| `targetId` | `Id` |
| `targetRevision` | `Revision` |
| `summary` | `Content` |
| `artifact` | `?ArtifactRef` |

### NotificationRecord

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |
| `title` | `Label` |
| `body` | `Content` |
| `decisionId` | `?Id` |
| `rootId` | `?RootId` |
| `acknowledged` | `bool` |
| `createdAtMs` | `Counter` |
| `category` | `?Label` · *revision 3+* |
| `projectId` | `?ProjectId` · *revision 3+* |
| `read` | `?bool` · *revision 3+* |
| `sourceId` | `?Id` · *revision 3+* |
| `links` | `?Items<NotificationLink>` · *revision 3+* |
| `requiresInput` | `?bool` · *revision 3+* |

### NotificationConfig

| Field | Type |
| --- | --- |
| `desktopEnabled` | `bool` |
| `kinds` | `Items<Label>` |

### CodeReviewSeverity

`Blocker`, `Major`, `Minor`, `Informational`.

### CodeReviewResolution

| Kind | Fields |
| --- | --- |
| `FixVerified` | `candidateHead`: `GitOid`<br>`focusedCheckIds`: `Items<Id>` |
| `NotActionable` | No caller fields |
| `Followup` | `bugId`: `Id`<br>`reviewThreadReply`: `Url` |
| `NeedsHuman` | `decisionId`: `Id` |

### LocalReviewDiff

| Field | Type |
| --- | --- |
| `repositoryId` | `Id` |
| `worktreeId` | `Id` |
| `base` | `GitOid` |
| `head` | `GitOid` |

### LocalReviewTarget

| Field | Type |
| --- | --- |
| `taskId` | `Id` |
| `diffs` | `Items<LocalReviewDiff>` |

### LocalReviewEvidence

| Field | Type |
| --- | --- |
| `target` | `LocalReviewTarget` |
| `diffDigest` | `Digest` |
| `state` | `ReviewObservationState` |
| `reviewerActorId` | `?Id` |
| `reviewerSessionId` | `?Id` |
| `completedAt` | `?Counter` |
| `findingCount` | `Counter` |
| `report` | `?ArtifactRef` |

### ReviewCheckDiagnosis

| Field | Type |
| --- | --- |
| `failedCheckId` | `Id` |
| `diagnosis` | `Content` |

### ReviewChangeReason

| Kind | Fields |
| --- | --- |
| `RequiredCheck` | `failedCheckId`: `Id` |
| `Finding` | `findingId`: `Id` |

### ReviewClassifiedChange

| Field | Type |
| --- | --- |
| `changeDigest` | `Digest` |
| `reason` | `ReviewChangeReason` |

### ReviewCandidateRepair

| Field | Type |
| --- | --- |
| `originalReviewId` | `Id` |
| `expectedReviewRevision` | `Revision` |
| `repositoryId` | `Id` |
| `reviewedHead` | `GitOid` |
| `candidateHead` | `GitOid` |
| `diagnoses` | `Items<ReviewCheckDiagnosis>` |
| `changes` | `Rows<ReviewClassifiedChange>` |
| `focusedCheckIds` | `Items<Id>` |
| `verificationReport` | `ArtifactRef` |

### ReviewRecord

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |
| `rootId` | `RootId` |
| `state` | `ReviewState` |
| `barrier` | `?ArtifactRef` |
| `findingIds` | `Items<Id>` |
| `headDigest` | `Digest` |
| `sources` | `Items<ReviewSourceEvidence>` |
| `localReview` | `?LocalReviewEvidence` · *revision 15+* |
| `candidateRepair` | `?ReviewCandidateRepair` · *revision 15+* |

### ReviewFinding

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |
| `reviewId` | `Id` |
| `summary` | `Content` |
| `location` | `?Text` |
| `severity` | `Severity` |
| `actionable` | `bool` |
| `response` | `?Content` |
| `evidence` | `Items<ArtifactRef>` |
| `codeSeverity` | `?CodeReviewSeverity` · *revision 15+* |
| `resolution` | `?CodeReviewResolution` · *revision 15+* |

### ReviewReadiness

| Field | Type |
| --- | --- |
| `ready` | `bool` |
| `reviewIds` | `Items<Id>` |
| `blockerIds` | `Items<Id>` |
| `headDigest` | `Digest` |
| `policyRevision` | `Revision` |
| `candidateRepairs` | `?Items<ReviewCandidateRepair>` · *revision 15+* |

### GitInspection

| Field | Type |
| --- | --- |
| `repositoryId` | `Id` |
| `worktreeId` | `?Id` |
| `head` | `GitOid` |
| `branch` | `?Text` |
| `dirty` | `bool` |
| `state` | `OperationState` |
| `evidence` | `Items<ArtifactRef>` |

### GitLink

| Field | Type |
| --- | --- |
| `repositoryId` | `Id` |
| `workId` | `Id` |
| `worktreeId` | `?Id` |
| `branch` | `?Text` |
| `pullRequestUrl` | `?Url` |
| `head` | `GitOid` |

### AttributedGitLink

| Field | Type |
| --- | --- |
| `repositoryId` | `Id` |
| `workId` | `Id` |
| `worktreeId` | `?Id` |
| `branch` | `?Text` |
| `pullRequestUrl` | `?Url` |
| `head` | `GitOid` |
| `actorId` | `?ActorId` · *revision 2+* |
| `occurredAtMs` | `?Counter` · *revision 2+* |
| `worktreePath` | `?Text` · *revision 3+* |
| `worktreeRemoved` | `?bool` · *revision 3+* |
| `agentSessionId` | `?Id` · *revision 3+* |
| `repositoryUrl` | `?Url` · *revision 3+* |

### ReleaseRecord

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |
| `rootId` | `RootId` |
| `state` | `OperationState` |
| `version` | `Label` |
| `artifactIds` | `Items<Id>` |
| `releaseUrl` | `?Url` |
| `deploymentState` | `OperationState` |

### GithubAccount

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `login` | `Label` |
| `state` | `ItemState` |
| `permissionRevision` | `Revision` |

### GithubIssueLink

| Field | Type |
| --- | --- |
| `repositoryId` | `Id` |
| `workId` | `RootId` |
| `remoteRepositoryId` | `Text` |
| `remoteIssueId` | `Text` |
| `remoteIssueNumber` | `PositiveCounter` |
| `url` | `Url` |
| `sourceRevision` | `Text` |

### GithubIssueLinkResult

Before revision 3: exact legacy `GitLink`. Revision 3 and later: `GithubIssueLink`. Successful selection outcomes project to the legacy claim; an outcome without a claim cannot be represented by a fabricated legacy record.

### GithubPollEndpoint

| Field | Type |
| --- | --- |
| `endpoint` | `Label` |
| `state` | `Label` |
| `nextPollAtMs` | `Counter` |
| `lastPolledAtMs` | `?Counter` |
| `failure` | `?Text` |

### GithubIssueIntakeView

| Field | Type |
| --- | --- |
| `remoteIssueNumber` | `PositiveCounter` |
| `sourceRevision` | `Text` |
| `state` | `Label` |
| `url` | `Url` |
| `workId` | `?RootId` |
| `commentState` | `?OperationState` |
| `closeState` | `?OperationState` |

### GithubIssueIntakePage

| Field | Type |
| --- | --- |
| `items` | `Rows<GithubIssueIntakeView>` |
| `nextCursor` | `?Cursor` |
| `hasMore` | `bool` |

### GithubPollStatusView

| Field | Type |
| --- | --- |
| `repositoryId` | `Id` |
| `endpoints` | `Items<GithubPollEndpoint>` |
| `intake` | `GithubIssueIntakePage` |
| `intervalSeconds` | `PositiveCounter` |
| `nextAdmissionAtMs` | `Counter` |
| `lastAdmittedAtMs` | `?Counter` |

### GithubPollStatusResult

Before revision 3: exact legacy `Page<GithubObservation>`. Revision 3 and later: `GithubPollStatusView`. Successful selection outcomes project to the legacy claim; an outcome without a claim cannot be represented by a fabricated legacy record.

### GithubObservation

| Field | Type |
| --- | --- |
| `repositoryId` | `Id` |
| `subjectId` | `Id` |
| `kind` | `Label` |
| `state` | `Label` |
| `revision` | `Text` |
| `url` | `?Url` |
| `artifact` | `?ArtifactRef` |

### ResourceRecord

| Field | Type |
| --- | --- |
| `id` | `ResourceId` |
| `canonicalKey` | `Text` |
| `revision` | `Revision` |
| `capacity` | `Limit` |
| `holders` | `Items<Id>` |
| `waiters` | `Items<Id>` |
| `scope` | `?ResourceScope` · *revision 2+* |
| `projectId` | `?ProjectId` · *revision 2+* |
| `physical` | `?bool` · *revision 2+* |
| `labels` | `?Items<Label>` · *revision 2+* |
| `used` | `?Counter` · *revision 2+* |
| `available` | `?bool` · *revision 2+* |

### LeaseRecord

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `resourceId` | `ResourceId` |
| `ownerId` | `ActorId` |
| `fence` | `Counter` |
| `expiresAtMs` | `Counter` |
| `state` | `LeaseState` |
| `units` | `?Limit` · *revision 2+* |
| `purpose` | `?Text` · *revision 2+* |
| `priority` | `?ResourcePriority` · *revision 2+* |
| `queuePosition` | `?Counter` · *revision 2+* |
| `requestedAtMs` | `?Counter` · *revision 2+* |
| `grantedAtMs` | `?Counter` · *revision 2+* |
| `renewedAtMs` | `?Counter` · *revision 2+* |
| `endedAtMs` | `?Counter` · *revision 2+* |
| `endReason` | `?LeaseEnd` · *revision 2+* |
| `ownerUnreachableSinceMs` | `?Counter` · *revision 2+* |
| `projectId` | `?ProjectId` · *revision 2+* |
| `rootId` | `?RootId` · *revision 2+* |
| `assignmentId` | `?AssignmentId` · *revision 2+* |
| `sessionId` | `?Id` · *revision 2+* |

### BrowserSession

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |
| `state` | `ItemState` |
| `targetIds` | `Items<Id>` |
| `processOwnerId` | `Id` |
| `testedRepository` | `?TestedRepositoryRevision` · *revision 3+* |

### BrowserTarget

| Field | Type |
| --- | --- |
| `sessionId` | `Id` |
| `targetId` | `Id` |
| `frameId` | `Id` |
| `documentRevision` | `Revision` |

### BrowserNode

| Field | Type |
| --- | --- |
| `target` | `BrowserTarget` |
| `nodeId` | `Id` |
| `snapshotRevision` | `Revision` |

### BrowserInput

| Kind | Fields |
| --- | --- |
| `Click` | `node`: `BrowserNode`<br>`button`: `MouseButton` |
| `Text` | `node`: `BrowserNode`<br>`text`: `Content` |
| `Key` | `target`: `BrowserTarget`<br>`key`: `Label`<br>`modifiers`: `Items<KeyModifier>` |
| `Scroll` | `target`: `BrowserTarget`<br>`x`: `i32`<br>`y`: `i32` |

### MouseButton

`Primary`, `Secondary`, `Middle`.

### KeyModifier

`Shift`, `Control`, `Alt`, `Meta`.

### BrowserSnapshot

| Field | Type |
| --- | --- |
| `target` | `BrowserTarget` |
| `url` | `Text` |
| `title` | `Label` |
| `accessibility` | `ArtifactRef` |
| `screenshot` | `?ArtifactRef` |

### BrowserObservation

| Field | Type |
| --- | --- |
| `sessionId` | `Id` |
| `sequence` | `Counter` |
| `evidence` | `ArtifactRef` |
| `truncated` | `bool` |
| `testedRepository` | `?TestedRepositoryRevision` · *revision 3+* |

### DesktopRecord

| Field | Type |
| --- | --- |
| `desktopId` | `Id` |
| `revision` | `Revision` |
| `state` | `ItemState` |
| `permissionState` | `Label` |
| `leaseId` | `?Id` |
| `consentId` | `?Id` |
| `accessibility` | `?DesktopAccessibilitySnapshot` · *revision 3+* |

### DesktopCapture

| Field | Type |
| --- | --- |
| `desktop` | `DesktopRecord` |
| `image` | `ArtifactRef` |
| `capturedAtMs` | `Counter` |

### DesktopInput

| Kind | Fields |
| --- | --- |
| `Click` | `x`: `i32`<br>`y`: `i32`<br>`button`: `MouseButton` |
| `Text` | `text`: `Content` |
| `Key` | `key`: `Label`<br>`modifiers`: `Items<KeyModifier>` |
| `Scroll` | `x`: `i32`<br>`y`: `i32` |
| `Target` | `targetId`: `Label`<br>`snapshotRevision`: `Label`<br>`action`: `DesktopTargetAction` |

### EnvironmentEntry

| Field | Type |
| --- | --- |
| `name` | `Label` |
| `value` | `?Text` |
| `credentialRef` | `?Id` |

### ProcessSpec

| Field | Type |
| --- | --- |
| `executableRef` | `Id` |
| `args` | `Items<Text>` |
| `workingDirectory` | `RegisteredPath` |
| `environment` | `Items<EnvironmentEntry>` |
| `profile` | `ToolProfile` |
| `timeoutMs` | `Counter` |
| `outputLimitBytes` | `Counter` |

### ProcessRecord

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |
| `state` | `OperationState` |
| `ownerId` | `Id` |
| `exitCode` | `?i32` |
| `output` | `?ArtifactRef` |
| `truncated` | `bool` |

### WebResult

| Field | Type |
| --- | --- |
| `title` | `Label` |
| `url` | `Url` |
| `snippet` | `Content` |
| `observedAtMs` | `Counter` |
| `trust` | `?TrustLevel` · *revision 2+* |
| `providerId` | `?Id` · *revision 2+* |

### WebRedirect

| Field | Type |
| --- | --- |
| `url` | `Url` |
| `status` | `i32` |

### WebDocument

| Field | Type |
| --- | --- |
| `url` | `Url` |
| `finalUrl` | `Url` |
| `content` | `ArtifactRef` |
| `mediaType` | `Label` |
| `observedAtMs` | `Counter` |
| `truncated` | `bool` |
| `trust` | `?TrustLevel` · *revision 2+* |
| `status` | `?i32` · *revision 2+* |
| `redirects` | `?Items<WebRedirect>` · *revision 2+* |
| `sourceSha256` | `?Digest` · *revision 2+* |
| `sourceByteLength` | `?Counter` · *revision 2+* |

### ContainerCapability

| Field | Type |
| --- | --- |
| `engineId` | `Id` |
| `state` | `ItemState` |
| `capabilities` | `Items<Label>` |
| `diagnostics` | `Items<Diagnostic>` |

### ContainerSpec

| Field | Type |
| --- | --- |
| `engineId` | `Id` |
| `projectId` | `ProjectId` |
| `image` | `Text` |
| `command` | `Items<Text>` |
| `mounts` | `Items<ContainerMount>` |
| `ports` | `Items<PortMapping>` |
| `environment` | `Items<EnvironmentEntry>` |
| `resourceIds` | `Items<ResourceId>` |

### ContainerMount

| Field | Type |
| --- | --- |
| `source` | `RegisteredPath` |
| `destination` | `Text` |
| `readOnly` | `bool` |

### PortMapping

| Field | Type |
| --- | --- |
| `containerPort` | `Port` |
| `hostPort` | `Port` |
| `protocol` | `PortProtocol` |
| `exposeBeyondLoopback` | `?bool` · *revision 8+* |

### PortProtocol

`Tcp`, `Udp`.

### ContainerRecord

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |
| `engineId` | `Id` |
| `owned` | `bool` |
| `state` | `ItemState` |
| `image` | `Text` |
| `processOwnerId` | `?Id` |

### Schedule

| Kind | Fields |
| --- | --- |
| `Manual` | No caller fields |
| `Interval` | `seconds`: `PositiveCounter` |
| `Calendar` | `expression`: `Text`<br>`timezone`: `Label` |

### JobDefinition

| Kind | Fields |
| --- | --- |
| `Native` | `capabilityId`: `Id`<br>`arguments`: `SchemaValue` |
| `Inference` | `prompt`: `ArtifactRef`<br>`route`: `RouteIntent`<br>`effort`: `EffortName`<br>`projectId`: `?ProjectId`<br>`featureId`: `?RootId` |

### JobRecord

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |
| `title` | `Label` |
| `schedule` | `Schedule` |
| `definition` | `JobDefinition` |
| `enabled` | `bool` |
| `interruptedRunId` | `?Id` |
| `lastRunId` | `?Id` |
| `scope` | `?DataScope` · *revision 2+* |
| `nextRunAtMs` | `?Counter` · *revision 2+* |
| `lastRunStartedAtMs` | `?Counter` · *revision 2+* |
| `lastRunFinishedAtMs` | `?Counter` · *revision 2+* |
| `lastRunStatus` | `?JobRunStatus` · *revision 2+* |
| `lastError` | `?Text` · *revision 2+* |
| `activeRunId` | `?Id` · *revision 2+* |
| `hold` | `?JobHold` · *revision 2+* |
| `authorized` | `?bool` · *revision 2+* |
| `createdAtMs` | `?Counter` · *revision 2+* |
| `updatedAtMs` | `?Counter` · *revision 2+* |
| `deletedAtMs` | `?Counter` · *revision 2+* |

### JobRun

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `jobId` | `Id` |
| `revision` | `Revision` |
| `occurrenceKey` | `Text` |
| `state` | `OperationState` |
| `operationId` | `?OperationId` |
| `usage` | `UsageReport` |
| `status` | `?JobRunStatus` · *revision 2+* |
| `trigger` | `?JobTrigger` · *revision 2+* |
| `occurrenceAtMs` | `?Counter` · *revision 2+* |
| `startedAtMs` | `?Counter` · *revision 2+* |
| `finishedAtMs` | `?Counter` · *revision 2+* |
| `reason` | `?Text` · *revision 2+* |
| `hold` | `?Label` · *revision 2+* |
| `cancelRequested` | `?bool` · *revision 2+* |
| `resumptions` | `?Counter` · *revision 2+* |
| `sessionId` | `?Id` · *revision 2+* |
| `linkedRootIds` | `?Items<RootId>` · *revision 2+* |
| `skippedForRunId` | `?Id` · *revision 2+* |

### SchemaValue

| Field | Type |
| --- | --- |
| `schema` | `SchemaRef` |
| `value` | `DynamicJson` |

### SettingEntry

| Field | Type |
| --- | --- |
| `key` | `Label` |
| `value` | `SchemaValue` |
| `sourceScope` | `DataScope` |
| `revision` | `Revision` |
| `sourceRepositoryId` | `?Id` · *revision 8+* |

### ValidationIssue

| Field | Type |
| --- | --- |
| `path` | `Text` |
| `code` | `Label` |
| `message` | `Content` |

### ValidationReport

| Field | Type |
| --- | --- |
| `valid` | `bool` |
| `issues` | `Rows<ValidationIssue>` |

### RouteIntent

| Kind | Fields |
| --- | --- |
| `Tier` | `tier`: `TierName` |
| `Model` | `modelId`: `Id` |
| `OpenRouterAuto` | No caller fields |
| `DevWorksAuto` | No caller fields |
| `OpenRouterAutoBeta` | No caller fields |

### RouteModel

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `displayName` | `Label` |
| `endpointProfile` | `EndpointKind` |
| `upstreamModelId` | `Text` |
| `enabled` | `bool` |
| `tierMemberships` | `Items<TierName>` |
| `efforts` | `Items<EffortName>` |
| `imageInput` | `bool` |
| `tools` | `bool` |
| `revision` | `Revision` |
| `contextTokens` | `?PositiveCounter` · *revision 2+* |
| `connectionId` | `?Id` · *revision 2+* |

### ConnectionRecord

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |
| `name` | `Label` |
| `profile` | `EndpointKind` |
| `state` | `ItemState` |
| `credentialRef` | `?Id` |
| `subscriptionRiskAccepted` | `bool` |
| `riskNoticeSha256` | `?Digest` |
| `endpoint` | `?Url` · *revision 2+* |
| `lifecycle` | `?ConnectionLifecycle` · *revision 2+* |
| `stateReason` | `?Text` · *revision 2+* |
| `credentialRevision` | `?Counter` · *revision 2+* |
| `healthy` | `?bool` · *revision 2+* |
| `checkedAtMs` | `?Counter` · *revision 2+* |
| `discoveredAtMs` | `?Counter` · *revision 2+* |
| `discoveredModelCount` | `?Counter` · *revision 2+* |
| `discoveredModelIds` | `?Items<Text>` · *revision 2+* |
| `accessExpiresAtMs` | `?Counter` · *revision 2+* |
| `signIn` | `?SignInChallenge` · *revision 2+* |
| `enabled` | `?bool` · *revision 2+* |
| `openRouter` | `?OpenRouterConstraints` · *revision 2+* |
| `localFree` | `?bool` · *revision 3+* |

### RouteChoice

| Field | Type |
| --- | --- |
| `modelId` | `Id` |
| `connectionId` | `Id` |
| `intent` | `RouteIntent` |
| `requestedEffort` | `EffortName` |
| `effectiveEffort` | `EffortName` |
| `pinId` | `Id` |
| `pinRevision` | `Revision` |
| `replacedPinId` | `?Id` |
| `resolvedUpstreamModelId` | `?Text` · *revision 3+* |
| `resolvedEndpointProfile` | `?EndpointKind` · *revision 3+* |
| `resolvedIdentityOrigin` | `?Label` · *revision 3+* |

### RouteAvailability

| Field | Type |
| --- | --- |
| `intent` | `RouteIntent` |
| `available` | `bool` |
| `eligibleModelIds` | `Items<Id>` |
| `blockedReasonCodes` | `Items<Label>` |
| `retryAtMs` | `?Counter` |
| `pin` | `?RouteChoice` · *revision 2+* |
| `pinEligible` | `?bool` · *revision 2+* |
| `pinReason` | `?Label` · *revision 2+* |

### UsageItem

| Field | Type |
| --- | --- |
| `requestId` | `Id` |
| `purpose` | `Label` |
| `modelId` | `Id` |
| `inputTokens` | `Counter` |
| `outputTokens` | `Counter` |
| `cacheReadTokens` | `Counter` |
| `cacheWriteTokens` | `Counter` |
| `amountUsd` | `?Money` |
| `priceKind` | `UsagePriceKind` |
| `priceOrigin` | `PriceOrigin` |
| `priceRevision` | `?Revision` |
| `incomplete` | `bool` |

### ToolInvocationOutcome

`Completed`, `Failed`, `ApprovalRequired`, `DependencyBlocked`, `CancelledBeforeDispatch`, `OutcomeUnknown`.

### ToolInvocation

| Field | Type |
| --- | --- |
| `sequence` | `Revision` |
| `callId` | `Id` |
| `sessionId` | `Id` |
| `toolName` | `Label` |
| `outcome` | `ToolInvocationOutcome` |
| `durationMs` | `?Counter` |
| `errorCode` | `?Label` |
| `operationId` | `?OperationId` |
| `actorId` | `ActorId` |
| `occurredAtMs` | `Counter` |

### UsagePage

| Field | Type |
| --- | --- |
| `items` | `Rows<UsageItem>` |
| `nextCursor` | `?Cursor` |
| `hasMore` | `bool` |
| `checkpoint` | `?Cursor` · *revision 2+* |
| `itemSequences` | `?Rows<Revision>` · *revision 2+* |
| `toolInvocations` | `?Rows<ToolInvocation>` · *revision 2+* |

### UsageReport

| Field | Type |
| --- | --- |
| `items` | `Rows<UsageItem>` |
| `totalTrackedUsd` | `Money` |
| `untrackedRequests` | `Counter` |
| `incompleteRequests` | `Counter` |
| `nextCursor` | `?Cursor` |

### PriceRecord

| Field | Type |
| --- | --- |
| `modelId` | `Id` |
| `revision` | `Revision` |
| `inputUsdPerMillion` | `Money` |
| `outputUsdPerMillion` | `Money` |
| `cacheReadUsdPerMillion` | `?Money` |
| `cacheWriteUsdPerMillion` | `?Money` |
| `origin` | `PriceOrigin` |
| `observedAtMs` | `Counter` |
| `sourceUrl` | `?Url` |

### DecisionPolicy

| Field | Type |
| --- | --- |
| `poolMember` | `bool` |
| `maxInputBytes` | `PositiveCounter` |
| `maxQuestionCount` | `PositiveCounter` |
| `maxBatchBytes` | `PositiveCounter` |

### DecisionModel

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |
| `displayName` | `Label` |
| `connectionId` | `Id` |
| `upstreamModelId` | `Text` |
| `questionTypes` | `Items<DecisionQuestionType>` |
| `acceptsImages` | `bool` |
| `acceptsVideos` | `bool` |
| `enabled` | `bool` |
| `extensionQuestionSchemas` | `Items<SchemaRef>` |
| `resultSchema` | `SchemaRef` |
| `decisionPolicy` | `?DecisionPolicy` · *revision 4+* |

### DecisionCatalogModel

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |
| `displayName` | `Label` |
| `connectionId` | `Id` |
| `upstreamModelId` | `Text` |
| `questionTypes` | `Items<DecisionQuestionType>` |
| `acceptsImages` | `bool` |
| `acceptsVideos` | `bool` |
| `enabled` | `bool` |
| `extensionQuestionSchemas` | `Items<SchemaRef>` |
| `resultSchema` | `SchemaRef` |
| `decisionPolicy` | `?DecisionPolicy` · *revision 4+* |
| `available` | `?bool` · *revision 4+* |
| `availabilityReason` | `?Label` · *revision 4+* |
| `retryAtMs` | `?Counter` · *revision 4+* |

### DecisionCriterion

| Field | Type |
| --- | --- |
| `name` | `Label` |
| `description` | `?Content` |

### DecisionQuestion

| Kind | Fields |
| --- | --- |
| `Choice` | `instructions`: `Content`<br>`criteria`: `NonEmpty<DecisionCriterion>`<br>`instructionParts`: `?DynamicJson` |
| `Noul` | `instructions`: `Content`<br>`instructionParts`: `?DynamicJson` |
| `Score` | `instructions`: `Content`<br>`criteria`: `NonEmpty<Label>`<br>`instructionParts`: `?DynamicJson` |
| `Box` | `instructions`: `Content`<br>`instructionParts`: `?DynamicJson` |
| `Extension` | `schema`: `SchemaRef`<br>`payload`: `DynamicJson` |

### NamedQuestion

| Field | Type |
| --- | --- |
| `name` | `Label` |
| `question` | `DecisionQuestion` |

### MediaRef

| Kind | Fields |
| --- | --- |
| `Artifact` | `artifact`: `ArtifactRef` |
| `Remote` | `url`: `Url`<br>`mediaType`: `Label` |

### DecisionResult

| Field | Type |
| --- | --- |
| `modelId` | `Id` |
| `requestId` | `Id` |
| `output` | `SchemaValue` |
| `rawResponse` | `ArtifactRef` |
| `usage` | `UsageReport` |

### McpServer

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |
| `name` | `Label` |
| `state` | `ItemState` |
| `transport` | `Label` |
| `selectedToolIds` | `Items<Id>` |
| `catalogRevision` | `Revision` |
| `lastFailure` | `?Text` · *revision 8+* |
| `configuration` | `?McpTransport` · *revision 8+* |
| `disabled` | `?bool` · *revision 8+* |
| `missingRuntime` | `?Text` · *revision 8+* |

### McpTransport

| Kind | Fields |
| --- | --- |
| `Stdio` | `process`: `ProcessSpec` |
| `Http` | `endpoint`: `Url`<br>`credentialRef`: `?Id` |

### McpCapability

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `serverId` | `Id` |
| `kind` | `Label` |
| `name` | `Label` |
| `description` | `Content` |
| `inputSchema` | `?SchemaRef` |
| `outputSchema` | `?SchemaRef` |
| `readOnly` | `bool` |
| `revision` | `Revision` |
| `uri` | `?Text` · *revision 8+* |
| `title` | `?Label` · *revision 8+* |
| `destructive` | `?bool` · *revision 8+* |
| `readOnlyOverride` | `?bool` · *revision 8+* |

### McpResource

| Field | Type |
| --- | --- |
| `serverId` | `Id` |
| `uri` | `Text` |
| `content` | `ArtifactRef` |
| `catalogRevision` | `Revision` |

### McpPrompt

| Field | Type |
| --- | --- |
| `serverId` | `Id` |
| `name` | `Label` |
| `messages` | `ArtifactRef` |
| `catalogRevision` | `Revision` |

### PackageRecord

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `version` | `Label` |
| `digest` | `Digest` |
| `revision` | `Revision` |
| `publisherId` | `?Id` |
| `enabled` | `bool` |
| `trustState` | `Label` |
| `contributionIds` | `Items<Id>` |
| `registryRevision` | `?Revision` · *revision 2+* |
| `availability` | `?PackageAvailability` · *revision 2+* |
| `availabilityReason` | `?Text` · *revision 2+* |
| `packageKind` | `?Label` · *revision 2+* |
| `languages` | `?Items<Label>` · *revision 2+* |
| `targets` | `?Items<Label>` · *revision 2+* |
| `hostTargetSupported` | `?bool` · *revision 2+* |
| `prerequisites` | `?Items<PackagePrerequisite>` · *revision 2+* |
| `requestedAccess` | `?Items<Label>` · *revision 2+* |
| `effectiveAccess` | `?Items<Label>` · *revision 2+* |
| `configurationRevision` | `?Revision` · *revision 2+* |
| `configurationSchema` | `?SchemaRef` · *revision 2+* |
| `stateGeneration` | `?Counter` · *revision 2+* |
| `pendingVersion` | `?Label` · *revision 2+* |
| `pendingDigest` | `?Digest` · *revision 2+* |
| `pendingWaits` | `?Items<PackageWaitReason>` · *revision 2+* |
| `pendingProposalId` | `?Id` · *revision 2+* |
| `predecessorVersion` | `?Label` · *revision 2+* |
| `predecessorDigest` | `?Digest` · *revision 2+* |
| `publisherTrusted` | `?bool` · *revision 2+* |
| `signerKey` | `?Label` · *revision 2+* |
| `failureCode` | `?Label` · *revision 2+* |
| `contributions` | `?Rows<Label>` · *revision 2+* |
| `pendingBundle` | `?ArtifactRef` · *revision 2+* |
| `available` | `?Items<PackageOffer>` · *revision 2+* |
| `installed` | `?bool` · *revision 2+* |
| `disabledProjects` | `?Items<Id>` · *revision 3+* |
| `configuration` | `?SchemaValue` · *revision 3+* |

### HelpTopic

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `version` | `Label` |
| `title` | `Label` |
| `content` | `ArtifactRef` |
| `relatedCapabilityIds` | `Items<Id>` |

### DiagnosticMetric

| Field | Type |
| --- | --- |
| `name` | `Label` |
| `availability` | `MetricAvailability` |
| `value` | `?Counter` |
| `unit` | `?Label` |
| `reason` | `?Text` |

### RecoveryAction

| Field | Type |
| --- | --- |
| `operation` | `Label` |
| `label` | `Text` |
| `targetKind` | `?Label` |
| `targetId` | `?Id` |

### Diagnostic

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `severity` | `Severity` |
| `component` | `Label` |
| `code` | `Label` |
| `message` | `Content` |
| `correlationId` | `?CorrelationId` |
| `evidence` | `?ArtifactRef` |

### DiagnosticEntry

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `severity` | `Severity` |
| `component` | `Label` |
| `code` | `Label` |
| `message` | `Content` |
| `correlationId` | `?CorrelationId` |
| `evidence` | `?ArtifactRef` |
| `sequence` | `?Counter` · *revision 2+* |
| `recordedAtMs` | `?Counter` · *revision 2+* |
| `actorId` | `?ActorId` · *revision 2+* |
| `origin` | `?DiagnosticOrigin` · *revision 2+* |
| `projectId` | `?ProjectId` · *revision 2+* |
| `operation` | `?Label` · *revision 2+* |
| `operationId` | `?OperationId` · *revision 2+* |
| `targetKind` | `?Label` · *revision 2+* |
| `targetId` | `?Id` · *revision 2+* |
| `stage` | `?Label` · *revision 2+* |
| `sourceRevision` | `?Label` · *revision 2+* |
| `attempt` | `?Counter` · *revision 2+* |
| `startedAtMs` | `?Counter` · *revision 2+* |
| `finishedAtMs` | `?Counter` · *revision 2+* |
| `progressCompleted` | `?Counter` · *revision 2+* |
| `progressTotal` | `?Counter` · *revision 2+* |
| `outcome` | `?DiagnosticOutcome` · *revision 2+* |
| `errorClass` | `?DiagnosticErrorClass` · *revision 2+* |
| `health` | `?HealthState` · *revision 2+* |
| `output` | `?Content` · *revision 2+* |
| `outputOmittedBytes` | `?Counter` · *revision 2+* |
| `redactions` | `?Counter` · *revision 2+* |
| `metrics` | `?Items<DiagnosticMetric>` · *revision 2+* |
| `recovery` | `?Items<RecoveryAction>` · *revision 2+* |

### DiagnosticPage

| Field | Type |
| --- | --- |
| `items` | `Rows<DiagnosticEntry>` |
| `nextCursor` | `?Cursor` |
| `hasMore` | `bool` |
| `latestSequence` | `?Counter` · *revision 2+* |

### BackupRecord

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |
| `manifest` | `ArtifactRef` |
| `schemaVersion` | `Revision` |
| `createdAtMs` | `Counter` |
| `state` | `OperationState` |

### UpdateRecord

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |
| `version` | `Label` |
| `channel` | `UpdateChannel` |
| `digest` | `Digest` |
| `signatureVerified` | `bool` |
| `state` | `OperationState` |
| `migrationRequired` | `bool` |

### QueueDelivery

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `eventId` | `EventId` |
| `consumerId` | `Id` |
| `revision` | `Revision` |
| `state` | `OperationState` |
| `attempt` | `Counter` |
| `fence` | `Counter` |
| `leaseUntilMs` | `?Counter` |
| `error` | `?Label` |

### ImportRun

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |
| `sourceSnapshot` | `Digest` |
| `state` | `OperationState` |
| `importedIds` | `Items<Id>` |
| `report` | `ArtifactRef` |
| `previewDigest` | `?Digest` · *revision 34+* |
| `sourceNamespace` | `?Id` · *revision 34+* |
| `mode` | `?ImportIntentMode` · *revision 34+* |
| `updatedSinceMs` | `?Counter` · *revision 34+* |
| `processed` | `?Counter` · *revision 34+* |
| `total` | `?Counter` · *revision 34+* |

### ImportIntentMode

`Full`, `Delta`.

### ImportSettingsView

| Field | Type |
| --- | --- |
| `id` | `?Id` |
| `revision` | `?Revision` |
| `sourceNamespace` | `Id` |
| `approved` | `bool` |
| `config` | `ImportConfig` |

### ImportedWorkEvidence

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `sourceNamespace` | `Id` |
| `sourceId` | `Id` |
| `kind` | `Label` |
| `sourceCreatedAtMs` | `Counter` |
| `evidence` | `DynamicJson` |
| `currentReference` | `?ImportedCodeReference` |

### ImportedWorkEvidencePage

| Field | Type |
| --- | --- |
| `items` | `Rows<ImportedWorkEvidence>` |
| `nextCursor` | `?Cursor` |
| `hasMore` | `bool` |

### ImportedCodeReference

| Field | Type |
| --- | --- |
| `repositoryId` | `Id` |
| `viewId` | `Id` |
| `commit` | `Label` |
| `path` | `RelativePath` |

### ImportConfig

| Field | Type |
| --- | --- |
| `source` | `RegisteredPath` |
| `projectIds` | `Items<ProjectId>` |
| `workIds` | `Items<Id>` |
| `includeHistory` | `bool` |
| `includeGitLinks` | `bool` |
| `allProjects` | `?bool` · *revision 34+* |
| `allowScheduledDelta` | `?bool` · *revision 34+* |

### PrunePreview

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |
| `kind` | `PruneKind` |
| `candidateIds` | `Rows<RevisionedRef>` |
| `heldIds` | `Rows<Id>` |
| `expiresAtMs` | `Counter` |

### PrunePhase

`Previewed`, `Queued`, `Applied`, `Cancelled`, `Refused`.

### PruneHold

`AuthoredHistory`, `PublishedEvidence`, `LiveOperation`, `CurrentWitness`, `UnresolvedFailure`, `OpenConversation`, `PendingDelivery`, `HandoverWindow`, `ReplayHead`, `Referenced`, `UnclassifiedReference`.

### PruneHeldRecord

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `reason` | `PruneHold` |

### PruneOutcome

| Field | Type |
| --- | --- |
| `recordsRemoved` | `Counter` |
| `ownedRowsRemoved` | `Counter` |
| `settledAtMs` | `Counter` |
| `reason` | `?Label` |

### PruneInspection

| Field | Type |
| --- | --- |
| `preview` | `PrunePreview` |
| `requestedCutoffMs` | `Counter` |
| `effectiveCutoffMs` | `Counter` |
| `capturedAtMs` | `Counter` |
| `maxItems` | `Limit` |
| `held` | `Rows<PruneHeldRecord>` |
| `moreCandidates` | `bool` |
| `moreHeld` | `bool` |
| `phase` | `PrunePhase` |
| `operationId` | `?OperationId` |
| `outcome` | `?PruneOutcome` |

### TaskPlanEntry

| Field | Type |
| --- | --- |
| `clientKey` | `Id` |
| `existingTaskId` | `?Id` |
| `expectedRevision` | `?Revision` |
| `title` | `Label` |
| `description` | `Content` |
| `repositoryIds` | `Items<Id>` |
| `dependencyKeys` | `Items<Id>` |
| `acceptance` | `Items<AcceptanceCriterion>` |
| `priority` | `?i32` |
| `taskType` | `?WorkItemType` · *revision 3+* |
| `clearTaskType` | `?bool` · *revision 3+* |
| `labels` | `?Items<Label>` · *revision 3+* |

### RouterConfigAction

| Kind | Fields |
| --- | --- |
| `Connection` | `connectionId`: `?Id`<br>`expectedRevision`: `?Revision`<br>`name`: `Label`<br>`profile`: `EndpointKind`<br>`endpoint`: `Url`<br>`credentialRef`: `?Id`<br>`enabled`: `?bool`<br>`openRouter`: `?OpenRouterConstraints`<br>`localFree`: `?bool` |
| `Model` | `model`: `RouteModel`<br>`expectedRevision`: `?Revision` |
| `Tier` | `tier`: `TierName`<br>`expectedRevision`: `Revision`<br>`memberIds`: `Items<Id>` |
| `DecisionModel` | `model`: `DecisionModel`<br>`expectedRevision`: `?Revision` |
| `SignIn` | `connectionId`: `Id`<br>`action`: `AccountAction`<br>`flowId`: `?Id` |
| `RemoveConnection` | `connectionId`: `Id`<br>`expectedRevision`: `Revision` |
| `SubscriptionRisk` | `connectionId`: `Id`<br>`expectedRevision`: `Revision`<br>`noticeSha256`: `Digest`<br>`accepted`: `bool` |
| `CreateEmbeddingSpace` | `name`: `Label`<br>`connectionId`: `Id`<br>`expectedConnectionRevision`: `Revision`<br>`upstreamModelId`: `Text`<br>`dimensions`: `PositiveCounter`<br>`dimensionMode`: `EmbeddingDimensionMode`<br>`metric`: `EmbeddingMetric` |
| `QualifyEmbeddingSpace` | `expectedRevision`: `Revision`<br>`candidateId`: `Id` |
| `SelectEmbeddingSpace` | `expectedRevision`: `Revision`<br>`expectedSelectionRevision`: `Revision`<br>`candidateId`: `Id` |
| `ClearEmbeddingSpace` | `expectedSelectionRevision`: `Revision` |

### HoldGate

`Archived`, `Pause`, `Hold`, `Prerequisite`, `Question`, `Plan`, `Readiness`, `Assignment`.

### HoldCondition

| Field | Type |
| --- | --- |
| `holdId` | `HoldId` |
| `gate` | `HoldGate` |
| `cause` | `Cause` |
| `rateLimited` | `bool` |
| `reason` | `Content` |

### RedirectStage

`Received`, `Acknowledged`, `Incorporated`.

### RedirectRecord

| Field | Type |
| --- | --- |
| `instructionId` | `Id` |
| `stage` | `RedirectStage` |
| `message` | `Content` |
| `receivedAtMs` | `Counter` |
| `acknowledgedAtMs` | `?Counter` |
| `incorporatedAtMs` | `?Counter` |
| `outcome` | `?Content` |

### RootSnapshot

| Field | Type |
| --- | --- |
| `root` | `RootControl` |
| `activation` | `?Activation` |
| `blockers` | `Blockers` |
| `conditions` | `?Items<HoldCondition>` · *revision 20+* |
| `redirects` | `?Items<RedirectRecord>` · *revision 20+* |

### EligibilitySnapshot

| Field | Type |
| --- | --- |
| `target` | `EligibilityTarget` |
| `purpose` | `Purpose` |
| `eligible` | `bool` |
| `blockers` | `Blockers` |
| `conditions` | `?Items<HoldCondition>` · *revision 20+* |

### ReceiptObservation

| Field | Type |
| --- | --- |
| `requestKey` | `RequestKey` |
| `commandId` | `?CommandId` |
| `committedSequence` | `?Revision` |
| `operationId` | `?OperationId` |
| `replyArtifact` | `?ArtifactRef` |
| `replySchema` | `?SchemaRef` |
| `state` | `ReceiptLookupState` |
| `purged` | `?PurgedReceiptOutcome` · *revision 6+* |

### ReceiptLookupState

`NotFound`, `Recorded`, `StatusUnknown`.

### SettingAssignment

| Field | Type |
| --- | --- |
| `key` | `Label` |
| `value` | `SchemaValue` |

### PriceInput

| Field | Type |
| --- | --- |
| `inputUsdPerMillion` | `Money` |
| `outputUsdPerMillion` | `Money` |
| `cacheReadUsdPerMillion` | `?Money` |
| `cacheWriteUsdPerMillion` | `?Money` |

### MessageDirection

`Inbound`, `Outbound`, `Both`.

### JobInspection

| Field | Type |
| --- | --- |
| `job` | `JobRecord` |
| `run` | `?JobRun` |
| `runs` | `?Rows<JobRun>` · *revision 2+* |
| `runsNextCursor` | `?Cursor` · *revision 2+* |

### RepositoryIndexStatus

| Field | Type |
| --- | --- |
| `repositoryId` | `Id` |
| `currentViewIds` | `Items<Id>` |
| `coverage` | `Coverage` |
| `lastRun` | `?IndexRunRecord` |
| `freshness` | `?IndexFreshness` · *revision 2+* |
| `languages` | `?Items<LanguageCoverage>` · *revision 2+* |
| `semanticPacks` | `?Items<SemanticPackStatus>` · *revision 2+* |
| `overlays` | `?Items<OverlayStatus>` · *revision 2+* |

### ConsumerStatus

| Field | Type |
| --- | --- |
| `consumerId` | `Id` |
| `revision` | `Revision` |
| `cursor` | `Counter` |
| `pendingCount` | `Counter` |
| `leasedCount` | `Counter` |
| `poisonCount` | `Counter` |
| `retryAtMs` | `?Counter` |

### BrowserSessionAction

| Kind | Fields |
| --- | --- |
| `Create` | `scope`: `DataScope`<br>`browserAssetId`: `Id` |
| `Close` | `sessionId`: `Id`<br>`expectedRevision`: `Revision` |

### GithubAccountState

| Field | Type |
| --- | --- |
| `account` | `?GithubAccount` |
| `authFlowId` | `?Id` |
| `state` | `ItemState` |
| `apiHost` | `?Label` · *revision 3+* |
| `authorizationState` | `?Label` · *revision 3+* |
| `permissionRevision` | `?Revision` · *revision 3+* |
| `grantedScopes` | `?Items<Label>` · *revision 3+* |
| `failure` | `?Text` · *revision 3+* |

### EvidenceKind

`Conversation`, `Document`, `Code`, `Observation`, `External`.

### EvidenceLocator

| Field | Type |
| --- | --- |
| `kind` | `EvidenceKind` |
| `sourceRef` | `Text` |
| `artifact` | `?ArtifactRef` |
| `locator` | `?Text` |

### KnowledgeConflict

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `claimIds` | `NonEmpty<Id>` |
| `state` | `Label` |
| `explanation` | `Content` |

### RequirementStatus

`Confirmed`, `Proposed`, `Dropped`.

### CriterionState

`Unmet`, `Met`.

### RequirementItem

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `statement` | `Content` |
| `status` | `RequirementStatus` |
| `dropDecision` | `?ArtifactRef` |
| `coveredByTaskIds` | `Items<Id>` |

### WorkComment

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `content` | `Content` |
| `evidence` | `Items<ArtifactRef>` |

### HandoffRecord

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `summary` | `Content` |
| `nextSteps` | `Content` |
| `evidence` | `Items<ArtifactRef>` |

### WorkAttempt

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `assignmentId` | `?AssignmentId` |
| `state` | `OperationState` |
| `gitLinks` | `Items<GitLink>` |
| `checkpoint` | `?ArtifactRef` |

### WorkLink

| Field | Type |
| --- | --- |
| `kind` | `Label` |
| `targetId` | `?Id` |
| `url` | `?Url` |
| `artifact` | `?ArtifactRef` |

### TouchRef

| Field | Type |
| --- | --- |
| `repositoryId` | `Id` |
| `viewId` | `?Id` |
| `nodeId` | `?Id` |
| `path` | `?RelativePath` |

### FeaturePlanDraft

| Field | Type |
| --- | --- |
| `callerRef` | `Id` |
| `existingFeatureId` | `?RootId` |
| `expectedRevision` | `?Revision` |
| `title` | `Label` |
| `description` | `Content` |
| `repositoryIds` | `Items<Id>` |
| `plan` | `PlanDraft` |
| `tasks` | `PlanItems<TaskPlanEntry>` |
| `labels` | `?Items<Label>` · *revision 3+* |
| `budget` | `?FeatureBudgetInput` · *revision 3+* |

### AtomicWorkPlan

| Field | Type |
| --- | --- |
| `callerRef` | `Id` |
| `features` | `PlanFeatures<FeaturePlanDraft>` |
| `dependencyEdges` | `Rows<DependencyEdge>` |

### FeatureCreation

| Kind | Fields |
| --- | --- |
| `Single` | `title`: `Label`<br>`description`: `Content`<br>`repositoryIds`: `Items<Id>`<br>`statusId`: `Id`<br>`priority`: `i32`<br>`plan`: `?PlanDraft`<br>`labels`: `?Items<Label>`<br>`budget`: `?FeatureBudgetInput` |
| `AtomicPlan` | `plan`: `AtomicWorkPlan` |
| `StagedPlan` | `artifact`: `ArtifactRef` |

### BrowserLocation

| Kind | Fields |
| --- | --- |
| `Remote` | `url`: `Url` |
| `Artifact` | `artifact`: `ArtifactRef` |
| `Blank` | No caller fields |

### ContainerImage

| Field | Type |
| --- | --- |
| `engineId` | `Id` |
| `image` | `Text` |
| `digest` | `?Text` |
| `state` | `ItemState` |
| `owned` | `bool` |

### DetailLevel

`Summary`, `Full`.

### ProcessOutput

| Field | Type |
| --- | --- |
| `processId` | `Id` |
| `revision` | `Revision` |
| `state` | `OperationState` |
| `firstByte` | `Counter` |
| `nextByte` | `Counter` |
| `content` | `Content` |
| `encoding` | `OutputEncoding` |
| `truncated` | `bool` |
| `complete` | `bool` |

### OutputEncoding

`Utf8`, `Base64`.

### DreamSettingsRecord

| Field | Type |
| --- | --- |
| `scope` | `DataScope` |
| `revision` | `Revision` |
| `config` | `DreamConfig` |

### NotificationSettingsRecord

| Field | Type |
| --- | --- |
| `revision` | `Revision` |
| `config` | `NotificationConfig` |

### ModelPriceStatus

| Field | Type |
| --- | --- |
| `modelId` | `Id` |
| `priceKind` | `UsagePriceKind` |
| `price` | `?PriceRecord` |
| `stale` | `bool` |
| `nextCheckAtMs` | `?Counter` |

### ArtifactRecord

| Field | Type |
| --- | --- |
| `artifact` | `ArtifactRef` |
| `name` | `Label` |
| `createdAtMs` | `Counter` |
| `scope` | `DataScope` |
| `referenceCount` | `Counter` |
| `tags` | `?ArtifactTags` · *revision 2+* |
| `testedRepository` | `?TestedRepositoryRevision` · *revision 4+* |
| `revision` | `?Revision` · *revision 19+* |
| `referenceRevision` | `?Revision` · *revision 19+* |
| `versionsDigest` | `?Digest` · *revision 19+* |

### ArtifactReadContent

| Kind | Fields |
| --- | --- |
| `Text` | `artifact`: `ArtifactRef`<br>`firstByte`: `Counter`<br>`nextByte`: `Counter`<br>`content`: `Content`<br>`truncated`: `bool`<br>`testedRepository`: `?TestedRepositoryRevision` |
| `Binary` | `artifact`: `ArtifactRef`<br>`streamId`: `Id`<br>`firstByte`: `Counter`<br>`byteLength`: `Counter`<br>`expiresAtMs`: `Counter`<br>`testedRepository`: `?TestedRepositoryRevision` |

### ArtifactPreview

| Field | Type |
| --- | --- |
| `artifact` | `ArtifactRef` |
| `preview` | `ArtifactRef` |
| `page` | `?PositiveCounter` |
| `coverage` | `Coverage` |

### ArtifactExport

| Field | Type |
| --- | --- |
| `artifact` | `ArtifactRef` |
| `streamId` | `Id` |
| `expiresAtMs` | `Counter` |
| `suggestedName` | `Label` |

### FeaturePatch

| Field | Type |
| --- | --- |
| `title` | `?Label` |
| `description` | `?Content` |
| `statusId` | `?Id` |
| `repositoryIds` | `?Items<Id>` |
| `goals` | `?Items<Content>` |
| `addLinks` | `?Items<WorkLink>` |
| `removeLinkIds` | `?Items<Id>` |
| `addComment` | `?WorkComment` |
| `readiness` | `?ReadinessChange` · *revision 2+* |
| `acceptanceEvidence` | `?NonEmpty<AcceptanceCriterion>` · *revision 2+* |
| `labels` | `?Items<Label>` · *revision 3+* |
| `budget` | `?FeatureBudgetInput` · *revision 3+* |

### IssuePatch

| Field | Type |
| --- | --- |
| `title` | `?Label` |
| `description` | `?Content` |
| `statusId` | `?Id` |
| `repositoryIds` | `?Items<Id>` |
| `goals` | `?Items<Content>` |
| `acceptance` | `?Items<AcceptanceCriterion>` |
| `touches` | `?Items<TouchRef>` |
| `addLinks` | `?Items<WorkLink>` |
| `removeLinkIds` | `?Items<Id>` |
| `addComment` | `?WorkComment` |
| `handoff` | `?HandoffRecord` |
| `acceptanceReport` | `?ArtifactRef` |
| `priority` | `?i32` |
| `taskType` | `?WorkItemType` · *revision 3+* |
| `clearTaskType` | `?bool` · *revision 3+* |
| `labels` | `?Items<Label>` · *revision 3+* |

### TaskPatch

| Field | Type |
| --- | --- |
| `title` | `?Label` |
| `description` | `?Content` |
| `statusId` | `?Id` |
| `repositoryIds` | `?Items<Id>` |
| `goals` | `?Items<Content>` |
| `acceptance` | `?Items<AcceptanceCriterion>` |
| `inheritsRequirementIds` | `?Items<Id>` |
| `touches` | `?Items<TouchRef>` |
| `addLinks` | `?Items<WorkLink>` |
| `removeLinkIds` | `?Items<Id>` |
| `addComment` | `?WorkComment` |
| `handoff` | `?HandoffRecord` |
| `acceptanceReport` | `?ArtifactRef` |
| `priority` | `?i32` |
| `taskType` | `?WorkItemType` · *revision 3+* |
| `clearTaskType` | `?bool` · *revision 3+* |
| `labels` | `?Items<Label>` · *revision 3+* |

### McpServerBinding

`Stdio`, `LoopbackHttp`.

### McpInboundSettings

| Field | Type |
| --- | --- |
| `revision` | `Revision` |
| `enabled` | `bool` |
| `bindings` | `Items<McpServerBinding>` |
| `httpPort` | `?Port` |

### McpInboundStatus

| Field | Type |
| --- | --- |
| `settings` | `McpInboundSettings` |
| `state` | `ItemState` |
| `endpoint` | `?Url` |
| `protocolVersions` | `Items<Label>` |
| `publicationRevision` | `Revision` |
| `diagnostic` | `?Text` |

### McpClientAccess

| Field | Type |
| --- | --- |
| `clientId` | `Id` |
| `revision` | `Revision` |
| `name` | `Label` |
| `enabled` | `bool` |
| `credentialGeneration` | `Revision` |
| `projectIds` | `Items<ProjectId>` |
| `repositoryIds` | `Items<Id>` |
| `worktreeIds` | `Items<Id>` |
| `readOperations` | `Items<Label>` |
| `commandOperations` | `Items<Label>` |

### McpClientAccessAction

| Kind | Fields |
| --- | --- |
| `Register` | `name`: `Label` |
| `Replace` | `clientId`: `Id`<br>`expectedRevision`: `Revision`<br>`name`: `Label`<br>`enabled`: `bool`<br>`projectIds`: `Items<ProjectId>`<br>`repositoryIds`: `Items<Id>`<br>`worktreeIds`: `Items<Id>`<br>`readOperations`: `Items<Label>`<br>`commandOperations`: `Items<Label>` |
| `Revoke` | `clientId`: `Id`<br>`expectedRevision`: `Revision` |
| `RotateCredential` | `clientId`: `Id`<br>`expectedRevision`: `Revision` |

### PendingFeaturePlan

| Field | Type |
| --- | --- |
| `revision` | `Revision` |
| `draft` | `PlanDraft` |
| `approval` | `?PlanApproval` |
| `budget` | `?FeatureBudgetInput` · *revision 3+* |
| `planDigest` | `?Digest` · *revision 3+* |

### GithubIssueIntakeState

`Queued`, `Triaging`, `AwaitingDecision`, `Working`, `Resolved`, `Closed`.

### GithubIssueTracking

| Field | Type |
| --- | --- |
| `repositoryId` | `Id` |
| `remoteIssueNumber` | `PositiveCounter` |
| `url` | `Url` |
| `remoteRevision` | `Text` |
| `remoteState` | `Label` |
| `intakeState` | `GithubIssueIntakeState` |
| `nextAdmissionAt` | `?Counter` |
| `resolutionOperationId` | `?Id` |

### ReviewSourceKind

`GitHubAutomation`, `InAppIndependent`, `InAppFallback`.

### ReviewObservationState

`Requested`, `Running`, `Completed`, `Failed`, `Unavailable`, `TimedOut`, `Stale`.

### ReviewSourceEvidence

| Field | Type |
| --- | --- |
| `sourceId` | `Id` |
| `sourceKind` | `ReviewSourceKind` |
| `repositoryId` | `Id` |
| `pullRequestNumber` | `PositiveCounter` |
| `head` | `GitOid` |
| `headDigest` | `Digest` |
| `policyRevision` | `Revision` |
| `cycle` | `Counter` |
| `runId` | `?Id` |
| `state` | `ReviewObservationState` |
| `completedAt` | `?Counter` |
| `findingCount` | `Counter` |
| `zeroFindingsConfirmed` | `bool` |
| `findingsCoverage` | `Coverage` |
| `evidence` | `Items<ArtifactRef>` |

### PackageAvailability

`NotInstalled`, `Disabled`, `MissingDependency`, `Incompatible`, `Ready`, `Failed`.

### PackageWaitReason

`TrustApproval`, `ExactVersionApproval`, `AccessApproval`, `Compatibility`, `Quiescence`.

### PackagePrerequisite

| Field | Type |
| --- | --- |
| `kind` | `Label` |
| `id` | `Label` |
| `requirement` | `Label` |
| `required` | `bool` |
| `satisfied` | `bool` |
| `state` | `?PrerequisiteState` · *revision 2+* |
| `detectedVersion` | `?Label` · *revision 2+* |

### PrerequisiteState

`Missing`, `Incompatible`, `Ready`.

### PackageOffer

| Field | Type |
| --- | --- |
| `version` | `Label` |
| `manifestDigest` | `Digest` |
| `bundleDigest` | `Digest` |
| `bundleBytes` | `Counter` |
| `publisherId` | `Id` |
| `source` | `Label` |
| `hostTargetSupported` | `bool` |
| `newer` | `bool` |

### PackageInvocation

| Field | Type |
| --- | --- |
| `operationId` | `OperationId` |
| `state` | `OperationState` |
| `artifacts` | `Items<ArtifactRef>` |
| `failure` | `?Content` |

### IndexFreshnessState

`Current`, `Stale`, `Indexing`, `NotIndexed`, `Failed`.

### IndexFreshness

| Field | Type |
| --- | --- |
| `state` | `IndexFreshnessState` |
| `indexedCommit` | `?Label` |
| `headCommit` | `?Label` |
| `headRef` | `?Label` |
| `indexedAtMs` | `?Counter` |
| `observedAtMs` | `?Counter` |
| `configurationCurrent` | `bool` |
| `reasons` | `Items<Label>` |

### LanguageCoverageMode

`Structural`, `TextFallback`, `NotSelected`.

### LanguageCoverage

| Field | Type |
| --- | --- |
| `languageId` | `Label` |
| `name` | `Label` |
| `mode` | `LanguageCoverageMode` |
| `grammar` | `?Label` |
| `files` | `Counter` |
| `structuralFiles` | `Counter` |
| `textFiles` | `Counter` |
| `parseErrorFiles` | `Counter` |
| `skippedFiles` | `Counter` |
| `note` | `?Content` |

### SemanticPackState

`NotInstalled`, `Unavailable`, `Enabled`, `Applied`, `Disabled`.

### SemanticPackStatus

| Field | Type |
| --- | --- |
| `packId` | `Id` |
| `state` | `SemanticPackState` |
| `languages` | `Items<Label>` |
| `note` | `?Content` |

### OverlayState

`Queued`, `Indexing`, `Ready`, `Failed`, `Stale`, `Expired`, `Unavailable`.

### OverlayStatus

| Field | Type |
| --- | --- |
| `overlayId` | `Id` |
| `revision` | `Revision` |
| `worktreeId` | `?Id` |
| `state` | `OverlayState` |
| `viewId` | `?Id` |
| `baseCommit` | `?Label` |
| `headCommit` | `?Label` |
| `headRef` | `?Label` |
| `captureDigest` | `?Label` |
| `runId` | `?Id` |
| `reason` | `?Content` |
| `updatedAtMs` | `Counter` |
| `expiresAtMs` | `Counter` |

### IndexRunState

`Queued`, `Running`, `Succeeded`, `Failed`, `Cancelled`.

### IndexRunKind

`Index`, `Reindex`, `Overlay`.

### OpenRouterDataCollection

`allow`, `deny`.

### OpenRouterQuantization

`int4`, `int8`, `fp4`, `mxfp4`, `nvfp4`, `fp6`, `fp8`, `mxfp8`, `fp16`, `bf16`, `fp32`, `unknown`.

### OpenRouterSortBy

`price`, `throughput`, `latency`.

### OpenRouterPartition

`model`, `none`.

### OpenRouterCostTier

`low`, `medium`, `high`, `xhigh`, `max`.

### OpenRouterSort

| Field | Type |
| --- | --- |
| `by` | `OpenRouterSortBy` |
| `partition` | `?OpenRouterPartition` |

### OpenRouterPercentiles

| Field | Type |
| --- | --- |
| `p50` | `?Finite` |
| `p75` | `?Finite` |
| `p90` | `?Finite` |
| `p99` | `?Finite` |

### OpenRouterMaxPrice

| Field | Type |
| --- | --- |
| `prompt` | `?Money` |
| `completion` | `?Money` |
| `request` | `?Money` |
| `image` | `?Money` |

### OpenRouterProviderRouting

| Field | Type |
| --- | --- |
| `order` | `?Items<Label>` |
| `allowFallbacks` | `?bool` |
| `requireParameters` | `?bool` |
| `dataCollection` | `?OpenRouterDataCollection` |
| `zdr` | `?bool` |
| `enforceDistillableText` | `?bool` |
| `only` | `?Items<Label>` |
| `ignore` | `?Items<Label>` |
| `quantizations` | `?Items<OpenRouterQuantization>` |
| `sort` | `?OpenRouterSort` |
| `preferredMinThroughput` | `?OpenRouterPercentiles` |
| `preferredMaxLatency` | `?OpenRouterPercentiles` |
| `maxPrice` | `?OpenRouterMaxPrice` |

### OpenRouterConstraints

| Field | Type |
| --- | --- |
| `allowedModels` | `Items<Text>` |
| `excludedModels` | `Items<Text>` |
| `costTier` | `?OpenRouterCostTier` |
| `provider` | `?OpenRouterProviderRouting` |

### ConnectionLifecycle

`Disconnected`, `Authorizing`, `Connected`, `Refreshing`, `ReauthenticationRequired`, `Unavailable`, `Disabled`.

### SignInMethod

`DeviceCode`, `AuthorizationCode`.

### SignInChallenge

| Field | Type |
| --- | --- |
| `flowId` | `Id` |
| `method` | `SignInMethod` |
| `userCode` | `?Label` |
| `verificationUrl` | `?Url` |
| `authorizeUrl` | `?Url` |
| `expiresAtMs` | `Counter` |

### KnowledgeEntryKind

`Goal`, `Decision`, `Constraint`, `Fact`, `Gotcha`, `Attempt`, `Architecture`, `Lesson`, `Finding`, `Proposal`.

### KnowledgeLifecycle

`Active`, `Superseded`, `Retracted`, `Deleted`.

### KnowledgeOrigin

`User`, `Agent`.

### LessonSource

`Prompt`, `Review`, `RelayedPrompt`, `RelayedReview`, `Agent`, `Subagent`, `BotReview`.

### RuleState

`Candidate`, `Proposed`, `Effective`, `Rejected`, `Retired`.

### RuleEffect

`UserInstruction`, `Recurrence`, `Promoted`.

### LessonAddressKind

`Code`, `Instruction`, `Skill`, `Documentation`, `Test`.

### ChallengeOutcome

`Uphold`, `Retire`.

### ChallengeState

`Open`, `Upheld`, `Retired`.

### PromoteAction

`Effective`, `Propose`, `Reject`, `Address`.

### LessonView

`All`, `RecentlyLearned`, `Recurring`, `Unaddressed`, `Undelivered`.

### Applicability

| Field | Type |
| --- | --- |
| `activities` | `Items<Label>` |
| `paths` | `Items<RelativePath>` |
| `tools` | `Items<Label>` |
| `harness` | `?Label` |
| `repositoryIds` | `Items<Id>` |

### LessonDraft

| Field | Type |
| --- | --- |
| `source` | `LessonSource` |
| `sourceRef` | `?Text` |
| `quotedWords` | `?Content` |
| `applicability` | `Applicability` |
| `sameAs` | `?Id` |

### LessonAddress

| Field | Type |
| --- | --- |
| `kind` | `LessonAddressKind` |
| `name` | `Label` |
| `reference` | `?Text` |

### LessonChallenge

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `state` | `ChallengeState` |
| `reason` | `Content` |
| `evidenceIds` | `Items<Id>` |
| `authorId` | `ActorId` |
| `openedAtMs` | `Counter` |
| `resolvedAtMs` | `?Counter` |
| `resolution` | `?Content` |

### LessonRecord

| Field | Type |
| --- | --- |
| `ruleState` | `RuleState` |
| `effect` | `?RuleEffect` |
| `effectiveAtMs` | `?Counter` |
| `source` | `LessonSource` |
| `sourceRef` | `?Text` |
| `quotedWords` | `?Content` |
| `applicability` | `Applicability` |
| `recurrence` | `Counter` |
| `recurrenceThreshold` | `Counter` |
| `challenges` | `Items<LessonChallenge>` |
| `addressedBy` | `Items<LessonAddress>` |
| `deliveredSessions` | `Counter` |
| `lastDeliveredAtMs` | `?Counter` |
| `reason` | `?Content` |
| `skills` | `?Items<LessonSkillLink>` · *revision 8+* |

### LessonSkillLink

| Field | Type |
| --- | --- |
| `instructionId` | `Id` |
| `name` | `Label` |
| `revision` | `Revision` |

### KnowledgeRelation

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `subjectId` | `Id` |
| `predicate` | `Label` |
| `objectId` | `Id` |
| `evidenceIds` | `Items<Id>` |
| `authorId` | `ActorId` |
| `createdAtMs` | `Counter` |

### KnowledgeRevisionEntry

| Field | Type |
| --- | --- |
| `revision` | `Revision` |
| `change` | `Label` |
| `authorId` | `ActorId` |
| `atMs` | `Counter` |
| `lifecycle` | `KnowledgeLifecycle` |
| `writeId` | `?Id` |
| `value` | `?Content` |

### JobRunStatus

`Queued`, `Running`, `Holding`, `Succeeded`, `Failed`, `Skipped`, `Cancelled`, `OutcomeUnknown`.

### JobTrigger

`Scheduled`, `Manual`.

### JobHold

`ReactivationRequired`, `AuthorizationRequired`, `ProjectClosed`.

### ReadinessDisposition

`ResolvedDecision`, `BoundedInvestigation`, `NeedsUserDecision`.

### FindingState

`Open`, `Resolved`, `RiskAccepted`.

### ConfidenceLevel

`High`, `Medium`, `Low`.

### ReadinessFreshness

`Current`, `Stale`.

### ReadinessFinding

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `disposition` | `ReadinessDisposition` |
| `blocking` | `bool` |
| `prerequisite` | `bool` |
| `state` | `FindingState` |
| `requirementIds` | `Items<Id>` |
| `scopeKey` | `?Id` |
| `affectedWorkIds` | `Items<Id>` |
| `summary` | `Content` |
| `missing` | `Content` |
| `consequence` | `Content` |
| `attempts` | `Items<Content>` |
| `insufficiency` | `Content` |
| `closureCondition` | `Content` |
| `decision` | `?Content` |
| `confidence` | `?ConfidenceLevel` |
| `evidence` | `Items<ArtifactRef>` |
| `objective` | `?Content` |
| `limits` | `?Content` |
| `question` | `?Content` |
| `recommendation` | `?Content` |
| `closureNote` | `?Content` |
| `closureEvidence` | `Items<ArtifactRef>` |

### ReadinessAssessment

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |
| `planRevision` | `Revision` |
| `planDigest` | `Digest` |
| `reviewedPending` | `bool` |
| `freshness` | `ReadinessFreshness` |
| `staleScopeKeys` | `Items<Id>` |
| `ready` | `bool` |
| `summary` | `Content` |
| `findings` | `Items<ReadinessFinding>` |
| `assessedBy` | `ActorId` |
| `assessedAtMs` | `Counter` |

### ReadinessChange

| Kind | Fields |
| --- | --- |
| `Assess` | `expectedAssessmentRevision`: `?Revision`<br>`planRevision`: `Revision`<br>`planDigest`: `Digest`<br>`summary`: `Content`<br>`findings`: `Items<ReadinessFinding>` |
| `CloseFinding` | `expectedAssessmentRevision`: `Revision`<br>`findingId`: `Id`<br>`note`: `Content`<br>`evidence`: `Items<ArtifactRef>` |

### QueuePlacement

| Field | Type |
| --- | --- |
| `workId` | `Id` |
| `anchorId` | `Id` |
| `side` | `QueueSide` |

### QueueSide

`Before`, `After`.

### TestedRepositoryRevision

| Field | Type |
| --- | --- |
| `repositoryId` | `Id` |
| `worktreeId` | `Id` |
| `head` | `GitOid` |
| `dirty` | `bool` |
| `ownershipRevision` | `Revision` |
| `observedAtMs` | `Counter` |
| `repositoryUrl` | `?Url` |

### EvalOutcome

`passed`, `failed`, `unclear`, `not_applicable`, `evidence_unavailable`, `grader_error`, `cancelled`, `budget_exhausted`.

### EvalMeasurementKind

`Proxy`, `EnforcedRule`.

### EvalPredicate

| Kind | Fields |
| --- | --- |
| `ToolSucceeded` | `operation`: `Label` |
| `TranscriptContains` | `entryKind`: `Label`<br>`text`: `Text` |
| `RecordFieldEquals` | `source`: `EvalRecordSource`<br>`pointer`: `Text`<br>`expected`: `DynamicJson` |

### EvalDeterministicCheck

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `ruleRef` | `Text` |
| `measurement` | `EvalMeasurementKind` |
| `predicate` | `EvalPredicate` |

### EvalSuiteSnapshot

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |
| `name` | `Label` |
| `checks` | `NonEmpty<EvalDeterministicCheck>` |

### EvalOutcomeCount

| Field | Type |
| --- | --- |
| `outcome` | `EvalOutcome` |
| `count` | `Counter` |

### EvalCoverage

| Field | Type |
| --- | --- |
| `eligible` | `Counter` |
| `graded` | `Counter` |
| `ungraded` | `Counter` |
| `passed` | `Counter` |
| `failed` | `Counter` |
| `ungradedReasons` | `Rows<EvalOutcomeCount>` |
| `passRate` | `?Probability` |

### EvalStepSource

| Field | Type |
| --- | --- |
| `sessionId` | `Id` |
| `sequence` | `Counter` |
| `entryId` | `Id` |
| `kind` | `Label` |

### EvalRevisionContext

| Kind | Fields |
| --- | --- |
| `Exact` | `contextEpoch`: `Counter`<br>`sources`: `NonEmpty<EvalRevisionSource>` |
| `Mixed` | `contextEpoch`: `Counter`<br>`sources`: `Items<EvalRevisionSource>`<br>`reason`: `Text` |

### EvalInstanceResult

| Field | Type |
| --- | --- |
| `checkId` | `Id` |
| `source` | `?EvalStepSource` |
| `revision` | `EvalRevisionContext` |
| `outcome` | `EvalOutcome` |
| `coverage` | `EvalCoverage` |
| `detail` | `Text` |
| `observedValue` | `?EvalObservedValue` |

### EvalRunResult

| Field | Type |
| --- | --- |
| `sessionId` | `Id` |
| `outcome` | `EvalOutcome` |
| `coverage` | `EvalCoverage` |
| `instances` | `Rows<EvalInstanceResult>` |

### EvalReport

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `projectId` | `?ProjectId` |
| `sessionId` | `Id` |
| `suite` | `EvalSuiteSnapshot` |
| `createdAtMs` | `Counter` |
| `sourceWatermark` | `Counter` |
| `sessionRevision` | `Revision` |
| `measurementDigest` | `Digest` |
| `outcome` | `EvalOutcome` |
| `coverage` | `EvalCoverage` |
| `runs` | `Rows<EvalRunResult>` |
| `sessionSequence` | `Counter` |
| `evidenceDigest` | `Digest` |

### EvalRevisionSource

| Field | Type |
| --- | --- |
| `sourceId` | `Id` |
| `kind` | `Label` |
| `revision` | `Revision` |
| `disposition` | `Label` |

### EvalSuiteRunTrigger

| Kind | Fields |
| --- | --- |
| `OnDemand` | No caller fields |
| `Proposal` | `proposalId`: `Id`<br>`proposalRevision`: `Revision` |
| `Scheduled` | `jobRunId`: `Id` |

### EvalSuiteRunState

`Queued`, `Running`, `Complete`, `Paused`, `Cancelled`, `Unavailable`.

### EvalSuiteRunEstimate

| Field | Type |
| --- | --- |
| `fingerprint` | `Digest` |
| `expectedTrials` | `Counter` |
| `expectedVotes` | `Counter` |
| `expectedRecordedRuns` | `Counter` |
| `estimatedMicroUsd` | `?Counter` |
| `monetaryComplete` | `bool` |
| `package` | `?EvalSuitePackage` |

### EvalSuiteRunUsage

| Field | Type |
| --- | --- |
| `attempts` | `Counter` |
| `reportedMicroUsd` | `Counter` |
| `estimatedMicroUsd` | `Counter` |
| `spentMicroUsd` | `Counter` |
| `reservedMicroUsd` | `Counter` |
| `freeAttempts` | `Counter` |
| `untrackedAttempts` | `Counter` |
| `monetaryIncompleteAttempts` | `Counter` |
| `unknownTailAttempts` | `Counter` |

### EvalSuiteRun

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `projectId` | `ProjectId` |
| `suiteId` | `Id` |
| `suiteRevision` | `Revision` |
| `trigger` | `EvalSuiteRunTrigger` |
| `state` | `EvalSuiteRunState` |
| `estimate` | `EvalSuiteRunEstimate` |
| `usage` | `EvalSuiteRunUsage` |
| `limitMicroUsd` | `?Counter` |
| `trialIds` | `Items<Id>` |
| `rubricRunIds` | `Items<Id>` |
| `recordedReportIds` | `Items<Id>` |
| `detail` | `?Content` |

### EvalSuiteRunPolicy

| Field | Type |
| --- | --- |
| `projectId` | `ProjectId` |
| `suiteId` | `Id` |
| `revision` | `Revision` |
| `enabled` | `bool` |
| `autoRunProposals` | `bool` |
| `modelId` | `Id` |
| `repetitions` | `Counter` |
| `maxTokens` | `Counter` |
| `limitMicroUsd` | `Counter` |
| `managedAssignmentId` | `?AssignmentId` |

### EvalSuiteRunPolicyStatus

| Field | Type |
| --- | --- |
| `revision` | `Revision` |
| `policy` | `?EvalSuiteRunPolicy` |

### EvalReportPage

| Field | Type |
| --- | --- |
| `items` | `Rows<EvalReport>` |
| `nextCursor` | `?Cursor` |
| `hasMore` | `bool` |

### EvalSkillDeliveryCoverage

| Field | Type |
| --- | --- |
| `nativeSessions` | `Counter` |
| `eligibilityEvidenceUnavailable` | `Counter` |
| `externalMcpRecordsEvidenceUnavailable` | `Counter` |
| `deliveryEvidenceUnavailable` | `Counter` |
| `openingEvidenceUnavailable` | `Counter` |
| `alwaysOnEvidenceUnavailable` | `Counter` |

### EvalSkillDeliveryRow

| Kind | Fields |
| --- | --- |
| `Skill` | `instructionId`: `Id`<br>`revision`: `Revision`<br>`eligibleSessions`: `Counter`<br>`deliveryObservedSessions`: `Counter`<br>`deliveredSessions`: `Counter`<br>`openingObservedSessions`: `Counter`<br>`openedSessions`: `Counter`<br>`unreachable`: `bool`<br>`unused`: `bool` |
| `AlwaysOn` | `role`: `Id`<br>`roleRevision`: `?Label`<br>`mixed`: `bool`<br>`sessionCount`: `Counter`<br>`medianTokensTimesTwo`: `Counter`<br>`minTokens`: `Counter`<br>`maxTokens`: `Counter` |

### EvalSkillDeliveryPage

| Field | Type |
| --- | --- |
| `scope` | `DataScope` |
| `startMs` | `Counter` |
| `endMs` | `Counter` |
| `sourceWatermark` | `Counter` |
| `coverage` | `EvalSkillDeliveryCoverage` |
| `items` | `Rows<EvalSkillDeliveryRow>` |
| `nextCursor` | `?Cursor` |
| `hasMore` | `bool` |

### EvalMcpCommandSource

| Field | Type |
| --- | --- |
| `projectId` | `ProjectId` |
| `clientId` | `ActorId` |
| `commandId` | `Id` |
| `eventId` | `Id` |
| `sequence` | `Counter` |
| `operation` | `?Label` |

### EvalMcpCommandRun

| Field | Type |
| --- | --- |
| `outcome` | `EvalOutcome` |
| `coverage` | `EvalCoverage` |
| `instances` | `Rows<EvalInstanceResult>` |

### EvalMcpCommandReport

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `source` | `EvalMcpCommandSource` |
| `suite` | `EvalSuiteSnapshot` |
| `createdAtMs` | `Counter` |
| `measurementDigest` | `Digest` |
| `evidenceDigest` | `Digest` |
| `outcome` | `EvalOutcome` |
| `coverage` | `EvalCoverage` |
| `run` | `EvalMcpCommandRun` |

### EvalMcpCommandPage

| Field | Type |
| --- | --- |
| `items` | `Rows<EvalMcpCommandReport>` |
| `nextCursor` | `?Cursor` |
| `hasMore` | `bool` |

### EvalSuiteResult

| Kind | Fields |
| --- | --- |
| `RecordedSession` | `report`: `EvalReport` |
| `RecordedMcpCommand` | `report`: `EvalMcpCommandReport` |

### EvalSuiteResultsPage

| Field | Type |
| --- | --- |
| `items` | `Rows<EvalSuiteResult>` |
| `nextCursor` | `?Cursor` |
| `hasMore` | `bool` |
| `relatedExceptions` | `?EvalSuiteExceptionOverlay` |

### EvalSuiteExceptionOverlay

| Field | Type |
| --- | --- |
| `suiteId` | `Id` |
| `sourceRevision` | `Revision` |
| `suiteRevision` | `Revision` |
| `latestRevision` | `Revision` |
| `checks` | `Items<EvalDeterministicCheck>` |
| `exceptions` | `Items<EvalAcceptedException>` |

### EvalSuiteRunHistoryItem

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `createdAtMs` | `Counter` |
| `suiteRevision` | `Revision` |
| `state` | `EvalSuiteRunState` |
| `trialPassed` | `Counter` |
| `trialFailed` | `Counter` |
| `trialUnavailable` | `Counter` |
| `expectedTrials` | `Counter` |
| `rubricRuns` | `Counter` |
| `recordedReports` | `Counter` |

### EvalSuiteRunHistoryPage

| Field | Type |
| --- | --- |
| `items` | `Rows<EvalSuiteRunHistoryItem>` |
| `nextCursor` | `?Cursor` |
| `hasMore` | `bool` |

### EvalSuiteEvidenceKind

`Trial`, `Rubric`, `RecordedSession`.

### EvalRubricOutputCoverage

| Field | Type |
| --- | --- |
| `outputId` | `Id` |
| `outcome` | `EvalOutcome` |
| `passed` | `Counter` |
| `failed` | `Counter` |
| `unclear` | `Counter` |

### EvalSuiteRunEvidence

| Kind | Fields |
| --- | --- |
| `Trial` | `id`: `Id`<br>`checkId`: `Id`<br>`repetition`: `Counter`<br>`outcome`: `EvalOutcome`<br>`score`: `?Probability`<br>`caseDigest`: `?Digest`<br>`measurementDigest`: `Digest`<br>`isolationVerified`: `bool`<br>`stepIds`: `Items<Id>`<br>`detectionLimit`: `Content` |
| `Rubric` | `id`: `Id`<br>`instanceId`: `Id`<br>`rubricId`: `Id`<br>`rubricRevision`: `Revision`<br>`expectedVotes`: `Counter`<br>`receivedVotes`: `Counter`<br>`graderErrors`: `Counter`<br>`blind`: `bool`<br>`gateEligible`: `bool`<br>`outputs`: `Items<EvalRubricOutputCoverage>` |
| `RecordedSession` | `report`: `EvalReport` |

### EvalSuiteOrigin

`Shared`, `Harness`, `Package`.

### EvalSubjectKind

`Skill`, `Role`, `Convention`, `LessonRule`, `Routing`, `Build`, `PackageContribution`.

### EvalSuitePart

`Case`, `Grader`, `Rubric`, `Fixture`, `Document`.

### EvalSubjectRef

| Field | Type |
| --- | --- |
| `kind` | `EvalSubjectKind` |
| `name` | `Label` |

### EvalAcceptedException

| Field | Type |
| --- | --- |
| `checkId` | `Id` |
| `matchedInstance` | `EvalStepSource` |
| `reason` | `Content` |
| `approver` | `ActorId` |
| `acceptedAtMs` | `Counter` |

### EvalSuiteResource

| Field | Type |
| --- | --- |
| `path` | `RelativePath` |
| `part` | `EvalSuitePart` |
| `artifact` | `ArtifactRef` |

### EvalSuiteResourceInput

| Field | Type |
| --- | --- |
| `path` | `RelativePath` |
| `artifact` | `ArtifactRef` |

### EvalSuitePackage

| Field | Type |
| --- | --- |
| `packageId` | `Id` |
| `version` | `Label` |
| `manifestDigest` | `Digest` |
| `contributionId` | `Label` |
| `directory` | `RelativePath` |

### EvalSuiteRecord

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `name` | `Label` |
| `origin` | `EvalSuiteOrigin` |
| `location` | `?RegisteredPath` |
| `revision` | `Revision` |
| `latestRevision` | `Revision` |
| `activeRevision` | `?Revision` |
| `state` | `InstructionState` |
| `approved` | `bool` |
| `contentDigest` | `Digest` |
| `documentation` | `ArtifactRef` |
| `description` | `?Text` |
| `measures` | `Items<EvalSubjectRef>` |
| `checks` | `Items<EvalDeterministicCheck>` |
| `resources` | `Items<EvalSuiteResource>` |
| `exceptions` | `Items<EvalAcceptedException>` |
| `author` | `?ActorId` |
| `rationale` | `?Content` |
| `approvalOutcome` | `?ApprovalState` |
| `packageOrigin` | `?EvalSuitePackage` · *revision 38+* |

### EvalSuitePage

| Field | Type |
| --- | --- |
| `items` | `Rows<EvalSuiteRecord>` |
| `nextCursor` | `?Cursor` |

### EvalRecordSource

`Session`, `HistoryEvent`, `GitLink`, `PullRequestLink`, `ReviewLink`, `WorkState`.

### EvalObservedValue

| Field | Type |
| --- | --- |
| `value` | `DynamicJson` |

### RouteCatalogModel

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `displayName` | `Label` |
| `endpointProfile` | `EndpointKind` |
| `upstreamModelId` | `Text` |
| `enabled` | `bool` |
| `tierMemberships` | `Items<TierName>` |
| `efforts` | `Items<EffortName>` |
| `imageInput` | `bool` |
| `tools` | `bool` |
| `revision` | `Revision` |
| `contextTokens` | `?PositiveCounter` · *revision 2+* |
| `connectionId` | `?Id` · *revision 2+* |
| `latestFamily` | `?Id` · *revision 3+* |
| `resolvesToModelIds` | `?Items<Id>` · *revision 3+* |
| `available` | `?bool` · *revision 3+* |
| `availabilityReason` | `?Label` · *revision 3+* |
| `offeredEfforts` | `?Items<EffortName>` · *revision 4+* |

### AllocationClaimRecord

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `workId` | `Id` |
| `ownerId` | `ActorId` |
| `fence` | `Counter` |
| `expiresAtMs` | `Counter` |
| `state` | `LeaseState` |
| `workKind` | `?WorkKind` · *revision 3+* |
| `workRevision` | `?Revision` · *revision 3+* |
| `projectId` | `?ProjectId` · *revision 3+* |
| `rootId` | `?RootId` · *revision 3+* |
| `ownerSessionId` | `?Id` · *revision 3+* |
| `queueRevision` | `?Revision` · *revision 3+* |

### AllocationQueueSnapshot

| Field | Type |
| --- | --- |
| `projectId` | `ProjectId` |
| `featureId` | `?Id` |
| `queueRevision` | `Revision` |
| `workflowRevision` | `Revision` |

### WorkItemType

`Story`, `Task`, `Bug`.

### AllocationRecovery

| Field | Type |
| --- | --- |
| `previousOwnerId` | `?ActorId` |
| `previousSessionId` | `?Id` |
| `links` | `Items<WorkLink>` |
| `latestHandoff` | `?HandoffRecord` |
| `lastActivity` | `?AllocationActivity` |
| `unmetAcceptance` | `Items<AcceptanceCriterion>` |

### AllocationOutcome

| Kind | Fields |
| --- | --- |
| `Claimed` | `claim`: `AllocationClaimRecord`<br>`work`: `?WorkRecord`<br>`reused`: `bool` |
| `Recovered` | `claim`: `AllocationClaimRecord`<br>`work`: `?WorkRecord`<br>`reused`: `bool`<br>`recovery`: `AllocationRecovery` |
| `NoEligible` | `reason`: `Label`<br>`evidence`: `?DomainFault`<br>`reused`: `bool` |

### AllocationSelection

Before revision 3: exact legacy `ClaimRecord`. Revision 3 and later: `AllocationOutcome`. Successful selection outcomes project to the legacy claim; an outcome without a claim cannot be represented by a fabricated legacy record.

### AllocationActivityPayload

| Field | Type |
| --- | --- |
| `value` | `DynamicJson` |

### AllocationActivity

| Field | Type |
| --- | --- |
| `eventId` | `Id` |
| `sequence` | `Revision` |
| `actorId` | `ActorId` |
| `occurredAtMs` | `Counter` |
| `kind` | `Label` |
| `workId` | `Id` |
| `payload` | `?AllocationActivityPayload` |
| `payloadUnavailableReason` | `?Label` |

### WorkInheritanceOrigin

| Field | Type |
| --- | --- |
| `featureId` | `Id` |
| `requirementIds` | `Items<Id>` |

### ApprovalViewRecord

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |
| `contentDigest` | `Digest` |
| `state` | `ApprovalState` |
| `operationKind` | `Label` |
| `targetId` | `Id` |
| `targetRevision` | `Revision` |
| `summary` | `Content` |
| `artifact` | `?ArtifactRef` |
| `scope` | `?DataScope` · *revision 3+* |
| `payload` | `?ApprovalContent` · *revision 3+* |
| `stale` | `?bool` · *revision 3+* |
| `requestedBy` | `?ActorId` · *revision 3+* |
| `createdAtMs` | `?Counter` · *revision 3+* |
| `scopeDigest` | `?Digest` · *revision 3+* |
| `reviewedContent` | `?DynamicJson` · *revision 3+* |
| `rationale` | `?Content` · *revision 3+* |
| `resumeStatus` | `?Label` · *revision 3+* |
| `resumedOperationId` | `?OperationId` · *revision 3+* |
| `operationPreview` | `?SavedOperationPreview` · *revision 3+* |
| `reviewedSource` | `?ApprovalReviewedContent` · *revision 3+* |

### SavedOperationPreview

| Field | Type |
| --- | --- |
| `effect` | `Label` |
| `targetIds` | `Items<Id>` |
| `projectIds` | `Items<ProjectId>` |
| `requestDigest` | `Digest` |

### ApprovalContent

| Kind | Fields |
| --- | --- |
| `Settings` | `entries`: `NonEmpty<SettingAssignment>` |
| `FeaturePlan` | `proposalId`: `Id` |
| `FindingRisk` | `featureId`: `Id`<br>`findingId`: `Id`<br>`assessmentRevision`: `Revision` |
| `SavedOperation` | `schemaRevision`: `PositiveCounter`<br>`input`: `SavedCommandInput` |

### KnowledgeReviewKind

`Challenge`, `ProposedRule`, `Contradiction`.

### KnowledgeReviewItem

| Field | Type |
| --- | --- |
| `kind` | `KnowledgeReviewKind` |
| `entry` | `KnowledgeClaim` |
| `other` | `?KnowledgeClaim` |
| `priority` | `Label` |
| `recurrence` | `Counter` |
| `sinceMs` | `Counter` |
| `challenges` | `Rows<LessonChallenge>` |
| `moreChallenges` | `?Counter` |
| `author` | `?ActorId` |
| `otherAuthor` | `?ActorId` |
| `informational` | `bool` |

### KnowledgeReviewPage

| Field | Type |
| --- | --- |
| `items` | `Rows<KnowledgeReviewItem>` |
| `nextCursor` | `?Cursor` |
| `hasMore` | `bool` |

### KnowledgeRetrievalMode

`Hybrid`, `LexicalOnly`.

### KnowledgeSearchPage

| Field | Type |
| --- | --- |
| `items` | `Rows<KnowledgeClaim>` |
| `nextCursor` | `?Cursor` |
| `hasMore` | `bool` |
| `mode` | `KnowledgeRetrievalMode` |
| `workLimited` | `bool` |
| `approximateTokens` | `?Counter` · *revision 31+* |
| `budgetTokens` | `?TokenBudget` · *revision 31+* |

### KnowledgeSearchResult

Before revision 30: exact legacy `Page<KnowledgeClaim>`. Revision 30 and later: `KnowledgeSearchPage`. The page projects to the legacy page with the same items, order and continuation, without the members revision 30 adds.

### NotificationLink

| Field | Type |
| --- | --- |
| `kind` | `Label` |
| `targetId` | `?Id` |
| `url` | `?Url` |
| `artifact` | `?ArtifactRef` |
| `projectId` | `?ProjectId` |

### ApprovalReviewedContent

| Kind | Fields |
| --- | --- |
| `Settings` | `entries`: `Items<SettingAssignment>` |
| `FeaturePlan` | `plan`: `PlanDraft`<br>`budget`: `?FeatureBudgetInput` |

### PriceTariff

| Field | Type |
| --- | --- |
| `upstreamModelId` | `Text` |
| `serviceTier` | `Label` |
| `contextLowerExclusive` | `?Counter` |
| `contextUpperInclusive` | `?Counter` |
| `modality` | `PriceModality` |
| `chargeKind` | `PriceChargeKind` |
| `cacheTtlSeconds` | `?PositiveCounter` |
| `unit` | `PriceUnit` |
| `units` | `PositiveCounter` |
| `amountUsd` | `Money` |
| `region` | `?Label` |
| `endpointProfile` | `?Label` |

### PriceSourceSnapshot

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `providerId` | `Id` |
| `revision` | `Revision` |
| `sourceUrl` | `Url` |
| `sourceDigest` | `Digest` |
| `parserVersion` | `Label` |
| `fetchedAtMs` | `Counter` |
| `verifiedAtMs` | `Counter` |
| `effectiveDate` | `?Label` |

### ProviderPriceStatus

| Field | Type |
| --- | --- |
| `providerId` | `Id` |
| `revision` | `Revision` |
| `snapshotId` | `?Id` |
| `stale` | `bool` |
| `lastCheckedAtMs` | `?Counter` |
| `nextCheckAtMs` | `?Counter` |
| `refreshOperationId` | `?OperationId` |
| `error` | `?Text` |

### PriceCatalogEntry

| Field | Type |
| --- | --- |
| `providerId` | `Id` |
| `modelId` | `?Id` |
| `upstreamModelId` | `Text` |
| `origin` | `PriceOrigin` |
| `snapshotId` | `?Id` |
| `overrideRevision` | `?Revision` |
| `tariff` | `PriceTariff` |

### PriceCatalogView

| Field | Type |
| --- | --- |
| `catalogRevision` | `Revision` |
| `items` | `Rows<PriceCatalogEntry>` |
| `snapshots` | `Rows<PriceSourceSnapshot>` |
| `providers` | `Rows<ProviderPriceStatus>` |
| `nextCursor` | `?Cursor` |
| `hasMore` | `bool` |
| `coverage` | `Coverage` |
| `models` | `Rows<ModelPriceView>` |
| `overrideHistory` | `?Rows<PriceOverrideOutcome>` · *revision 3+* |

### PriceCatalogResult

Before revision 3: exact legacy `Page<ModelPriceStatus>`. Revision 3 and later: `PriceCatalogView`. Successful selection outcomes project to the legacy claim; an outcome without a claim cannot be represented by a fabricated legacy record.

### PriceOverrideChange

| Kind | Fields |
| --- | --- |
| `Set` | `tariffs`: `NonEmpty<PriceTariff>` |
| `Clear` | No caller fields |

### PriceOverrideOutcome

| Kind | Fields |
| --- | --- |
| `Set` | `modelId`: `Id`<br>`revision`: `Revision`<br>`tariffs`: `NonEmpty<PriceTariff>`<br>`updatedBy`: `?ActorId`<br>`updatedAtMs`: `?Counter` |
| `Cleared` | `modelId`: `Id`<br>`revision`: `Revision`<br>`updatedBy`: `?ActorId`<br>`updatedAtMs`: `?Counter` |

### PriceOverrideResult

Before revision 3: exact legacy `PriceRecord`. Revision 3 and later: `PriceOverrideOutcome`. Successful selection outcomes project to the legacy claim; an outcome without a claim cannot be represented by a fabricated legacy record.

### UsageReportKind

`Attempts`, `AssistantUsage`, `AssistantActivity`, `McpUsage`, `CodeReviewUsage`, `RepositoryAnalysisUsage`, `Filters`.

### UsageReportRange

| Field | Type |
| --- | --- |
| `startMs` | `SignedCounter` |
| `endMs` | `SignedCounter` |

### UsageAppliedFilters

| Field | Type |
| --- | --- |
| `scope` | `?DataScope` |
| `projectId` | `?ProjectId` |
| `rootId` | `?RootId` |
| `sessionId` | `?Id` |
| `jobRunId` | `?Id` |
| `user` | `?Content` |
| `provider` | `?Content` |
| `model` | `?Content` |
| `tool` | `?Content` |
| `purpose` | `?Label` |

### UsageQueryContext

| Field | Type |
| --- | --- |
| `reportKind` | `UsageReportKind` |
| `range` | `UsageReportRange` |
| `interval` | `Label` |
| `appliedFilters` | `UsageAppliedFilters` |
| `readRevision` | `Revision` |

### UsageCacheDiagnostic

| Field | Type |
| --- | --- |
| `kind` | `Label` |
| `inferred` | `bool` |
| `detail` | `?Text` |
| `sourceRevision` | `?Revision` |

### UsageCostSnapshot

| Field | Type |
| --- | --- |
| `priceKind` | `UsageCostKind` |
| `priceOrigin` | `PriceOrigin` |
| `amountMicroUsd` | `?Counter` |
| `currency` | `?Label` |
| `originalAmount` | `?Label` |
| `classification` | `?Label` |
| `priceSnapshotId` | `?Id` |
| `priceRevision` | `?Revision` |
| `overrideRevision` | `?Revision` |
| `subscriptionEquivalent` | `bool` |
| `incomplete` | `bool` |
| `untrackedReason` | `?Content` |
| `tariffs` | `Rows<PriceTariff>` |
| `monetaryComplete` | `bool` |

### UsageAttemptRecord

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `requestId` | `?Id` |
| `attemptId` | `?Id` |
| `attemptNumber` | `?Revision` |
| `sourceKind` | `Label` |
| `sourceId` | `Id` |
| `actorId` | `?ActorId` |
| `projectId` | `?ProjectId` |
| `featureId` | `?RootId` |
| `workId` | `?Id` |
| `assignmentId` | `?AssignmentId` |
| `sessionId` | `?Id` |
| `jobRunId` | `?Id` |
| `operationId` | `?OperationId` |
| `purpose` | `Label` |
| `role` | `?Label` |
| `providerId` | `?Id` |
| `connectionId` | `?Id` |
| `modelId` | `?Id` |
| `resolvedModelId` | `?Text` |
| `startedAtMs` | `?Counter` |
| `finishedAtMs` | `?Counter` |
| `state` | `Label` |
| `inputTokens` | `?Counter` |
| `uncachedInputTokens` | `?Counter` |
| `outputTokens` | `?Counter` |
| `cacheReadTokens` | `?Counter` |
| `cacheWriteTokens` | `?Counter` |
| `cacheReadMicroUsd` | `?Counter` |
| `cacheWriteMicroUsd` | `?Counter` |
| `inputSemantics` | `?Label` |
| `cost` | `UsageCostSnapshot` |
| `cacheDiagnostics` | `Rows<UsageCacheDiagnostic>` |
| `unknownTail` | `bool` |
| `reasoningTokens` | `?Counter` |
| `unitQuantities` | `Rows<UsageMeasuredQuantity>` |
| `connectionRevision` | `?Revision` |

### UsageTotals

| Field | Type |
| --- | --- |
| `attempts` | `Counter` |
| `trackedMicroUsd` | `Counter` |
| `reportedMicroUsd` | `Counter` |
| `estimatedMicroUsd` | `Counter` |
| `reservedMicroUsd` | `Counter` |
| `localFreeAttempts` | `Counter` |
| `untrackedAttempts` | `Counter` |
| `unknownTailAttempts` | `Counter` |
| `incompleteAttempts` | `Counter` |
| `monetaryIncompleteAttempts` | `Counter` |
| `legacyUsageFacts` | `Counter` |
| `legacyUntrackedFacts` | `Counter` |
| `legacyObservationMicroUsd` | `Counter` |

### UsageAttemptPage

| Field | Type |
| --- | --- |
| `context` | `UsageQueryContext` |
| `items` | `Rows<UsageAttemptRecord>` |
| `totals` | `UsageTotals` |
| `nextCursor` | `?Cursor` |
| `hasMore` | `bool` |
| `coverage` | `Coverage` |

### UsageReportRow

| Kind | Fields |
| --- | --- |
| `Total` | `key`: `Label`<br>`label`: `Label`<br>`value`: `Counter` |
| `SeriesPoint` | `key`: `Label`<br>`label`: `Content`<br>`bucketStartMs`: `SignedCounter`<br>`value`: `Counter` |
| `Breakdown` | `dimension`: `Label`<br>`key`: `Content`<br>`label`: `Content`<br>`value`: `Counter` |

### UsageAggregatePage

| Field | Type |
| --- | --- |
| `context` | `UsageQueryContext` |
| `items` | `Rows<UsageReportRow>` |
| `nextCursor` | `?Cursor` |
| `hasMore` | `bool` |
| `coverage` | `Coverage` |

### UsageFilterOption

| Field | Type |
| --- | --- |
| `dimension` | `Label` |
| `value` | `Content` |

### UsageFilterOptions

| Field | Type |
| --- | --- |
| `context` | `UsageQueryContext` |
| `items` | `Rows<UsageFilterOption>` |
| `nextCursor` | `?Cursor` |
| `hasMore` | `bool` |
| `coverage` | `Coverage` |

### UsageQueryResult

| Kind | Fields |
| --- | --- |
| `Attempts` | `page`: `UsageAttemptPage` |
| `Report` | `report`: `UsageAggregatePage` |
| `Filters` | `filters`: `UsageFilterOptions` |

### RouterUsageResult

Before revision 3: exact legacy `UsageReport`. Revision 3 and later: `UsageQueryResult`. Successful selection outcomes project to the legacy claim; an outcome without a claim cannot be represented by a fabricated legacy record.

### FeatureBudgetInput

| Kind | Fields |
| --- | --- |
| `Off` | No caller fields |
| `Limit` | `microUsd`: `Counter` |

### FeatureBudgetView

| Field | Type |
| --- | --- |
| `revision` | `Revision` |
| `limitMicroUsd` | `?Counter` |
| `spentMicroUsd` | `Counter` |
| `reservedMicroUsd` | `Counter` |
| `warning` | `bool` |
| `continueRequired` | `bool` |
| `untrackedAttempts` | `Counter` |
| `unknownTailAttempts` | `Counter` |
| `accountingReady` | `bool` |
| `monetaryIncompleteAttempts` | `Counter` |
| `legacyUsageFacts` | `Counter` |

### PriceChargeKind

`Input`, `Output`, `CacheRead`, `CacheWrite`, `Request`, `Runtime`.

### PriceUnit

`Token`, `Second`, `Image`, `Request`, `Character`.

### PriceModality

`Text`, `Image`, `Audio`, `Video`, `Any`.

### ModelPriceView

| Field | Type |
| --- | --- |
| `modelId` | `Id` |
| `revision` | `Revision` |
| `priceKind` | `UsagePriceKind` |
| `snapshotId` | `?Id` |
| `overrideRevision` | `?Revision` |
| `untrackedReason` | `?Text` |
| `upstreamModelId` | `?Text` · *revision 3+* |
| `endpointProfile` | `?EndpointKind` · *revision 3+* |

### UsageCostKind

`Reported`, `Estimated`, `Free`, `Untracked`, `Unknown`.

### UsageMeasuredQuantity

| Field | Type |
| --- | --- |
| `modality` | `Label` |
| `chargeKind` | `Label` |
| `unit` | `Label` |
| `cacheWriteTtlMs` | `?Counter` |
| `quantity` | `Counter` |

### CodeSearchMode

`RankedNodes`, `NodeList`, `Unified`.

### CodeSearchSelection

| Field | Type |
| --- | --- |
| `mode` | `CodeSearchMode` |
| `text` | `Content` |
| `repositoryId` | `?Id` · *revision 3+* |
| `nodeKind` | `?Label` · *revision 3+* |
| `internalModule` | `?Content` · *revision 3+* |

### CodeNodeSelection

| Kind | Fields |
| --- | --- |
| `Node` | `nodeId`: `Id` |
| `Name` | `name`: `Content`<br>`repositoryId`: `?Id` |

### CodeTraceDirection

`Inbound`, `Outbound`, `Both`.

### CodeCallSelection

| Field | Type |
| --- | --- |
| `target` | `CodeNodeSelection` |
| `direction` | `CodeTraceDirection` |
| `depth` | `Depth` |

### CodeImpactSelection

| Field | Type |
| --- | --- |
| `target` | `CodeNodeSelection` |
| `depth` | `Depth` |

### CodeSourceMode

`NodeWindow`, `WholeFile`.

### CodeSourceSelection

| Kind | Fields |
| --- | --- |
| `Node` | `nodeId`: `Id`<br>`mode`: `CodeSourceMode` |
| `File` | `repositoryId`: `Id`<br>`path`: `RelativePath`<br>`startLine`: `Counter`<br>`endLine`: `Counter` |

### CodeFileSelection

| Field | Type |
| --- | --- |
| `repositoryId` | `Id` |
| `path` | `RelativePath` |
| `line` | `?PositiveCounter` · *revision 3+* |
| `depth` | `?Depth` · *revision 3+* |

### CodeSourceLocation

| Field | Type |
| --- | --- |
| `snapshot` | `RepositorySnapshot` |
| `unitKey` | `RelativePath` |
| `sourceDigest` | `Digest` |
| `path` | `Content` |
| `startLine` | `Counter` |
| `endLine` | `Counter` |
| `startByte` | `?Counter` · *revision 3+* |
| `endByte` | `?Counter` · *revision 3+* |
| `language` | `?Label` · *revision 3+* |
| `legacyCitation` | `?Citation` · *revision 3+* |

### CodeProperty

| Field | Type |
| --- | --- |
| `name` | `Content` |
| `jsonText` | `Content` |
| `offset` | `Counter` |
| `totalBytes` | `Counter` |
| `nextOffset` | `?Counter` · *revision 3+* |

### CodeNode

| Field | Type |
| --- | --- |
| `nodeId` | `Id` |
| `repositoryId` | `Id` |
| `viewId` | `Id` |
| `unitKey` | `GraphUnitKey` |
| `nodeKind` | `Label` |
| `name` | `Content` |
| `qualifiedName` | `Content` |
| `internalModule` | `?Content` · *revision 3+* |
| `parentId` | `?Id` · *revision 3+* |
| `source` | `?CodeSourceLocation` · *revision 3+* |
| `properties` | `Rows<CodeProperty>` |
| `propertiesComplete` | `bool` |
| `doNotTrust` | `bool` |
| `trustScore` | `?Probability` · *revision 3+* |
| `description` | `?Content` · *revision 3+* |
| `analysisConfidence` | `?Label` · *revision 3+* |
| `confidence` | `?Label` · *revision 3+* |
| `extractionSource` | `?Label` · *revision 3+* |
| `fallbackReason` | `?Content` · *revision 3+* |
| `trustRevision` | `Revision` |
| `contentDigest` | `?Digest` · *revision 3+* |
| `viewDigest` | `Digest` |
| `contentIdentity` | `Content` |

### CodeEdge

| Field | Type |
| --- | --- |
| `edgeId` | `Id` |
| `sourceId` | `Id` |
| `targetId` | `Id` |
| `sourceRepositoryId` | `Id` |
| `targetRepositoryId` | `Id` |
| `producingUnit` | `?GraphUnitKey` · *revision 3+* |
| `edgeKind` | `Label` |
| `resolution` | `?Label` · *revision 3+* |
| `confidence` | `?Probability` · *revision 3+* |
| `confidenceBand` | `?Label` · *revision 3+* |
| `properties` | `Rows<CodeProperty>` |
| `propertiesComplete` | `bool` |
| `sourceUnitKey` | `GraphUnitKey` |
| `targetUnitKey` | `GraphUnitKey` |

### CodeSearchRepository

| Field | Type |
| --- | --- |
| `repositoryId` | `Id` |
| `name` | `Content` |
| `description` | `?Content` · *revision 3+* |
| `language` | `?Label` · *revision 3+* |
| `framework` | `?Label` · *revision 3+* |
| `foundational` | `?bool` · *revision 3+* |

### CodeSearchHit

| Kind | Fields |
| --- | --- |
| `Node` | `node`: `CodeNode` |
| `Repository` | `repository`: `CodeSearchRepository` |

### CodeSearchResult

| Field | Type |
| --- | --- |
| `mode` | `CodeSearchMode` |
| `items` | `Rows<CodeSearchHit>` |
| `total` | `?Counter` · *revision 3+* |
| `lowConfidenceCount` | `Counter` |

### CodeNodesResult

| Field | Type |
| --- | --- |
| `nodes` | `Rows<CodeNode>` |
| `total` | `?Counter` · *revision 3+* |
| `lowConfidenceCount` | `Counter` |
| `selectedNodeId` | `?Id` · *revision 3+* |

### CodeGraphResult

| Field | Type |
| --- | --- |
| `nodes` | `Rows<CodeNode>` |
| `edges` | `Rows<CodeEdge>` |
| `lowConfidenceCount` | `Counter` |
| `unmappedInboundEdges` | `?Counter` · *revision 3+* |

### CodeNodeDetail

| Field | Type |
| --- | --- |
| `node` | `CodeNode` |
| `neighbors` | `Rows<CodeNode>` |
| `incoming` | `Rows<CodeEdge>` |
| `outgoing` | `Rows<CodeEdge>` |
| `crossRepository` | `Rows<CodeEdge>` |
| `relationshipsComplete` | `bool` |

### CodeSourceText

| Field | Type |
| --- | --- |
| `source` | `CodeSourceLocation` |
| `nodeId` | `?Id` · *revision 3+* |
| `text` | `GraphText` |
| `startByte` | `Counter` |
| `endByte` | `Counter` |
| `totalBytes` | `Counter` |
| `firstLine` | `Counter` |
| `lastLine` | `Counter` |
| `nodeStartLine` | `?Counter` · *revision 3+* |
| `nodeEndLine` | `?Counter` · *revision 3+* |

### CodeCount

| Field | Type |
| --- | --- |
| `name` | `Content` |
| `count` | `Counter` |

### CodeRepositoryLink

| Field | Type |
| --- | --- |
| `sourceRepositoryId` | `Id` |
| `targetRepositoryId` | `Id` |
| `edgeKind` | `Label` |
| `count` | `Counter` |
| `confidenceBand` | `?Label` · *revision 3+* |

### CodeOverviewRepository

| Field | Type |
| --- | --- |
| `repositoryId` | `Id` |
| `name` | `Content` |
| `sourceGroup` | `?Content` · *revision 3+* |
| `language` | `?Label` · *revision 3+* |
| `framework` | `?Label` · *revision 3+* |
| `foundational` | `?bool` · *revision 3+* |
| `readmeSource` | `?CodeSourceLocation` · *revision 3+* |

### CodeOverview

| Field | Type |
| --- | --- |
| `repositories` | `Rows<CodeOverviewRepository>` |
| `dependencies` | `Rows<CodeRepositoryLink>` |
| `stamp` | `ReadStamp` |
| `graphCoverage` | `Coverage` |
| `unavailableReason` | `?Label` · *revision 3+* |
| `graphTotals` | `?CodeOverviewTotals` · *revision 3+* |
| `internalModules` | `Rows<CodeModuleAnalysis>` |

### CodeHotspot

| Field | Type |
| --- | --- |
| `name` | `Content` |
| `qualifiedName` | `Content` |
| `fanIn` | `Counter` |
| `reason` | `Content` |

### CodeSupertype

| Field | Type |
| --- | --- |
| `name` | `Content` |
| `qualifiedName` | `Content` |
| `nodeKind` | `Label` |
| `subtypeCount` | `Counter` |
| `external` | `bool` |

### CodePackageDependency

| Field | Type |
| --- | --- |
| `name` | `Content` |
| `ecosystem` | `Label` |
| `version` | `?Content` · *revision 3+* |
| `dependentCount` | `Counter` |

### CodeArchitecture

| Field | Type |
| --- | --- |
| `repositoryId` | `Id` |
| `summary` | `?Content` · *revision 3+* |
| `confidence` | `?Label` · *revision 3+* |
| `nodeCounts` | `Rows<CodeCount>` |
| `hotspots` | `Rows<CodeHotspot>` |
| `inbound` | `Rows<CodeRepositoryLink>` |
| `outbound` | `Rows<CodeRepositoryLink>` |
| `packages` | `Rows<CodePackageDependency>` |
| `packageCount` | `?Counter` · *revision 3+* |
| `packageCountsByEcosystem` | `Rows<CodeCount>` |
| `supertypes` | `Rows<CodeSupertype>` |
| `internalModules` | `Rows<CodeModuleAnalysis>` |

### CodeRisk

`Critical`, `High`, `Medium`, `Low`, `None`.

### CodeAffectedNode

| Field | Type |
| --- | --- |
| `node` | `CodeNode` |
| `depth` | `Counter` |
| `edgeKind` | `Label` |
| `risk` | `CodeRisk` |
| `riskFactors` | `Rows<Content>` |
| `lowConfidence` | `bool` |

### CodeImpactSummary

| Field | Type |
| --- | --- |
| `totalAffected` | `Counter` |
| `crossRepositoryCount` | `Counter` |
| `criticalCount` | `Counter` |
| `highCount` | `Counter` |
| `mediumCount` | `Counter` |
| `lowCount` | `Counter` |
| `affectedRepositoryIds` | `Rows<Id>` |
| `lowConfidenceCount` | `Counter` |

### CodeImpact

| Field | Type |
| --- | --- |
| `found` | `bool` |
| `path` | `?Content` · *revision 3+* |
| `language` | `?Label` · *revision 3+* |
| `languageIndexed` | `?bool` · *revision 3+* |
| `blastRadius` | `CodeRisk` |
| `changed` | `Rows<CodeAffectedNode>` |
| `affected` | `Rows<CodeAffectedNode>` |
| `crossRepository` | `Rows<CodeRepositoryLink>` |
| `summary` | `CodeImpactSummary` |
| `unmappedInboundEdges` | `?Counter` · *revision 3+* |

### CodeTraversalEntry

| Field | Type |
| --- | --- |
| `node` | `CodeNode` |
| `depth` | `Counter` |
| `parentId` | `?Id` · *revision 3+* |
| `edgeKind` | `?Label` · *revision 3+* |
| `edgeId` | `?Id` · *revision 3+* |

### CodeCallTrace

| Field | Type |
| --- | --- |
| `start` | `?CodeNode` · *revision 3+* |
| `entries` | `Rows<CodeTraversalEntry>` |
| `lowConfidenceCount` | `Counter` |
| `unmappedInboundEdges` | `?Counter` · *revision 3+* |

### CodeLineage

| Field | Type |
| --- | --- |
| `modelName` | `Content` |
| `model` | `?CodeNode` · *revision 3+* |
| `producers` | `Rows<CodeTraversalEntry>` |
| `consumers` | `Rows<CodeTraversalEntry>` |
| `crossRepository` | `Rows<CodeEdge>` |
| `relatedNodes` | `Rows<CodeNode>` |
| `lowConfidenceCount` | `Counter` |
| `unmappedInboundEdges` | `?Counter` · *revision 3+* |

### CodeRelatedNode

| Field | Type |
| --- | --- |
| `node` | `CodeNode` |
| `edgeKind` | `Label` |
| `lowConfidence` | `bool` |

### CodeRelated

| Field | Type |
| --- | --- |
| `nodes` | `Rows<CodeRelatedNode>` |
| `lowConfidenceCount` | `Counter` |
| `unmappedInboundEdges` | `?Counter` · *revision 3+* |

### CodeSemanticGroup

| Field | Type |
| --- | --- |
| `index` | `Counter` |
| `crates` | `Rows<Content>` |
| `outcome` | `Label` |
| `failureCode` | `?Label` · *revision 3+* |
| `detailCode` | `?Label` · *revision 3+* |

### CodeRustSemantic

| Field | Type |
| --- | --- |
| `status` | `Label` |
| `manifest` | `?Content` · *revision 3+* |
| `groupCount` | `?Counter` · *revision 3+* |
| `semanticGroups` | `?Counter` · *revision 3+* |
| `fallbackGroups` | `?Counter` · *revision 3+* |
| `skippedGroups` | `?Counter` · *revision 3+* |
| `treeSitterGroups` | `Rows<CodeSemanticGroup>` |

### CodeDependencies

| Field | Type |
| --- | --- |
| `repositoryId` | `Id` |
| `inbound` | `Rows<CodeRepositoryLink>` |
| `outbound` | `Rows<CodeRepositoryLink>` |
| `rustSemantic` | `CodeRustSemantic` |

### CodeSchemaProperty

| Field | Type |
| --- | --- |
| `ownerKind` | `Label` |
| `name` | `Content` |
| `description` | `Content` |

### CodeSchema

| Field | Type |
| --- | --- |
| `nodeKinds` | `Rows<Label>` |
| `edgeKinds` | `Rows<Label>` |
| `properties` | `Rows<CodeSchemaProperty>` |
| `notes` | `Rows<Content>` |
| `artifact` | `?ArtifactRef` · *revision 3+* |
| `origin` | `CodeSchemaOrigin` |
| `stamp` | `ReadStamp` |
| `unavailableReason` | `?Label` · *revision 3+* |

### CodeRepositoryStatus

| Field | Type |
| --- | --- |
| `repositoryId` | `Id` |
| `freshness` | `IndexFreshness` |
| `languages` | `Rows<LanguageCoverage>` |
| `semanticPacks` | `Rows<SemanticPackStatus>` |
| `overlays` | `Rows<OverlayStatus>` |

### CodeScopeStatus

| Field | Type |
| --- | --- |
| `stamp` | `ReadStamp` |
| `coverage` | `Coverage` |
| `current` | `bool` |
| `unavailableReason` | `?Label` · *revision 3+* |
| `repositories` | `Rows<CodeRepositoryStatus>` |

### HelpAvailability

`Available`, `Missing`, `Stale`, `Unavailable`.

### HelpSnapshot

| Field | Type |
| --- | --- |
| `appVersion` | `Label` |
| `helpRevision` | `Revision` |
| `registryRevision` | `Revision` |
| `canGenerate` | `bool` |
| `cannotGenerateReason` | `?Content` |
| `generationOperation` | `?OperationRef` |

### HelpProvenance

| Kind | Fields |
| --- | --- |
| `Bundled` | `appVersion`: `Label`<br>`contentDigest`: `Digest` |
| `Package` | `packageId`: `Id`<br>`packageVersion`: `Label`<br>`manifestDigest`: `Digest`<br>`contentDigest`: `Digest` |
| `Generated` | `appVersion`: `Label`<br>`registryRevision`: `Revision`<br>`contentDigest`: `Digest` |

### HelpCapabilityMetadata

| Field | Type |
| --- | --- |
| `operation` | `Label` |
| `mode` | `Label` |
| `owner` | `Label` |
| `authority` | `Label` |
| `effect` | `Label` |
| `schemaRevision` | `Revision` |
| `inputType` | `Label` |
| `resultType` | `Label` |
| `inputSchemaDigest` | `Digest` |
| `resultSchemaDigest` | `Digest` |
| `available` | `bool` |
| `unavailableReason` | `?Content` |

### HelpTopicSummary

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `version` | `Label` |
| `title` | `Label` |
| `content` | `?ArtifactRef` |
| `relatedCapabilityIds` | `Items<Id>` |
| `availability` | `HelpAvailability` |
| `reason` | `?Content` |
| `provenance` | `?HelpProvenance` |
| `capabilities` | `Rows<HelpCapabilityMetadata>` |
| `relatedCapabilities` | `Rows<Label>` |

### HelpPassage

| Field | Type |
| --- | --- |
| `text` | `Content` |
| `offset` | `Counter` |
| `nextCursor` | `?Cursor` |
| `hasMore` | `bool` |

### HelpReadView

| Kind | Fields |
| --- | --- |
| `Available` | `topic`: `HelpTopicSummary`<br>`passage`: `HelpPassage`<br>`snapshot`: `HelpSnapshot` |
| `Unavailable` | `topicId`: `Id`<br>`requestedVersion`: `Label`<br>`availability`: `HelpAvailability`<br>`reason`: `Content`<br>`currentVersion`: `?Label`<br>`snapshot`: `HelpSnapshot` |

### HelpTopicPage

| Field | Type |
| --- | --- |
| `items` | `Rows<HelpTopicSummary>` |
| `nextCursor` | `?Cursor` |
| `hasMore` | `bool` |
| `availability` | `HelpAvailability` |
| `reason` | `?Content` |
| `snapshot` | `HelpSnapshot` |

### HelpReadResult

Before revision 3: exact legacy `HelpTopic`. Revision 3 and later: `HelpReadView`. Available Help backed by real published artifact references projects to its legacy topic/page; unavailable or inline-only views never fabricate an artifact.

### HelpTopicPageResult

Before revision 3: exact legacy `Page<HelpTopic>`. Revision 3 and later: `HelpTopicPage`. Available Help backed by real published artifact references projects to its legacy topic/page; unavailable or inline-only views never fabricate an artifact.

### SkillResource

| Field | Type |
| --- | --- |
| `path` | `RelativePath` |
| `artifact` | `ArtifactRef` |
| `executable` | `bool` |

### SkillResourcePage

| Field | Type |
| --- | --- |
| `items` | `Rows<SkillResource>` |
| `nextCursor` | `?Cursor` |
| `hasMore` | `bool` |

### SkillResourcePageResult

Before revision 3: exact legacy `Page<ArtifactRef>`. Revision 3 and later: `SkillResourcePage`. Each item projects to its `artifact` member, keeping item order and the continuation.

### CodeSchemaOrigin

`Declared`, `Observed`.

### CodeOverviewTotals

| Field | Type |
| --- | --- |
| `nodeCount` | `Counter` |
| `edgeCount` | `Counter` |

### CodeUnavailableRepository

| Field | Type |
| --- | --- |
| `repositoryId` | `Id` |
| `reason` | `Label` |

### CodeReadCoverage

| Field | Type |
| --- | --- |
| `coverage` | `Coverage` |
| `unavailableRepositories` | `Rows<CodeUnavailableRepository>` |

### CodeNodeReference

| Field | Type |
| --- | --- |
| `repositoryId` | `Id` |
| `viewId` | `Id` |
| `unitKey` | `GraphUnitKey` |
| `nodeId` | `Id` |

### CodeModuleIdentity

| Field | Type |
| --- | --- |
| `repositoryId` | `Id` |
| `moduleName` | `Content` |
| `indexedNode` | `?CodeNodeReference` · *revision 3+* |

### CodeModuleAnalysisState

`Recorded`, `NotAnalyzed`, `Unavailable`.

### CodeModuleDrilldown

| Field | Type |
| --- | --- |
| `nodeKind` | `Label` |
| `count` | `?Counter` · *revision 3+* |
| `nodes` | `Rows<CodeNodeReference>` |
| `hasMore` | `bool` |
| `nextCursor` | `?Cursor` · *revision 3+* |

### CodeModuleEndpoint

| Field | Type |
| --- | --- |
| `route` | `Content` |
| `httpMethod` | `Label` |
| `description` | `Content` |
| `requestModel` | `?Content` · *revision 3+* |
| `responseModel` | `?Content` · *revision 3+* |

### CodeModuleService

| Field | Type |
| --- | --- |
| `name` | `Content` |
| `description` | `Content` |
| `interfaceName` | `?Content` · *revision 3+* |
| `lifetime` | `Label` |

### CodeModuleProgramTotals

| Field | Type |
| --- | --- |
| `endpointCount` | `Counter` |
| `serviceCount` | `Counter` |
| `tableCount` | `Counter` |

### CodeRecordedModuleAnalysis

| Field | Type |
| --- | --- |
| `summary` | `Content` |
| `confidence` | `Label` |
| `endpoints` | `Rows<CodeModuleEndpoint>` |
| `services` | `Rows<CodeModuleService>` |
| `externalDependencies` | `Rows<Content>` |
| `databaseTables` | `Rows<Content>` |
| `modelUsed` | `?Content` · *revision 3+* |
| `updatedAtMs` | `Counter` |
| `sourceHash` | `?Content` · *revision 3+* |
| `sourceRevision` | `?Content` · *revision 3+* |
| `sourceViewId` | `?Id` · *revision 3+* |
| `programTotals` | `?CodeModuleProgramTotals` · *revision 3+* |

### CodeModuleAnalysis

| Field | Type |
| --- | --- |
| `module` | `CodeModuleIdentity` |
| `state` | `CodeModuleAnalysisState` |
| `reason` | `?Label` · *revision 3+* |
| `observedNodeCounts` | `Rows<CodeCount>` |
| `observedCoverage` | `Coverage` |
| `endpoints` | `CodeModuleDrilldown` |
| `services` | `CodeModuleDrilldown` |
| `tables` | `CodeModuleDrilldown` |
| `recorded` | `?CodeRecordedModuleAnalysis` · *revision 3+* |

### ConventionLifecycle

`Active`, `Retired`, `Deleted`.

### ConventionFormat

`Markdown`, `Raw`, `Manifest`, `SectionPath`, `Resource`.

### ConventionAvailability

`Available`, `Missing`, `Unavailable`.

### ConventionIndexPhase

`NotIndexed`, `Queued`, `Indexing`, `Ready`, `LexicalOnly`, `Stale`, `Failed`, `Cancelled`.

### ConventionRetrievalMode

`Lexical`, `Hybrid`, `Unavailable`.

### ConventionProvenance

| Kind | Fields |
| --- | --- |
| `Authored` | `actorId`: `ActorId` |
| `Imported` | `actorId`: `ActorId`<br>`source`: `ArtifactRef`<br>`schema`: `SchemaRef`<br>`importedAtMs`: `Counter` |

### ConventionIndexStatus

| Field | Type |
| --- | --- |
| `status` | `ConventionIndexPhase` |
| `generationId` | `?Id` |
| `sourceRevision` | `?Revision` |
| `sourceDigest` | `?Digest` |
| `embeddingSpace` | `?Content` |
| `indexedChunks` | `?Counter` |
| `operation` | `?OperationRef` |
| `reason` | `?Content` |

### ConventionRecord

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |
| `scope` | `DataScope` |
| `slug` | `GraphText` |
| `title` | `GraphText` |
| `parentId` | `?Id` |
| `sortOrder` | `SignedCounter` |
| `lifecycle` | `ConventionLifecycle` |
| `content` | `?ArtifactRef` |
| `rawContent` | `?ArtifactRef` |
| `applicability` | `Items<Label>` |
| `provenance` | `ConventionProvenance` |
| `authorId` | `ActorId` |
| `createdAtMs` | `Counter` |
| `updatedAtMs` | `Counter` |
| `legacyApproved` | `bool` |
| `index` | `ConventionIndexStatus` |

### ConventionResourceRecord

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |
| `conventionId` | `Id` |
| `conventionRevision` | `Revision` |
| `scope` | `DataScope` |
| `name` | `Content` |
| `lifecycle` | `ConventionLifecycle` |
| `content` | `ArtifactRef` |
| `applicability` | `Items<Label>` |
| `authorId` | `ActorId` |
| `createdAtMs` | `Counter` |
| `deletedAtMs` | `?Counter` |
| `mediaType` | `GraphText` |

### ConventionPassage

| Field | Type |
| --- | --- |
| `text` | `GraphText` |
| `offset` | `Counter` |
| `nextCursor` | `?Cursor` |
| `hasMore` | `bool` |

### ConventionReadView

| Field | Type |
| --- | --- |
| `convention` | `ConventionRecord` |
| `format` | `ConventionFormat` |
| `passage` | `?ConventionPassage` |
| `availability` | `ConventionAvailability` |
| `reason` | `?Content` |
| `manifestSchema` | `SchemaRef` |

### ConventionPage

| Field | Type |
| --- | --- |
| `items` | `Rows<ConventionRecord>` |
| `nextCursor` | `?Cursor` |
| `hasMore` | `bool` |
| `scopeRevision` | `Revision` |
| `manifestSchema` | `SchemaRef` |
| `sourceScopeRevision` | `?Revision` · *revision 4+* |

### ConventionResourcePage

| Field | Type |
| --- | --- |
| `items` | `Rows<ConventionResourceRecord>` |
| `nextCursor` | `?Cursor` |
| `hasMore` | `bool` |
| `scopeRevision` | `Revision` |

### ConventionRetrieval

| Field | Type |
| --- | --- |
| `mode` | `ConventionRetrievalMode` |
| `embeddingSpace` | `?Content` |
| `reason` | `?Content` |
| `gaps` | `Items<Content>` |
| `moreGaps` | `bool` |
| `embeddingRequestId` | `?Id` · *revision 3+* |
| `embeddingOperation` | `?OperationRef` · *revision 3+* |

### ConventionSearchHit

| Field | Type |
| --- | --- |
| `convention` | `ConventionRecord` |
| `chunkId` | `Id` |
| `chunkIndex` | `Counter` |
| `sectionPath` | `ConventionSectionPath` |
| `excerpt` | `GraphText` |
| `score` | `Finite` |
| `indexedPath` | `ConventionIndexedPath` |

### ConventionSearchPage

| Field | Type |
| --- | --- |
| `items` | `Rows<ConventionSearchHit>` |
| `nextCursor` | `?Cursor` |
| `hasMore` | `bool` |
| `scopeRevision` | `Revision` |
| `retrieval` | `ConventionRetrieval` |
| `sourceScopeRevision` | `?Revision` · *revision 4+* |

### ConventionMutation

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |
| `changed` | `bool` |
| `convention` | `?ConventionRecord` |
| `resource` | `?ConventionResourceRecord` |
| `operation` | `?ConventionOperationStatus` |

### ConventionParentChange

| Kind | Fields |
| --- | --- |
| `Root` | No caller fields |
| `Child` | `parentId`: `Id` |

### ConventionRawChange

| Kind | Fields |
| --- | --- |
| `Set` | `content`: `ArtifactRef` |
| `Remove` | No caller fields |

### ConventionResourceChange

| Kind | Fields |
| --- | --- |
| `Attach` | `name`: `Content`<br>`content`: `ArtifactRef`<br>`mediaType`: `?GraphText` |
| `Update` | `resourceId`: `Id`<br>`expectedRevision`: `Revision`<br>`name`: `?Content`<br>`content`: `?ArtifactRef`<br>`lifecycle`: `?ConventionLifecycle`<br>`mediaType`: `?GraphText` |

### ConventionRecordResult

Before revision 3: exact legacy `InstructionRecord`. Revision 3 and later: `ConventionRecord`. Successful selection outcomes project to the legacy claim; an outcome without a claim cannot be represented by a fabricated legacy record.

### ConventionReadResult

Before revision 3: exact legacy `InstructionRecord`. Revision 3 and later: `ConventionReadOutcome`. Successful selection outcomes project to the legacy claim; an outcome without a claim cannot be represented by a fabricated legacy record.

### ConventionPageResult

Before revision 3: exact legacy `Page<InstructionRecord>`. Revision 3 and later: `ConventionPage`. Successful selection outcomes project to the legacy claim; an outcome without a claim cannot be represented by a fabricated legacy record.

### ConventionResourcePageResult

Before revision 3: exact legacy `Page<InstructionRecord>`. Revision 3 and later: `ConventionResourcesView`. Successful selection outcomes project to the legacy claim; an outcome without a claim cannot be represented by a fabricated legacy record.

### ConventionSearchPageResult

Before revision 3: exact legacy `Page<InstructionRecord>`. Revision 3 and later: `ConventionSearchPage`. Successful selection outcomes project to the legacy claim; an outcome without a claim cannot be represented by a fabricated legacy record.

### ConventionMutationResult

Before revision 3: exact legacy `MutationSummary`. Revision 3 and later: `ConventionMutation`. Successful selection outcomes project to the legacy claim; an outcome without a claim cannot be represented by a fabricated legacy record.

### ConventionSectionPath

| Field | Type |
| --- | --- |
| `text` | `?Content` |
| `source` | `?ConventionPathSource` |

### ConventionIndexedPath

| Field | Type |
| --- | --- |
| `generationId` | `Id` |
| `chunkId` | `Id` |

### ConventionOperationKind

`Import`, `Index`.

### ConventionOperationPhase

`Queued`, `Preparing`, `Publishing`, `Completed`, `Failed`, `Cancelled`, `Unknown`.

### ConventionOperationStatus

| Field | Type |
| --- | --- |
| `operation` | `OperationRef` |
| `revision` | `Revision` |
| `kind` | `ConventionOperationKind` |
| `scope` | `DataScope` |
| `phase` | `ConventionOperationPhase` |
| `processedItems` | `Counter` |
| `totalItems` | `?Counter` |
| `conventionId` | `?Id` |
| `canCancel` | `bool` |
| `cancelRequested` | `bool` |
| `reason` | `?Content` |

### ConventionReadOutcome

| Kind | Fields |
| --- | --- |
| `Document` | `view`: `ConventionReadView` |
| `Operation` | `status`: `ConventionOperationStatus` |
| `Resource` | `convention`: `ConventionRecord`<br>`resource`: `ConventionResourceRecord`<br>`passage`: `ConventionBinaryPassage` |

### ConventionBinaryPassage

| Field | Type |
| --- | --- |
| `base64` | `Content` |
| `firstByte` | `Counter` |
| `byteLength` | `Counter` |
| `nextCursor` | `?Cursor` |
| `hasMore` | `bool` |

### ConventionOrder

`Title`, `Organization`.

### EmbeddingDimensionMode

`Native`, `Parameter`.

### EmbeddingMetric

`L2`, `Cosine`.

### EmbeddingSpaceStatus

`Unqualified`, `Qualifying`, `Qualified`, `Failed`, `Unknown`, `Cancelled`, `Stale`, `Unavailable`.

### EmbeddingSpaceRecord

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |
| `name` | `Label` |
| `connectionId` | `Id` |
| `accountRevision` | `Revision` |
| `upstreamModelId` | `Text` |
| `dimensions` | `PositiveCounter` |
| `dimensionMode` | `EmbeddingDimensionMode` |
| `metric` | `EmbeddingMetric` |
| `modelDigest` | `Digest` |
| `configurationDigest` | `Digest` |
| `status` | `EmbeddingSpaceStatus` |
| `reason` | `?Content` |
| `qualificationOperation` | `?OperationRef` |
| `qualificationRequestId` | `?Id` |
| `qualificationAttemptId` | `?Id` |
| `resultArtifact` | `?ArtifactRef` |
| `createdAtMs` | `Counter` |
| `updatedAtMs` | `Counter` |
| `spaceId` | `Id` |
| `canQualify` | `bool` |
| `pricingModelId` | `?Id` · *revision 3+* |

### EmbeddingSpacePage

| Field | Type |
| --- | --- |
| `items` | `Rows<EmbeddingSpaceRecord>` |
| `nextCursor` | `?Cursor` |
| `hasMore` | `bool` |
| `selectionRevision` | `Revision` |
| `selectedSpaceId` | `?Id` |
| `selectedCandidateId` | `?Id` |
| `qualificationAvailable` | `bool` |
| `availabilityReason` | `?Text` |

### ConventionHeadingSpan

| Field | Type |
| --- | --- |
| `level` | `Counter` |
| `firstByte` | `Counter` |
| `byteLength` | `Counter` |

### ConventionPathSource

| Field | Type |
| --- | --- |
| `artifact` | `ArtifactRef` |
| `conventionRevision` | `Revision` |
| `headings` | `Items<ConventionHeadingSpan>` |

### ConventionResourcesSelection

| Kind | Fields |
| --- | --- |
| `Catalog` | No caller fields |
| `Document` | `rootSlug`: `GraphText`<br>`cursor`: `?Cursor`<br>`maxChars`: `?Counter` |
| `Attachments` | `conventionId`: `Id`<br>`conventionRevision`: `?Revision`<br>`lifecycles`: `?Items<ConventionLifecycle>` |

### ConventionResourcesView

| Kind | Fields |
| --- | --- |
| `Catalog` | `page`: `ConventionPage` |
| `Document` | `view`: `ConventionReadView` |
| `Attachments` | `page`: `ConventionResourcePage` |

### SchemaAuthMode

`File`, `Password`.

### SchemaTlsMode

`VerifyFull`, `VerifyCa`, `LoopbackPlaintext`.

### SchemaSourceAction

`Save`, `Remove`.

### SchemaExposureMode

`Hidden`, `SchemaOnly`, `ReadOnly`, `ReadWrite`.

### SchemaProjectAccess

| Field | Type |
| --- | --- |
| `projectId` | `Id` |
| `metadataEnabled` | `bool` |
| `dataReadEnabled` | `bool` |
| `dataWriteEnabled` | `bool` |

### SchemaAdapterProfile

| Field | Type |
| --- | --- |
| `driver` | `Label` |
| `serverVersion` | `Label` |
| `authentication` | `Label` |
| `tls` | `Label` |
| `readOnlyBoundary` | `Text` |
| `supportedMetadata` | `Items<MetadataObjectKind>` |
| `unsupportedMetadata` | `Items<MetadataObjectKind>` |
| `limitations` | `Items<Text>` |

### SchemaParameter

| Field | Type |
| --- | --- |
| `name` | `Label` |
| `ordinal` | `Counter` |
| `mode` | `Label` |
| `dataType` | `Text` |
| `nullable` | `bool` |

### SchemaObjectMetadata

| Field | Type |
| --- | --- |
| `name` | `Label` |
| `catalog` | `Label` |
| `schema` | `?Label` |
| `comment` | `?Content` |
| `dataType` | `?Text` |
| `ordinal` | `?Counter` |
| `nullable` | `?bool` |
| `primaryKey` | `?bool` |
| `defaultValue` | `?DefaultValueText` |
| `columnKey` | `?Label` |
| `extra` | `?Text` |
| `unique` | `?bool` |
| `indexType` | `?Label` |
| `columnNames` | `Items<Label>` |
| `constraintType` | `?Label` |
| `referencedTable` | `?Text` |
| `referencedColumns` | `Items<Label>` |
| `checkClause` | `?Content` |
| `routineType` | `?Label` |
| `parameters` | `Items<SchemaParameter>` |
| `definitionSql` | `?Content` |

### PurgePhase

`Prepared`, `RemovingBytes`, `Held`, `Complete`, `Superseded`.

### PurgeDisposition

`Remove`, `Scrub`, `Keep`.

### PurgeEntryKind

`RecordClass`, `ManagedFile`, `SharedKeeper`.

### PurgedDecisionKind

`Applied`, `Accepted`, `NoChange`, `Refused`.

### PurgedReceiptOutcome

| Field | Type |
| --- | --- |
| `commandId` | `CommandId` |
| `committedSequence` | `Revision` |
| `acceptedAtMs` | `Counter` |
| `requestDigest` | `Digest` |
| `operationId` | `?OperationId` |
| `originalDecision` | `PurgedDecisionKind` |
| `originalFaultCode` | `?DomainErrorCode` |
| `purgeId` | `Id` |

### ProjectPurgeManifest

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `projectId` | `ProjectId` |
| `revision` | `Revision` |
| `projectRevision` | `Revision` |
| `digest` | `Digest` |
| `phase` | `PurgePhase` |
| `recordCount` | `Counter` |
| `managedByteCount` | `Counter` |
| `keptRecordCount` | `Counter` |
| `keptByteCount` | `Counter` |
| `pendingEffects` | `Counter` |
| `createdAtMs` | `Counter` |
| `operationId` | `?OperationId` |
| `errorCode` | `?Label` |

### ProjectPurgeEntry

| Field | Type |
| --- | --- |
| `id` | `Digest` |
| `kind` | `PurgeEntryKind` |
| `recordClass` | `Label` |
| `disposition` | `PurgeDisposition` |
| `recordCount` | `Counter` |
| `byteCount` | `Counter` |
| `reason` | `Label` |
| `relativePath` | `?Text` |

### ProjectPurgeManifestPage

| Field | Type |
| --- | --- |
| `manifest` | `ProjectPurgeManifest` |
| `entries` | `ProjectPurgeEntryPage` |

### ProjectPurgeEntryPage

| Field | Type |
| --- | --- |
| `items` | `Items<ProjectPurgeEntry>` |
| `hasMore` | `bool` |
| `nextCursor` | `?Cursor` |

### DesktopTargetAction

| Kind | Fields |
| --- | --- |
| `Invoke` | `action`: `Label` |
| `SetValue` | `value`: `Content` |
| `Focus` | No caller fields |

### DesktopAccessibilityNode

| Field | Type |
| --- | --- |
| `targetId` | `Label` |
| `parentId` | `?Label` |
| `role` | `Label` |
| `name` | `Label` |
| `description` | `?Text` |
| `enabled` | `bool` |
| `actions` | `Items<Label>` |

### DesktopAccessibilitySnapshot

| Field | Type |
| --- | --- |
| `revision` | `Label` |
| `platform` | `Label` |
| `nodes` | `Rows<DesktopAccessibilityNode>` |
| `truncated` | `bool` |

### WatcherState

`Active`, `Stopping`, `Settled`, `Cancelled`.

### WatchSourceKind

`Process`, `Probe`, `Timer`, `File`, `GitHub`, `AttachedProcess`, `Assignment`.

### WatchAssignmentSource

| Field | Type |
| --- | --- |
| `assignmentId` | `AssignmentId` |
| `sessionId` | `Id` |

### WatchAttachedProcess

| Field | Type |
| --- | --- |
| `pid` | `u32` |
| `birthToken` | `Label` |

### WatchGithubTarget

| Field | Type |
| --- | --- |
| `repositoryId` | `Id` |
| `workflowRunId` | `?Counter` |
| `pullRequestNumber` | `?Counter` |

### WatchOutcomeKind

`Succeeded`, `Failed`, `Cancelled`, `TimedOut`, `Interrupted`, `Lost`, `Uncertain`, `Exited`.

### WatchOutcome

| Field | Type |
| --- | --- |
| `kind` | `WatchOutcomeKind` |
| `exitCode` | `?i32` |
| `signal` | `?i32` |
| `detail` | `?Text` |

### WatchProcessSource

| Field | Type |
| --- | --- |
| `processId` | `Id` |
| `executableRef` | `Id` |

### WatchProbeCondition

| Field | Type |
| --- | --- |
| `exitCode` | `?i32` |
| `outputPattern` | `?Text` |

### WatchProbe

| Field | Type |
| --- | --- |
| `process` | `ProcessSpec` |
| `intervalMs` | `Counter` |
| `condition` | `WatchProbeCondition` |

### WatchTimer

| Field | Type |
| --- | --- |
| `atMs` | `?Counter` |
| `afterMs` | `?Counter` |

### WatchFile

| Field | Type |
| --- | --- |
| `path` | `RegisteredPath` |

### WatchMatch

| Field | Type |
| --- | --- |
| `pattern` | `Text` |
| `each` | `bool` |
| `minIntervalMs` | `?Counter` |

### WatchProbeStatus

| Field | Type |
| --- | --- |
| `intervalMs` | `Counter` |
| `runs` | `Counter` |
| `nextRunAtMs` | `?Counter` |

### WatchDeliveryState

`Pending`, `Delivered`, `Acknowledged`.

### WatchEvent

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `state` | `WatchDeliveryState` |
| `createdAtMs` | `Counter` |
| `deliveredAtMs` | `?Counter` |
| `acknowledgedAtMs` | `?Counter` |

### WatcherPage

| Field | Type |
| --- | --- |
| `items` | `Rows<WatcherRecord>` |
| `nextCursor` | `?Cursor` |

### WatchOwner

| Field | Type |
| --- | --- |
| `agentId` | `ActorId` |
| `workId` | `?RootId` |
| `workTitle` | `?Text` |
| `featureId` | `?RootId` |
| `featureTitle` | `?Text` |
| `assignmentId` | `?AssignmentId` |

### WatcherRecord

| Field | Type |
| --- | --- |
| `id` | `Id` |
| `revision` | `Revision` |
| `state` | `WatcherState` |
| `sourceKind` | `WatchSourceKind` |
| `process` | `?WatchProcessSource` |
| `github` | `?WatchGithubTarget` · *revision 9+* |
| `probe` | `?WatchProbeStatus` |
| `dueAtMs` | `?Counter` |
| `expiresAtMs` | `?Counter` |
| `matches` | `?Counter` |
| `sessionId` | `Id` |
| `projectId` | `?ProjectId` |
| `owner` | `?WatchOwner` |
| `createdAtMs` | `Counter` |
| `settledAtMs` | `?Counter` |
| `elapsedMs` | `Counter` |
| `lastPolledAtMs` | `?Counter` |
| `outcome` | `?WatchOutcome` |
| `durationMs` | `?Counter` |
| `outputTail` | `?Content` |
| `outputTruncated` | `bool` |
| `stopRequested` | `bool` |
| `event` | `?WatchEvent` |
| `attachedPid` | `?u32` · *revision 18+* |
| `assignment` | `?WatchAssignmentSource` · *revision 18+* |

## Machine sources

- [Input/result/mode/authority/effect/recovery bindings](contracts/family-coverage.json)
- [Schema manifest](contracts/manifest.json)
- [Native/domain schema verification](validation/domain-contracts/schema-model-results.json)
- [Frozen source bindings](validation/domain-contracts/source-binding-results.json)
- [Local implementation ownership](implementation-plan.json)
