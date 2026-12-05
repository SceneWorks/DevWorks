//! `*.draft`, `*.propose`, `*.rollback` (activation) and `skills.set_enabled`.
use super::approval::{self, binding_matches};
use super::scan::{self, valid_name};
use super::sync::{RecordedRevision, StagedCapture, new_role_item, record_capture};
use super::{
    InstructionService, config_scope, denied, draft_confinement, event, event_in, invalid,
    item_visible, kind_of, not_found_failure, provenance, record, record_with_approval, refusal,
    require_author, require_human, stale, target_kind, visible_current, visible_item,
    visible_latest, visible_revision,
};
use crate::context::{InvocationContext, PrincipalKind};
use crate::fingerprint::sha256_hex;
use crate::gateway::AdmittedCommand;
use crate::operations::{OperationInput, roles as role_ops, skills as skill_ops};
use crate::ports::indexing::SourceFault;
use crate::ports::storage::{
    ConfigScope, InstructionFilter, InstructionKind, InstructionOrigin, InstructionRevisionState,
    StorageError, StoredInstructionItem, StoredInstructionRevision, WriteTransaction,
};
use crate::ports::{IdKind, Preparation, Prepared};
use crate::protocol::data::DataScope;
use crate::protocol::provider::ArtifactRef;
use crate::protocol::records::{InstructionRecord, ProposalRecord};
use crate::protocol::results::{DomainCommandReply, DomainDecision, OperationResult};
use crate::protocol::support::Label;
use crate::protocol::{DomainErrorCode, Id, Revision};
use crate::services::kernel::{Failure, Refusal};
use crate::settings::catalog::AgentRole;
use serde_json::{Value, json};
use std::sync::Arc;

pub(crate) struct PreparedRefusal(pub Refusal);

/// A draft's validated text, staged as a host copy the instruction owns.
pub(crate) struct PreparedDraft {
    text: String,
    upload: Option<ArtifactRef>,
    staged: Arc<StagedCapture>,
}
/// The saved activation a proposal of `revision` asks a person to approve, and its decoding.
fn proposal_request(
    item: &StoredInstructionItem,
    revision: &StoredInstructionRevision,
    proposal_id: &Id,
    token: i64,
) -> Result<(Value, crate::admission::DecodedRequest), Failure> {
    let args = json!({
        id_field(item.kind): item.id.as_str(),
        "expectedRevision": token.to_string(),
        "targetRevision": revision.revision.to_string(),
        "proposalId": proposal_id.as_str(),
    });
    let request = crate::services::approvals::requests::decode(
        activation_operation(item.kind),
        activation_revision(item),
        &args,
        true,
    )
    .map_err(|_| invalid("saved_activation"))?;
    Ok((args, request))
}

/// A proposal's identity chosen before its unit of work, and the published evidence of its
/// review when the review is too large to store inline (the generic proposal path seals such
/// reviews the same way).
pub(crate) struct PreparedProposal {
    proposal_id: Id,
    evidence: Option<ArtifactRef>,
}
/// The target text of an activation: for the role settings mirror, and, when the target is a
/// confined draft, a copy staged for release to the item's scope.
pub(crate) struct PreparedActivation {
    text: Option<String>,
    release: Option<Arc<StagedCapture>>,
}
impl PreparedActivation {
    /// The release copy of a confined draft and nothing to mirror.
    pub(crate) fn release(staged: Arc<StagedCapture>) -> Self {
        Self {
            text: None,
            release: Some(staged),
        }
    }
}

impl InstructionService {
    pub(crate) fn prepare_draft(
        &self,
        ctx: &InvocationContext,
        env: &Preparation<'_>,
        content: &ArtifactRef,
    ) -> Result<Option<Prepared>, Failure> {
        if content.byte_length.get() as u64 > super::MAX_TEXT_BYTES {
            return Err(invalid("instruction_content"));
        }
        let artifacts = self.artifacts.clone();
        let lease = env.read(|read| {
            Ok(artifacts.resolve_visible_upload(read, ctx, content, "instruction_content"))
        })??;
        let mut stopped = || env.stopped(self.clock.now_ms().get());
        let bytes = lease
            .read_range_controlled(0, super::MAX_TEXT_BYTES as usize + 1, &mut stopped)
            .map_err(|_| {
                refusal(
                    DomainErrorCode::NotFound,
                    "instruction_content",
                    Some(&content.artifact_id),
                )
            })?;
        if bytes.len() as u64 > super::MAX_TEXT_BYTES || sha256_hex(&bytes) != content.sha256.0 {
            return Err(invalid("instruction_content"));
        }
        let text = String::from_utf8(bytes).map_err(|_| invalid("instruction_content"))?;
        self.stage_draft_text(text, Some(content.clone()))
    }

    pub(crate) fn stage_draft_text(
        &self,
        text: String,
        upload: Option<ArtifactRef>,
    ) -> Result<Option<Prepared>, Failure> {
        // Retained prompt-editor rule: instruction text is required.
        if text.trim().is_empty() || text.len() as u64 > super::MAX_TEXT_BYTES {
            return Err(invalid("instruction_content"));
        }
        let capture = super::sync::Capture::text(&text);
        let staged = self.stage_capture(
            &capture,
            json!({"kind": "InstructionDraft", "upload": upload}),
        )?;
        Ok(Some(Prepared::new(PreparedDraft {
            text,
            upload,
            staged: Arc::new(staged),
        })))
    }

    /// Builds the review a proposal of revision `target` stages and, when it exceeds the inline
    /// limit, publishes it as owner review evidence first. The unit of work rebuilds the same
    /// review and seals it against that evidence; a review that changed in between is refused
    /// as a changed source.
    pub(crate) fn prepare_proposal(
        &self,
        ctx: &InvocationContext,
        env: &Preparation<'_>,
        id: &Id,
        target: i64,
        schema: u32,
    ) -> Result<Option<Prepared>, Failure> {
        let proposal_id = self.ids.next_id(IdKind::Operation);
        let reviewed = env.read(|read| {
            Ok((|| -> Result<_, Failure> {
                let item = match read.instructions().instruction_item(id)? {
                    Some(item) if item_visible(ctx, &item) => item,
                    _ => return Ok(None),
                };
                super::package_suites::require_schema(&item, schema)?;
                let Ok(revision) = visible_revision(read.instructions(), ctx, &item, target) else {
                    return Ok(None);
                };
                super::package_suites::require_current(
                    read.packages(),
                    ctx,
                    &item,
                    &revision,
                    schema,
                )?;
                let token =
                    approval::expected_revision(read.instructions(), ctx, &item, &revision)?;
                let shadows = approval::shadowed_workspace_skill(read.instructions(), &item)?;
                Ok(Some((item, revision, token, shadows)))
            })())
        })??;
        let mut evidence = None;
        if let Some((item, revision, token, shadows)) = reviewed {
            let (_, request) = proposal_request(&item, &revision, &proposal_id, token)?;
            let preview =
                approval::preview(&item, &revision, &proposal_id, token, shadows.as_deref());
            if crate::services::approvals::review_evidence::needed(&preview) {
                let document = crate::services::approvals::review_evidence::document(&preview);
                evidence = Some(
                    crate::services::approvals::owner_preview::publish_review_evidence(
                        &self.artifacts,
                        &*self.store,
                        ctx,
                        env,
                        &request,
                        (
                            "SavedOperationReviewEvidence",
                            "Complete saved-operation owner review",
                        ),
                        &document,
                    )?,
                );
            }
        }
        Ok(Some(Prepared::new(PreparedProposal {
            proposal_id,
            evidence,
        })))
    }

    pub(crate) fn prepare_activation(
        &self,
        ctx: &InvocationContext,
        env: &Preparation<'_>,
        id: &Id,
        target: i64,
    ) -> Result<Option<Prepared>, Failure> {
        let revision = env.read(|read| {
            Ok((|| -> Result<_, StorageError> {
                let item = match read.instructions().instruction_item(id)? {
                    Some(item) if item_visible(ctx, &item) => item,
                    _ => return Ok(None),
                };
                Ok(read
                    .instructions()
                    .instruction_revision(id, target)?
                    .filter(|r| super::revision_visible(ctx, r))
                    .map(|r| (item.kind, r)))
            })())
        })??;
        let Some((kind, r)) = revision else {
            return Ok(Some(Prepared::new(PreparedActivation {
                text: None,
                release: None,
            })));
        };
        if kind != InstructionKind::Role && r.confined_project.is_none() {
            return Ok(Some(Prepared::new(PreparedActivation {
                text: None,
                release: None,
            })));
        }
        // A confined suite draft carries files of its own: all of them are released.
        if kind == InstructionKind::Suite {
            return Ok(Some(Prepared::new(self.prepare_suite_release(id, &r)?)));
        }
        let text = String::from_utf8(self.artifact_bytes(&r.content)?)
            .map_err(|_| invalid("instruction_content"))?;
        // A confined draft's content is readable in its project only; activating it publishes
        // the same bytes at the item's scope.
        let release = match &r.confined_project {
            Some(_) => Some(Arc::new(self.stage_capture(
                &super::sync::Capture::text(&text),
                json!({"kind": "InstructionRelease", "instructionId": id.as_str(), "revision": target}),
            )?)),
            None => None,
        };
        Ok(Some(Prepared::new(PreparedActivation {
            text: Some(text),
            release,
        })))
    }

    /// After the outcome: release a draft copy that was not recorded, and write an activated
    /// harness skill into its directory (a failure is repaired by the next sync).
    pub(crate) fn settle_command(
        &self,
        prepared: Option<&Prepared>,
        reply: Option<&DomainCommandReply>,
        _env: &Preparation<'_>,
    ) {
        let applied = applied_record(reply);
        if let Some(draft) = prepared.and_then(|p| p.get::<PreparedDraft>()) {
            let committed = applied
                .as_ref()
                .is_some_and(|r| r.content.sha256.0 == draft.staged.instruction.digest);
            self.settle_capture(&draft.staged, committed);
        }
        if let Some(staged) = prepared
            .and_then(|p| p.get::<PreparedActivation>())
            .and_then(|a| a.release.as_ref())
        {
            let committed = applied
                .as_ref()
                .is_some_and(|r| r.content.sha256.0 == staged.instruction.digest)
                || super::suite_ops::suite_reply(reply, "Applied")
                    .is_some_and(|r| r.documentation.sha256.0 == staged.instruction.digest);
            self.settle_capture(staged, committed);
        }
        // A save or restore that changed nothing still recreates a deleted directory.
        if let Some(record) = applied.or_else(|| unchanged_record(reply))
            && record.approved
            && record
                .source_path
                .as_ref()
                .is_some_and(|p| p.root_id.as_str() == super::HARNESS_ROOT_ID)
        {
            let item =
                crate::ports::storage::read_snapshot(&*self.store, &Default::default(), |read| {
                    read.instructions().instruction_item(&record.id)
                });
            if let Ok(Some(item)) = item
                && item.active_revision == Some(record.revision.get())
            {
                let _ = self.materialize(&item);
            }
        }
    }

    pub(crate) fn decide_command(
        &self,
        ctx: &InvocationContext,
        command: &AdmittedCommand,
        tx: &mut dyn WriteTransaction,
    ) -> Result<DomainDecision, Failure> {
        let kind = kind_of(command.input()).ok_or_else(|| invalid("instruction_operation"))?;
        match command.input() {
            OperationInput::Skills(skill_ops::Input::Draft(i)) => {
                let draft = Draft {
                    scope: &i.scope,
                    instruction_id: i.instruction_id.as_ref(),
                    expected: i.expected_revision.as_ref(),
                    name: &i.name,
                    rationale: i.rationale.as_ref(),
                    lessons: i.lesson_ids.as_ref(),
                    confined: None,
                };
                self.draft(ctx, command, tx, kind, draft)
            }
            OperationInput::Roles(role_ops::Input::Draft(i)) => {
                let draft = Draft {
                    scope: &i.scope,
                    instruction_id: i.instruction_id.as_ref(),
                    expected: i.expected_revision.as_ref(),
                    name: &i.name,
                    rationale: i.rationale.as_ref(),
                    lessons: i.lesson_ids.as_ref(),
                    confined: None,
                };
                self.draft(ctx, command, tx, kind, draft)
            }
            OperationInput::Skills(skill_ops::Input::Propose(i)) => self.propose(
                ctx,
                tx,
                command,
                kind,
                &i.instruction_id,
                i.expected_revision.get(),
                &i.content_digest.0,
            ),
            OperationInput::Roles(role_ops::Input::Propose(i)) => self.propose(
                ctx,
                tx,
                command,
                kind,
                &i.instruction_id,
                i.expected_revision.get(),
                &i.content_digest.0,
            ),
            OperationInput::Skills(skill_ops::Input::Rollback(i)) => {
                let a = Activation {
                    id: &i.instruction_id,
                    expected: i.expected_revision.get(),
                    target: i.target_revision.get(),
                    proposal: i.proposal_id.as_ref(),
                };
                self.activate(ctx, command, tx, kind, a)
            }
            OperationInput::Skills(skill_ops::Input::SetEnabled(i)) => self.set_enabled(
                ctx,
                tx,
                &i.instruction_id,
                i.expected_revision.get(),
                i.enabled,
            ),
            OperationInput::Roles(role_ops::Input::Rollback(i)) => {
                let a = Activation {
                    id: &i.instruction_id,
                    expected: i.expected_revision.get(),
                    target: i.target_revision.get(),
                    proposal: i.proposal_id.as_ref(),
                };
                self.activate(ctx, command, tx, kind, a)
            }
            OperationInput::Evals(crate::operations::evals::Input::ProposeSuite(i)) => self
                .propose(
                    ctx,
                    tx,
                    command,
                    kind,
                    &i.suite_id,
                    i.expected_revision.get(),
                    &i.content_digest.0,
                ),
            OperationInput::Evals(crate::operations::evals::Input::ActivateSuite(i)) => {
                let a = Activation {
                    id: &i.suite_id,
                    expected: i.expected_revision.get(),
                    target: i.target_revision.get(),
                    proposal: i.proposal_id.as_ref(),
                };
                self.activate(ctx, command, tx, kind, a)
            }
            OperationInput::Evals(input) => self.decide_suite(ctx, command, tx, input),
            _ => Err(invalid("instruction_operation")),
        }
    }

    /// A person turns a skill off or on. Only the item's flag changes: its revisions, history
    /// and files stay, and the skill is offered to agents again when it is turned back on.
    fn set_enabled(
        &self,
        ctx: &InvocationContext,
        tx: &mut dyn WriteTransaction,
        id: &Id,
        expected: i64,
        enabled: bool,
    ) -> Result<DomainDecision, Failure> {
        require_human(tx, ctx)?;
        let kind = InstructionKind::Skill;
        let mut item = visible_item(tx.instructions(), ctx, id, kind)?;
        let current = visible_latest(tx.instructions(), ctx, &item)?;
        if current != expected {
            return Err(stale(&item, expected, current));
        }
        let revision = visible_current(tx.instructions(), ctx, &item)?;
        if item.enabled == enabled {
            return Ok(DomainDecision::NoChange {
                result: result(kind, Op::SetEnabled, record(&item, &revision, None)?),
            });
        }
        let before = crate::services::evals::adoption::instructions::effective_skill(
            tx.instructions(),
            &item,
        )?;
        let disabled_baseline = (!item.enabled && before.is_none())
            .then(|| crate::services::evals::adoption::disabled_skill_revision(&item))
            .transpose()?;
        item.enabled = enabled;
        item.version += 1;
        item.updated_at_ms = tx.now_ms();
        tx.instructions().update_instruction_item(&item)?;
        crate::services::evals::adoption::instructions::enabled(
            tx,
            ctx.principal(),
            &item,
            before,
            disabled_baseline,
        )?;
        event(
            tx,
            ctx.principal(),
            &item,
            if enabled {
                "InstructionEnabled"
            } else {
                "InstructionDisabled"
            },
            json!({"provenance": provenance(ctx)}),
        )?;
        Ok(DomainDecision::Applied {
            result: result(kind, Op::SetEnabled, record(&item, &revision, None)?),
        })
    }

    fn draft(
        &self,
        ctx: &InvocationContext,
        command: &AdmittedCommand,
        tx: &mut dyn WriteTransaction,
        kind: InstructionKind,
        mut input: Draft<'_>,
    ) -> Result<DomainDecision, Failure> {
        require_author(tx, ctx, &*self.roles)?;
        // The rationale is shown in history and in the approval, so text the redactor would
        // change is refused rather than stored.
        if let Some(why) = input.rationale {
            let why = why.0.trim();
            if crate::authority::redact::Redactor::new().redact_text(why) != why {
                return Err(invalid("instruction_rationale_unreviewable"));
            }
        }
        let lessons = draft_lessons(tx, ctx, input.lessons)?;
        let prepared = command
            .prepared::<PreparedDraft>()
            .ok_or_else(|| invalid("instruction_content"))?;
        let scope = config_scope(ctx, input.scope)?;
        let human = ctx.principal_kind() == PrincipalKind::Human;
        // A workspace instruction's draft would be readable from every project before any
        // approval, so a project-confined agent's draft (and any item it creates) is confined to
        // its project until a person approves it.
        input.confined = draft_confinement(tx.authority(), ctx, &scope)?;
        let confined = input.confined.clone();
        let name = input.name.0.trim().to_owned();
        let now = tx.now_ms();
        let target = match kind {
            InstructionKind::Skill => self.folder_target(
                tx,
                ctx,
                kind,
                &scope,
                &name,
                FolderRequest {
                    id: input.instruction_id,
                    expected: input.expected,
                    confined: input.confined.as_ref(),
                },
                now,
            )?,
            InstructionKind::Role => role_target(tx, ctx, &scope, &name, &input, now)?,
            // Suites are drafted through `evals.draft_suite` (`suite_ops`).
            InstructionKind::Suite => return Err(invalid("instruction_operation")),
        };
        // Role text must satisfy the role setting's own rules for every author, so approved
        // content can always be applied by the activation that mirrors it into settings.
        if kind == InstructionKind::Role
            && let Some(d) = AgentRole::parse(&name)
                .and_then(|r| crate::settings::catalog::descriptor(r.instructions_key()))
            && crate::settings::validate::check_value(d, &Value::String(prepared.text.clone()))
                .iter()
                .any(|issue| issue.blocking)
        {
            return Err(invalid("instruction_content"));
        }
        let Target {
            mut item,
            base,
            overrides,
            created,
        } = target;
        let resources = match (&kind, &base) {
            (InstructionKind::Skill, Some(b)) => b.resources.clone(),
            _ => Value::Array(Vec::new()),
        };
        let resource_digests: Vec<(String, String, bool)> = resources
            .as_array()
            .into_iter()
            .flatten()
            .map(|r| {
                (
                    r["path"].as_str().unwrap_or_default().to_owned(),
                    r["sha256"].as_str().unwrap_or_default().to_owned(),
                    r["executable"].as_bool().unwrap_or(false),
                )
            })
            .collect();
        // The new text with the carried resources must stay within what discovery captures, or
        // the saved skill could never be observed (and so never saved or restored) again.
        let total = resources
            .as_array()
            .into_iter()
            .flatten()
            .map(|r| r["byteCount"].as_u64().unwrap_or(0))
            .fold(prepared.text.len() as u64, u64::saturating_add);
        if kind == InstructionKind::Skill && total > scan::MAX_SKILL_TOTAL_BYTES {
            return Err(invalid("skill_size"));
        }
        let digest =
            scan::revision_digest(&sha256_hex(prepared.text.as_bytes()), &resource_digests);
        if human
            && !created
            && let Some(active) = item.active_revision
        {
            let current = tx
                .instructions()
                .instruction_revision(&item.id, active)?
                .ok_or_else(|| not_found_failure(kind, &item.id))?;
            if current.content_digest == digest {
                // An unchanged save still rewrites a missing directory: check it like a change.
                self.check_materializable(&item, &current.resources)?;
                return Ok(DomainDecision::NoChange {
                    result: result(kind, Op::Draft, record(&item, &current, None)?),
                });
            }
        }
        let staged = StagedCapture {
            instruction: prepared.staged.instruction.clone(),
            instruction_media: prepared.staged.instruction_media,
            resources: Vec::new(),
            digest,
        };
        if human {
            self.check_materializable(&item, &resources)?;
        }
        let role = AgentRole::parse(&item.name);
        let revision = record_capture(
            tx,
            &self.artifacts,
            &item,
            &staged,
            RecordedRevision {
                state: if human {
                    InstructionRevisionState::Approved
                } else {
                    InstructionRevisionState::Draft
                },
                author: ctx.principal().clone(),
                origin: json!({
                    "kind": if human { "HumanSaved" } else { "AgentDraft" },
                    "provenance": provenance(ctx),
                    "rationale": input.rationale.map(|r| r.0.trim()).filter(|r| !r.is_empty()),
                    "baseRevision": base.as_ref().map(|b| b.revision),
                    "overrides": overrides.as_ref().map(|(id, r)| json!({"instructionId": id, "revision": r})),
                    "upload": prepared.upload,
                    "validation": {"performed": "format", "outcome": "UTF-8 text within bounds"},
                }),
                applicability: if kind == InstructionKind::Role {
                    role.map(|r| vec![r.as_str().to_owned()])
                        .unwrap_or_default()
                } else {
                    Vec::new()
                },
                title: format!("{} {}", target_kind(kind), item.name),
                // Resources carry over from the base revision; they are immutable artifacts.
                carried_resources: Some(resources),
                extra_resources: Vec::new(),
                confined: confined.clone(),
            },
        )?;
        // Revisions never change, so the links are recorded with the revision they describe (a
        // person's save that changes nothing makes no revision and records none).
        tx.instructions().link_instruction_revision_lessons(
            &item.id,
            revision.revision,
            &lessons,
        )?;
        let previous = item.active_revision;
        item.latest_revision = revision.revision;
        if human {
            crate::services::evals::adoption::instructions::observe(
                tx,
                ctx.principal(),
                &item,
                &revision,
                "HumanSaved",
                None,
            )?;
            item.active_revision = Some(revision.revision);
            item.confined_project = None;
            supersede_disk(&mut item);
        }
        item.version += 1;
        item.updated_at_ms = now;
        tx.instructions().update_instruction_item(&item)?;
        if human && let (InstructionKind::Role, Some(role)) = (kind, role) {
            crate::services::settings::mirror_role_instructions(
                tx,
                ctx,
                &item.scope,
                role,
                &prepared.text,
                json!({"kind": "RoleInstruction", "instructionId": item.id.as_str(), "revision": revision.revision}),
            )
            .map_err(settings_failure)?;
        }
        event_in(
            tx,
            ctx.principal(),
            &item,
            confined.as_ref(),
            if human {
                "InstructionSaved"
            } else {
                "InstructionDrafted"
            },
            json!({
                "revision": revision.revision, "contentDigest": revision.content_digest,
                "previousActiveRevision": previous, "provenance": provenance(ctx),
                "overrides": overrides.as_ref().map(|(id, r)| json!({"instructionId": id, "revision": r})),
            }),
        )?;
        let mut reply = record(&item, &revision, None)?;
        if !lessons.is_empty() {
            reply.lesson_ids = Some(crate::protocol::support::BoundedList(lessons));
        }
        Ok(DomainDecision::Applied {
            result: result(kind, Op::Draft, reply),
        })
    }

    /// The item a draft of a file-backed `kind` (skill or suite) writes: the named item, a new
    /// harness item, or, for a shared one, a same-name harness override.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn folder_target(
        &self,
        tx: &mut dyn WriteTransaction,
        ctx: &InvocationContext,
        kind: InstructionKind,
        scope: &ConfigScope,
        name: &str,
        input: FolderRequest<'_>,
        now: i64,
    ) -> Result<Target, Failure> {
        let confined = input.confined;
        let names = Names::of(kind);
        // A skill lives in the workspace skill folder or, for one project, in that project's
        // own skill store under the data folder (never in a repository, whose content anyone
        // with write access to it controls).
        if !valid_name(name) {
            return Err(invalid(names.name));
        }
        // An existing skill of that name the caller cannot see (another project's confined
        // draft) is a conflict that names nothing.
        let harness = |tx: &mut dyn WriteTransaction| {
            harness_named(tx, kind, scope, name)
                .map(|found| found.map(|i| item_visible(ctx, &i).then_some(i.id)))
        };
        match input.id {
            Some(id) => {
                let source = visible_item(tx.instructions(), ctx, id, kind)?;
                if source.origin == InstructionOrigin::Package {
                    return Err(not_found_failure(kind, id));
                }
                let expected = input
                    .expected
                    .ok_or_else(|| invalid("expected_revision"))?
                    .get();
                let current = visible_latest(tx.instructions(), ctx, &source)?;
                if current != expected {
                    return Err(stale(&source, expected, current));
                }
                if source.name != name {
                    return Err(invalid(names.name));
                }
                // An item is edited in its own scope; only a shared skill (a workspace item)
                // may also be improved for a single project.
                if source.scope != *scope
                    && !(source.origin == InstructionOrigin::Shared
                        && matches!(scope, ConfigScope::Project(_)))
                {
                    return Err(invalid(names.scope));
                }
                let base = visible_current(tx.instructions(), ctx, &source).ok();
                if source.origin == InstructionOrigin::Shared {
                    // An improvement to a shared skill becomes a same-name harness override; the
                    // shared original and its files stay untouched.
                    let overrides = Some((source.id.clone(), base.as_ref().map(|b| b.revision)));
                    // An existing override is edited through its own identity and revision, so a
                    // concurrent edit of it can never be overwritten silently.
                    if let Some(existing) = harness(tx)? {
                        return Err(refusal(
                            DomainErrorCode::Conflict,
                            names.overrides,
                            existing.as_ref(),
                        ));
                    }
                    Ok(Target {
                        item: self.new_harness_item(tx, kind, scope, name, now, confined)?,
                        base,
                        overrides,
                        created: true,
                    })
                } else {
                    Ok(Target {
                        item: source,
                        base,
                        overrides: None,
                        created: false,
                    })
                }
            }
            None => {
                if input.expected.is_some() {
                    return Err(invalid("expected_revision"));
                }
                if let Some(existing) = harness(tx)? {
                    return Err(refusal(
                        DomainErrorCode::Conflict,
                        names.item,
                        existing.as_ref(),
                    ));
                }
                Ok(Target {
                    item: self.new_harness_item(tx, kind, scope, name, now, confined)?,
                    base: None,
                    overrides: None,
                    created: true,
                })
            }
        }
    }

    fn new_harness_item(
        &self,
        tx: &mut dyn WriteTransaction,
        kind: InstructionKind,
        scope: &ConfigScope,
        name: &str,
        now: i64,
        confined: Option<&crate::protocol::ProjectId>,
    ) -> Result<StoredInstructionItem, Failure> {
        self.check_directory(kind, scope, name, None)?;
        let root = self
            .folder_root(kind, scope)
            .ok_or_else(|| invalid(Names::of(kind).scope))?;
        let item = StoredInstructionItem {
            id: tx.new_id(IdKind::Operation),
            kind,
            name: name.to_owned(),
            scope: scope.clone(),
            origin: InstructionOrigin::Harness,
            root_path: Some(root.to_string_lossy().into_owned()),
            source_path: Some(root.join(name).to_string_lossy().into_owned()),
            latest_revision: 0,
            active_revision: None,
            enabled: true,
            materialized_digest: None,
            observed_digest: None,
            present: false,
            version: 1,
            created_at_ms: now,
            updated_at_ms: now,
            confined_project: confined.cloned(),
        };
        tx.instructions().insert_instruction_item(&item)?;
        Ok(item)
    }

    #[allow(clippy::too_many_arguments)]
    fn propose(
        &self,
        ctx: &InvocationContext,
        tx: &mut dyn WriteTransaction,
        command: &AdmittedCommand,
        kind: InstructionKind,
        id: &Id,
        expected: i64,
        digest: &str,
    ) -> Result<DomainDecision, Failure> {
        require_author(tx, ctx, &*self.roles)?;
        let item = visible_item(tx.instructions(), ctx, id, kind)?;
        super::package_suites::require_schema(&item, command.schema_revision().0)?;
        let package = item.origin == InstructionOrigin::Package;
        let revision = visible_revision(tx.instructions(), ctx, &item, expected)?;
        let observed = kind == InstructionKind::Skill
            && revision.origin["kind"] == super::OBSERVED_ORIGIN
            && ctx.principal_kind() == PrincipalKind::Human;
        if !package && !observed && ctx.principal_kind() == PrincipalKind::Human {
            // A person saves their own local drafts directly.
            return Err(invalid("human_saves_directly"));
        }
        super::package_suites::require_current(
            tx.packages(),
            ctx,
            &item,
            &revision,
            command.schema_revision().0,
        )?;
        let expired = revision.state == InstructionRevisionState::Proposed
            && crate::services::evals::adoption::instructions::expired_grant(tx, &revision)?;
        if revision.state != InstructionRevisionState::Draft && !expired {
            return Err(refusal(
                DomainErrorCode::Conflict,
                "instruction_revision",
                Some(&item.id),
            ));
        }
        if !package && !observed && revision.author != *ctx.principal() {
            return Err(denied("draft_author"));
        }
        if revision.content_digest != digest {
            return Err(refusal(
                DomainErrorCode::SourceChanged,
                "instruction_revision",
                Some(&item.id),
            ));
        }
        // A subject must not change its own measurement (EVAL-06): a skill revision that bundles
        // an eval suite's files would put the subject and a suite in one proposal.
        if kind == InstructionKind::Skill
            && revision
                .resources
                .as_array()
                .into_iter()
                .flatten()
                .any(|r| r["path"].as_str().is_some_and(super::suite::is_suite_file))
        {
            return Err(refusal(
                DomainErrorCode::InvalidArgument,
                "skill_carries_eval_suite",
                Some(&item.id),
            ));
        }
        let expected_token = approval::expected_revision(tx.instructions(), ctx, &item, &revision)?;
        let prepared = command.prepared::<PreparedProposal>();
        let proposal_id = match prepared {
            Some(p) => p.proposal_id.clone(),
            None => tx.new_id(IdKind::Operation),
        };
        let operation = activation_operation(kind);
        let (args, request) = proposal_request(&item, &revision, &proposal_id, expected_token)?;
        let shadows = approval::shadowed_workspace_skill(tx.instructions(), &item)?;
        let preview = approval::preview(
            &item,
            &revision,
            &proposal_id,
            expected_token,
            shadows.as_deref(),
        );
        // A review over the inline limit is sealed against the evidence published before this
        // unit of work, as the generic proposal path does; without matching evidence the review
        // changed since it was prepared.
        let preview = if crate::services::approvals::review_evidence::needed(&preview) {
            let reference = prepared.and_then(|p| p.evidence.as_ref()).ok_or_else(|| {
                refusal(
                    DomainErrorCode::SourceChanged,
                    "review_evidence",
                    Some(&item.id),
                )
            })?;
            crate::services::approvals::review_evidence::seal(tx.artifacts(), &preview, reference)?
        } else {
            preview
        };
        // A confined draft's review is visible in its project only, like the draft.
        let scope = match &preview.scope {
            ConfigScope::Workspace => json!({"kind": "Workspace"}),
            ConfigScope::Project(p) | ConfigScope::Repository { project: p, .. } => {
                json!({"kind": "Project", "projectId": p})
            }
        };
        let input: crate::operations::approvals::ProposeInput = serde_json::from_value(json!({
            "scope": scope,
            "operationKind": operation,
            "target": {"id": item.id.as_str(), "revision": revision.revision.to_string()},
            "contentDigest": request.fingerprint.as_str(),
            "summary": preview.summary,
            "artifact": revision.content,
            "payload": {"kind": "SavedOperation", "schemaRevision": activation_revision(&item).to_string(), "input": args},
        }))
        .map_err(|e| StorageError::InvalidRecord(format!("instruction proposal: {e}")))?;
        let approval =
            crate::services::approvals::stage_saved(tx, ctx, &input, &request, &preview)?;
        if expired {
            tx.instructions().set_instruction_revision_state(
                &item.id,
                revision.revision,
                InstructionRevisionState::Proposed,
                InstructionRevisionState::Draft,
                None,
                None,
            )?;
        }
        tx.instructions().set_instruction_revision_state(
            &item.id,
            revision.revision,
            InstructionRevisionState::Draft,
            InstructionRevisionState::Proposed,
            Some(&approval.id),
            None,
        )?;
        let mut item = item;
        item.version += 1;
        item.updated_at_ms = tx.now_ms();
        tx.instructions().update_instruction_item(&item)?;
        event_in(
            tx,
            ctx.principal(),
            &item,
            revision.confined_project.as_ref(),
            "InstructionProposed",
            json!({
                "revision": revision.revision, "contentDigest": revision.content_digest,
                "approvalId": approval.id.as_str(), "proposalId": proposal_id.as_str(),
                "provenance": provenance(ctx),
            }),
        )?;
        if matches!(kind, InstructionKind::Skill | InstructionKind::Role)
            && let Some((_, review)) = crate::services::evals::adoption::instructions::result(
                &mut crate::services::evals::adoption::Reader::Write(tx),
                &item.scope,
                &item,
                &revision,
            )?
        {
            crate::services::evals::runs::queue_proposal(
                tx,
                crate::services::evals::runs::ProposalSourceKind::Instruction,
                &approval.id,
                approval.revision,
                &approval.content_digest,
                ctx.project_id(),
                None,
                &json!({"subjects":[review]}),
            )?;
        }
        let record = proposal_record(&approval)?;
        Ok(DomainDecision::Applied {
            result: match kind {
                InstructionKind::Skill => OperationResult::SkillsPropose { value: record },
                InstructionKind::Role => OperationResult::RolesPropose { value: record },
                InstructionKind::Suite => OperationResult::EvalsProposeSuite { value: record },
            },
        })
    }

    fn activate(
        &self,
        ctx: &InvocationContext,
        command: &AdmittedCommand,
        tx: &mut dyn WriteTransaction,
        kind: InstructionKind,
        a: Activation<'_>,
    ) -> Result<DomainDecision, Failure> {
        let mut item = visible_item(tx.instructions(), ctx, a.id, kind)?;
        super::package_suites::require_schema(&item, command.schema_revision().0)?;
        let scoped_proposal = item.origin == InstructionOrigin::Package && a.proposal.is_some();
        if !scoped_proposal {
            let current = visible_latest(tx.instructions(), ctx, &item)?;
            if current != a.expected {
                return Err(stale(&item, a.expected, current));
            }
        }
        let target = visible_revision(tx.instructions(), ctx, &item, a.target)?;
        super::package_suites::require_current(
            tx.packages(),
            ctx,
            &item,
            &target,
            command.schema_revision().0,
        )?;
        if scoped_proposal {
            let current = approval::expected_revision(tx.instructions(), ctx, &item, &target)?;
            if current != a.expected {
                return Err(stale(&item, a.expected, current));
            }
        }
        let mut confirmed = false;
        let mut reviewed_binding = None;
        let approval_id = match a.proposal {
            // Activation of reviewed agent content: only the exact approved proposal.
            Some(proposal) => {
                let approval_id = target.approval_id.clone().ok_or_else(|| {
                    refusal(
                        DomainErrorCode::Conflict,
                        "instruction_proposal",
                        Some(proposal),
                    )
                })?;
                let approval = tx.decisions().approval(&approval_id)?.ok_or_else(|| {
                    refusal(
                        DomainErrorCode::NotFound,
                        "instruction_proposal",
                        Some(proposal),
                    )
                })?;
                // A review sealed into evidence keeps its complete original binding in the
                // stored envelope; the exact approved binding is checked either way.
                let reviewed = crate::services::approvals::review_evidence::expand_historical(
                    &crate::services::approvals::OwnerPreview {
                        scope: approval.scope.clone(),
                        target_id: approval.target_id.clone(),
                        target_revision: approval.target_revision,
                        summary: approval.summary.clone(),
                        reviewed: approval.payload["reviewed"].clone(),
                        binding: approval.payload["binding"].clone(),
                    },
                )?;
                if approval.state != "Approved"
                    || !binding_matches(&reviewed.binding, &item, &target, proposal)
                {
                    return Err(denied("instruction_proposal"));
                }
                if let Some(current) =
                    crate::services::evals::adoption::instructions::approved_review(
                        &mut crate::services::evals::adoption::Reader::Write(tx),
                        &approval,
                    )?
                {
                    let audit = tx
                        .decisions()
                        .human_decision(
                            crate::ports::storage::ApprovalSource::Generic,
                            &approval_id,
                        )?
                        .ok_or_else(|| denied("review_exact_eval_comparison"))?;
                    if audit.decision != "Approved"
                        || audit.reviewed_snapshot["reviewedContent"]["evaluation"] != current
                        || !audit
                            .rationale
                            .as_ref()
                            .is_some_and(|r| crate::services::evals::adoption::accepts(&current, r))
                    {
                        return Err(denied("review_exact_eval_comparison"));
                    }
                    reviewed_binding = current.get("binding").cloned();
                }
                // An agent's suite draft keeps the active revision's accepted exceptions; one
                // whose exceptions differ (taken from an unconfirmed folder change, or overtaken
                // by an exception a person accepted since) is never activated.
                if kind == InstructionKind::Suite {
                    let active = match item.active_revision {
                        Some(n) => tx.instructions().instruction_revision(&item.id, n)?,
                        None => None,
                    };
                    let active = active.as_ref().filter(|active| {
                        item.origin != InstructionOrigin::Package
                            || active.origin["packageOrigin"] == target.origin["packageOrigin"]
                    });
                    if active.and_then(super::suite::exceptions_digest)
                        != super::suite::exceptions_digest(&target)
                    {
                        return Err(refusal(
                            DomainErrorCode::Conflict,
                            "eval_exceptions_changed",
                            Some(&item.id),
                        ));
                    }
                }
                if target.confined_project.is_some() {
                    if kind == InstructionKind::Suite {
                        let staged = command
                            .prepared::<PreparedActivation>()
                            .and_then(|p| p.release.clone())
                            .filter(|s| s.digest == target.content_digest)
                            .ok_or_else(|| {
                                refusal(
                                    DomainErrorCode::SourceChanged,
                                    "instruction_revision",
                                    Some(&item.id),
                                )
                            })?;
                        self.release_suite(tx, &staged, &item, &target)?;
                    } else {
                        self.release(tx, command, &item, &target)?;
                    }
                }
                if target.state == InstructionRevisionState::Proposed {
                    let now = tx.now_ms();
                    tx.instructions().set_instruction_revision_state(
                        &item.id,
                        target.revision,
                        InstructionRevisionState::Proposed,
                        InstructionRevisionState::Approved,
                        Some(&approval_id),
                        Some(now),
                    )?;
                } else if target.state != InstructionRevisionState::Approved {
                    return Err(refusal(
                        DomainErrorCode::Conflict,
                        "instruction_revision",
                        Some(&item.id),
                    ));
                }
                Some(approval_id)
            }
            None => {
                // A person restores any previously approved revision directly, and confirms a
                // skill folder change observed on disk the same way. Unapproved agent content is
                // activated only through its reviewed proposal.
                require_human(tx, ctx)?;
                confirmed = super::awaiting_confirmation(&target);
                if confirmed && kind == InstructionKind::Skill {
                    return Err(refusal(
                        DomainErrorCode::ApprovalRequired,
                        "skills.propose",
                        Some(&item.id),
                    ));
                }
                if !confirmed && target.state != InstructionRevisionState::Approved {
                    return Err(refusal(
                        DomainErrorCode::ApprovalRequired,
                        "instruction_revision",
                        Some(&item.id),
                    ));
                }
                // Exceptions are accepted one by one through `evals.accept_exception`, which
                // records each approver; a folder change that alters them is never confirmed.
                if confirmed && kind == InstructionKind::Suite {
                    let current = match item.active_revision {
                        Some(n) => tx.instructions().instruction_revision(&item.id, n)?,
                        None => None,
                    };
                    if current.as_ref().and_then(super::suite::exceptions_digest)
                        != super::suite::exceptions_digest(&target)
                    {
                        return Err(refusal(
                            DomainErrorCode::InvalidArgument,
                            "eval_exceptions_changed",
                            Some(&item.id),
                        ));
                    }
                }
                // A shared skill's files are never written: restoring a revision other than the
                // one on disk becomes a harness override with that revision's files, so what is
                // in effect is what is executed.
                if item.origin == InstructionOrigin::Shared
                    && item.observed_digest.as_deref() != Some(target.content_digest.as_str())
                {
                    return self.restore_into_override(ctx, tx, &item, &target);
                }
                None
            }
        };
        let target = tx
            .instructions()
            .instruction_revision(&item.id, a.target)?
            .ok_or_else(|| not_found_failure(kind, &item.id))?;
        if item.active_revision == Some(target.revision) {
            self.check_materializable(&item, &target.resources)?;
            return Ok(DomainDecision::NoChange {
                result: {
                    let latest = visible_latest(tx.instructions(), ctx, &item)?;
                    activation_result(tx.decisions(), &item, &target, latest)?
                },
            });
        }
        let previous = item.active_revision;
        self.check_materializable(&item, &target.resources)?;
        // The person's confirmation approves the observed change it activates.
        let mut target = target;
        if confirmed {
            let now = tx.now_ms();
            tx.instructions().set_instruction_revision_state(
                &item.id,
                target.revision,
                InstructionRevisionState::Draft,
                InstructionRevisionState::Approved,
                None,
                Some(now),
            )?;
            target.state = InstructionRevisionState::Approved;
            target.decided_at_ms = Some(now);
        }
        crate::services::evals::adoption::instructions::observe(
            tx,
            ctx.principal(),
            &item,
            &target,
            if approval_id.is_some() {
                "ApprovedProposal"
            } else {
                "HumanRestore"
            },
            reviewed_binding.as_ref(),
        )?;
        item.active_revision = Some(target.revision);
        item.confined_project = None;
        supersede_disk(&mut item);
        item.version += 1;
        item.updated_at_ms = tx.now_ms();
        tx.instructions().update_instruction_item(&item)?;
        if kind == InstructionKind::Role
            && let Some(role) = AgentRole::parse(&item.name)
        {
            let text = command
                .prepared::<PreparedActivation>()
                .and_then(|p| p.text.clone())
                .ok_or_else(|| invalid("instruction_content"))?;
            if sha256_hex(text.as_bytes()) != target.content["sha256"].as_str().unwrap_or_default()
            {
                return Err(refusal(
                    DomainErrorCode::SourceChanged,
                    "instruction_revision",
                    Some(&item.id),
                ));
            }
            crate::services::settings::mirror_role_instructions(
                tx,
                ctx,
                &item.scope,
                role,
                &text,
                json!({
                    "kind": "RoleInstruction",
                    "instructionId": item.id.as_str(),
                    "revision": target.revision,
                    "approvalId": approval_id.as_ref().map(Id::as_str)
                }),
            )
            .map_err(settings_failure)?;
        }
        event(
            tx,
            ctx.principal(),
            &item,
            "InstructionActivated",
            json!({
                "revision": target.revision, "previousActiveRevision": previous,
                "contentDigest": target.content_digest,
                "approvalId": approval_id.as_ref().map(Id::as_str),
                "proposalId": a.proposal.map(Id::as_str),
                "confirmedObservation": confirmed || (target.origin["kind"] == "Observed" && approval_id.is_some()),
                "provenance": provenance(ctx),
            }),
        )?;
        Ok(DomainDecision::Applied {
            result: {
                let latest = visible_latest(tx.instructions(), ctx, &item)?;
                activation_result(tx.decisions(), &item, &target, latest)?
            },
        })
    }
}

impl InstructionService {
    /// Refuses activating a harness skill revision whose files would collide with entries of
    /// its live directory that capture never records (a revision file `docs` beside a live
    /// `docs/.env`): materializing it would fail after the activation committed, or drop them.
    /// Whether a harness skill directory `name` may be written for `item` (`None`: an item
    /// about to be created). An existing directory is replaceable only while it holds the
    /// item's captured skill; any other occupant (no `SKILL.md`, unreadable, a file or link)
    /// holds what history never captured. A missing one is added, so the root must have room
    /// below the bound discovery reads, or every later save would be refused.
    fn check_directory(
        &self,
        kind: InstructionKind,
        scope: &ConfigScope,
        name: &str,
        item: Option<&StoredInstructionItem>,
    ) -> Result<(), Failure> {
        let names = Names::of(kind);
        let root = self
            .folder_root(kind, scope)
            .ok_or_else(|| invalid(names.scope))?;
        let id = item.map(|i| &i.id);
        match self.source.canonical_dir(&root.join(name)) {
            Ok(_) if item.is_some_and(|i| i.present) => return Ok(()),
            Err(SourceFault::Missing) => {}
            _ => return Err(refusal(DomainErrorCode::Conflict, names.directory, id)),
        }
        let entries = match self.source.list_dir(&root, scan::MAX_SKILLS + 1) {
            Ok(entries) => entries.len(),
            Err(SourceFault::Missing) => 0,
            Err(_) => return Err(refusal(DomainErrorCode::SourceChanged, names.source, id)),
        };
        if entries >= scan::MAX_SKILLS {
            return Err(refusal(DomainErrorCode::Conflict, names.capacity, id));
        }
        Ok(())
    }

    pub(crate) fn check_materializable(
        &self,
        item: &StoredInstructionItem,
        resources: &Value,
    ) -> Result<(), Failure> {
        if item.kind == InstructionKind::Role || item.origin != InstructionOrigin::Harness {
            return Ok(());
        }
        self.check_directory(item.kind, &item.scope, &item.name, Some(item))?;
        let names = Names::of(item.kind);
        let mut paths = vec![super::manifest(item.kind).to_owned()];
        for resource in resources.as_array().into_iter().flatten() {
            paths.push(
                resource["path"]
                    .as_str()
                    .ok_or_else(|| invalid("instruction_resources"))?
                    .to_owned(),
            );
        }
        let Some(files) = self.folder_files(item.kind, &item.scope) else {
            return Err(invalid(names.scope));
        };
        match files.uncaptured_collision(&item.name, &paths) {
            Ok(None) => Ok(()),
            Ok(Some(_)) => Err(refusal(
                DomainErrorCode::Conflict,
                names.uncaptured,
                Some(&item.id),
            )),
            Err(_) => Err(refusal(
                DomainErrorCode::SourceChanged,
                names.source,
                Some(&item.id),
            )),
        }
    }

    /// Publishes a confined draft's prepared copy at its item's scope and releases the
    /// revision to it, so what a person approved becomes readable wherever it takes effect.
    fn release(
        &self,
        tx: &mut dyn WriteTransaction,
        command: &AdmittedCommand,
        item: &StoredInstructionItem,
        target: &StoredInstructionRevision,
    ) -> Result<(), Failure> {
        let staged = command
            .prepared::<PreparedActivation>()
            .and_then(|p| p.release.clone())
            .filter(|s| target.content["sha256"].as_str() == Some(s.instruction.digest.as_str()))
            .ok_or_else(|| {
                refusal(
                    DomainErrorCode::SourceChanged,
                    "instruction_revision",
                    Some(&item.id),
                )
            })?;
        let content = super::sync::publish_instruction_text(
            tx,
            &self.artifacts,
            item,
            &staged,
            &format!("{} {}", target_kind(item.kind), item.name),
        )?;
        tx.instructions().release_instruction_revision(
            &item.id,
            target.revision,
            &content,
            None,
        )?;
        Ok(())
    }

    fn restore_into_override(
        &self,
        ctx: &InvocationContext,
        tx: &mut dyn WriteTransaction,
        shared: &StoredInstructionItem,
        target: &StoredInstructionRevision,
    ) -> Result<DomainDecision, Failure> {
        let now = tx.now_ms();
        // The rollback's expected revision belongs to the shared item, so it cannot guard an
        // existing override: that override is restored through its own identity and revision.
        let kind = shared.kind;
        if let Some(existing) = harness_named(tx, kind, &ConfigScope::Workspace, &shared.name)? {
            return Err(refusal(
                DomainErrorCode::Conflict,
                Names::of(kind).overrides,
                Some(&existing.id),
            ));
        }
        let mut item =
            self.new_harness_item(tx, kind, &ConfigScope::Workspace, &shared.name, now, None)?;
        let revision = StoredInstructionRevision {
            instruction_id: item.id.clone(),
            revision: item.latest_revision + 1,
            content: target.content.clone(),
            content_digest: target.content_digest.clone(),
            state: InstructionRevisionState::Approved,
            author: ctx.principal().clone(),
            origin: {
                let mut origin = json!({
                    "kind": "Rollback",
                    "restoredFrom": {"instructionId": shared.id.as_str(), "revision": target.revision},
                    "provenance": provenance(ctx),
                });
                // A suite revision's validated contents travel with its files.
                if kind == InstructionKind::Suite {
                    origin["suite"] = target.origin["suite"].clone();
                }
                origin
            },
            resources: target.resources.clone(),
            applicability: target.applicability.clone(),
            approval_id: None,
            created_at_ms: now,
            decided_at_ms: Some(now),
            confined_project: None,
        };
        tx.instructions().insert_instruction_revision(&revision)?;
        let previous = item.active_revision;
        crate::services::evals::adoption::instructions::observe(
            tx,
            ctx.principal(),
            &item,
            &revision,
            "HumanRestore",
            None,
        )?;
        item.latest_revision = revision.revision;
        item.active_revision = Some(revision.revision);
        item.version += 1;
        item.updated_at_ms = now;
        tx.instructions().update_instruction_item(&item)?;
        event(
            tx,
            ctx.principal(),
            &item,
            "InstructionActivated",
            json!({
                "revision": revision.revision, "previousActiveRevision": previous,
                "contentDigest": revision.content_digest,
                "restoredFrom": {"instructionId": shared.id.as_str(), "revision": target.revision},
                "provenance": provenance(ctx),
            }),
        )?;
        Ok(DomainDecision::Applied {
            result: activation_result(tx.decisions(), &item, &revision, revision.revision)?,
        })
    }
}

/// The lessons a draft names, each a Knowledge lesson that exists and that the drafting principal
/// may see (the same project and workspace rules as reading Knowledge), sorted and without
/// repeats. An unknown lesson and one the principal may not see are refused the same way, so the
/// refusal names nothing the caller cannot read.
fn draft_lessons(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
    named: Option<&crate::protocol::support::Items<Id>>,
) -> Result<Vec<Id>, Failure> {
    let Some(named) = named else {
        return Ok(Vec::new());
    };
    let reach = crate::services::knowledge::reach(tx.authority(), ctx)?;
    let mut lessons: Vec<Id> = Vec::new();
    for id in &named.0 {
        if lessons.contains(id) {
            continue;
        }
        let seen = tx
            .knowledge()
            .knowledge_claim(id)?
            .is_some_and(|claim| crate::services::knowledge::lesson_visible(ctx, &reach, &claim));
        if !seen {
            return Err(crate::services::kernel::not_found("lesson", id).into());
        }
        lessons.push(id.clone());
    }
    lessons.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    Ok(lessons)
}

struct Draft<'a> {
    scope: &'a DataScope,
    instruction_id: Option<&'a Id>,
    expected: Option<&'a Revision>,
    name: &'a Label,
    /// Why the draft is made, kept on the revision.
    rationale: Option<&'a crate::protocol::support::Content>,
    /// The lessons the draft came from, recorded as links to the revision.
    lessons: Option<&'a crate::protocol::support::Items<Id>>,
    /// The project the draft (and any item it creates) is confined to.
    confined: Option<crate::protocol::ProjectId>,
}
struct Activation<'a> {
    id: &'a Id,
    expected: i64,
    target: i64,
    proposal: Option<&'a Id>,
}
pub(crate) struct Target {
    pub item: StoredInstructionItem,
    pub base: Option<StoredInstructionRevision>,
    pub overrides: Option<(Id, Option<i64>)>,
    pub created: bool,
}
/// What a draft of a file-backed item names: the item and the revision it binds to, and the
/// project an agent's draft is confined to.
pub(crate) struct FolderRequest<'a> {
    pub id: Option<&'a Id>,
    pub expected: Option<&'a Revision>,
    pub confined: Option<&'a crate::protocol::ProjectId>,
}

fn role_target(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
    scope: &ConfigScope,
    name: &str,
    input: &Draft<'_>,
    now: i64,
) -> Result<Target, Failure> {
    let confined = input.confined.as_ref();
    let role =
        AgentRole::parse(name).ok_or_else(|| refusal(DomainErrorCode::NotFound, "role", None))?;
    let id = super::role_item_id(role, scope);
    if input.instruction_id.is_some_and(|given| *given != id) {
        return Err(invalid("role_item"));
    }
    match tx.instructions().instruction_item(&id)? {
        Some(item) => {
            if !item_visible(ctx, &item) {
                return Err(not_found_failure(InstructionKind::Role, &id));
            }
            let expected = input
                .expected
                .ok_or_else(|| invalid("expected_revision"))?
                .get();
            let current = visible_latest(tx.instructions(), ctx, &item)?;
            if current != expected {
                return Err(stale(&item, expected, current));
            }
            let base = visible_current(tx.instructions(), ctx, &item).ok();
            Ok(Target {
                item,
                base,
                overrides: None,
                created: false,
            })
        }
        None => {
            let mut item = new_role_item(role, scope, now);
            item.confined_project = confined.cloned();
            tx.instructions().insert_instruction_item(&item)?;
            Ok(Target {
                item,
                base: None,
                overrides: None,
                created: true,
            })
        }
    }
}

/// The harness skill whose directory `name` resolves to. Names are compared case-insensitively:
/// on Windows and default macOS volumes `foo` and `Foo` are one directory, so a creation must
/// never resolve onto (and overwrite) another skill's files.
pub(crate) fn harness_named(
    tx: &mut dyn WriteTransaction,
    kind: InstructionKind,
    scope: &ConfigScope,
    name: &str,
) -> Result<Option<StoredInstructionItem>, StorageError> {
    let folded = name.to_lowercase();
    let mut after: Option<Id> = None;
    loop {
        let page = tx.instructions().instruction_items(
            &InstructionFilter {
                kind: Some(kind),
                scopes: vec![scope.clone()],
                name: None,
            },
            after.as_ref(),
            crate::ports::storage::MAX_PAGE,
        )?;
        let done = page.len() < crate::ports::storage::MAX_PAGE as usize;
        after = page.last().map(|i| i.id.clone());
        if let Some(found) = page
            .into_iter()
            .find(|i| i.origin == InstructionOrigin::Harness && i.name.to_lowercase() == folded)
        {
            return Ok(Some(found));
        }
        if done {
            return Ok(None);
        }
    }
}

/// An activation of a harness skill decides what its directory holds: what is on disk now,
/// confirmed or not, becomes replaceable by the new active revision, so a write that fails after
/// the commit is repaired by the next sync. A change made on disk after the decision is
/// observed with a new digest and is not replaceable.
pub(crate) fn supersede_disk(item: &mut StoredInstructionItem) {
    if item.kind != InstructionKind::Role
        && item.origin == InstructionOrigin::Harness
        && item.present
        && item.observed_digest.is_some()
    {
        item.materialized_digest = item.observed_digest.clone();
    }
}

pub(crate) fn activation_operation(kind: InstructionKind) -> &'static str {
    match kind {
        InstructionKind::Skill => "skills.rollback",
        InstructionKind::Role => "roles.rollback",
        InstructionKind::Suite => "evals.activate_suite",
    }
}
/// The schema revision a saved activation of `kind` is stored and replayed at: the first one
/// that has the operation.
fn activation_revision(item: &StoredInstructionItem) -> u32 {
    if item.origin == InstructionOrigin::Package {
        return super::package_suites::REVISION;
    }
    match item.kind {
        InstructionKind::Suite => 23,
        _ => 1,
    }
}
/// The input field naming the item in `kind`'s activation and proposal.
pub(crate) fn id_field(kind: InstructionKind) -> &'static str {
    match kind {
        InstructionKind::Suite => "suiteId",
        _ => "instructionId",
    }
}

/// Refusal target kinds of a file-backed item kind.
pub(crate) struct Names {
    pub item: &'static str,
    pub name: &'static str,
    pub scope: &'static str,
    pub overrides: &'static str,
    pub directory: &'static str,
    pub source: &'static str,
    pub capacity: &'static str,
    pub uncaptured: &'static str,
}
impl Names {
    pub(crate) fn of(kind: InstructionKind) -> Self {
        match kind {
            InstructionKind::Suite => Self {
                item: "eval_suite",
                name: "eval_suite_name",
                scope: "eval_suite_scope",
                overrides: "eval_suite_override",
                directory: "eval_suite_directory",
                source: "eval_suite_source",
                capacity: "eval_suite_capacity",
                uncaptured: "eval_suite_uncaptured_entry",
            },
            _ => Self {
                item: "skill",
                name: "skill_name",
                scope: "skill_scope",
                overrides: "skill_override",
                directory: "skill_directory",
                source: "skill_source",
                capacity: "skill_capacity",
                uncaptured: "skill_uncaptured_entry",
            },
        }
    }
}

/// The reply of an activation of `item` to `revision`, as its own kind's record.
pub(crate) fn activation_result(
    decisions: &dyn crate::ports::storage::DecisionRead,
    item: &StoredInstructionItem,
    revision: &StoredInstructionRevision,
    latest: i64,
) -> Result<OperationResult, Failure> {
    Ok(match item.kind {
        InstructionKind::Suite => OperationResult::EvalsActivateSuite {
            value: super::suite_record(decisions, item, revision, latest)?,
        },
        kind => result(
            kind,
            Op::Rollback,
            record_with_approval(decisions, item, revision, None)?,
        ),
    })
}

fn settings_failure(f: crate::services::settings::Failure) -> Failure {
    match f {
        crate::services::settings::Failure::Storage(e) => Failure::Storage(e),
        crate::services::settings::Failure::Refused(r) => {
            Refusal::new(r.code, r.target_kind, r.target_id).into()
        }
    }
}

pub(crate) fn proposal_record(
    approval: &crate::ports::storage::StoredApproval,
) -> Result<ProposalRecord, Failure> {
    let state = match approval.state.as_str() {
        "Approved" => "Approved",
        "Rejected" => "Rejected",
        "Superseded" => "Superseded",
        "Expired" => "Expired",
        _ => "Pending",
    };
    serde_json::from_value(json!({
        "id": approval.id.as_str(),
        "revision": approval.revision.max(1).to_string(),
        "contentDigest": approval.content_digest,
        "state": state,
        "operationKind": approval.operation_kind,
        "targetId": approval.target_id.as_str(),
        "targetRevision": approval.target_revision.max(1).to_string(),
        "summary": approval.summary,
        "artifact": approval.artifact,
    }))
    .map_err(|e| StorageError::InvalidRecord(format!("proposal record: {e}")).into())
}

#[derive(Clone, Copy)]
enum Op {
    Draft,
    Rollback,
    SetEnabled,
}
fn result(kind: InstructionKind, op: Op, value: InstructionRecord) -> OperationResult {
    match (kind, op) {
        (InstructionKind::Skill, Op::Draft) => OperationResult::SkillsDraft { value },
        (InstructionKind::Skill, Op::Rollback) => OperationResult::SkillsRollback { value },
        (InstructionKind::Skill, Op::SetEnabled) => OperationResult::SkillsSetEnabled { value },
        (InstructionKind::Role, Op::SetEnabled) => unreachable!("roles have no enable switch"),
        (InstructionKind::Role, Op::Draft) => OperationResult::RolesDraft { value },
        (InstructionKind::Role, Op::Rollback) => OperationResult::RolesRollback { value },
        (InstructionKind::Suite, _) => unreachable!("suites answer with their own record"),
    }
}

fn applied_record(reply: Option<&DomainCommandReply>) -> Option<InstructionRecord> {
    decided_record(reply, "Applied")
}
fn unchanged_record(reply: Option<&DomainCommandReply>) -> Option<InstructionRecord> {
    decided_record(reply, "NoChange")
}
fn decided_record(reply: Option<&DomainCommandReply>, kind: &str) -> Option<InstructionRecord> {
    let value = serde_json::to_value(reply?).ok()?;
    let decision = value.pointer("/receipt/decision")?;
    if decision["kind"] != kind {
        return None;
    }
    let result = decision.get("result")?;
    match result["kind"].as_str()? {
        "skills.draft" | "skills.rollback" | "roles.draft" | "roles.rollback" => {
            serde_json::from_value(result["value"].clone()).ok()
        }
        _ => None,
    }
}
