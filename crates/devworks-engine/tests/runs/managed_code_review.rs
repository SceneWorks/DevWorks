use super::*;
use devworks_adapters::storage::sqlite::{
    SqliteConfig, SqliteStore, managed_profiles::SqliteManagedProfiles,
};
use devworks_core::ports::storage::{
    StoredGithubAccount, StoredGithubObservation, StoredGithubRepository,
    StoredGithubRepositoryBinding, StoredLink,
};
use devworks_core::protocol::{Counter, EventId, provider::Digest};
use devworks_core::services::{
    artifacts::{ArtifactService, host::HostArtifactPublication, version_ref},
    evals::managed_profile::{Arm, assignment::FrozenAssignment},
    reviews::bound_local_review,
    router::InferenceRouter,
};
use devworks_engine::trials::{
    FrozenTrial, Grade, Resource, TrialCase, native::managed_assignment::ManagedAssignments,
};

#[test]
fn managed_execution_code_reviewer_grades_the_real_report_over_both_repositories() {
    for pull_fallback in [false, true] {
        local_review_case(
            false,
            Some((pull_fallback, Some(ProjectionChange::Execute))),
        );
    }
}

#[test]
fn managed_local_code_reviewer_preserves_two_real_ordered_patches() {
    local_review_case(false, Some((false, Some(ProjectionChange::Superseded))));
}

#[test]
fn managed_pull_request_fallback_projects_only_the_native_local_patches() {
    local_review_case(false, Some((true, Some(ProjectionChange::Misattributed))));
    local_review_case(false, Some((true, Some(ProjectionChange::PullChanged))));
}

#[test]
fn managed_code_review_denies_removed_version_and_revoked_reviewer() {
    local_review_case(false, Some((false, Some(ProjectionChange::Removed))));
    local_review_case(false, Some((false, Some(ProjectionChange::Revoked))));
}

pub(super) fn fixture() -> Fx {
    let h = Harness::new();
    let mut config = SqliteConfig::new(
        h.root.clone(),
        h.clock(),
        h.ids.clone(),
        ActorId(id("host")),
    );
    config.running_image = Some(Digest::try_from("e".repeat(64)).unwrap());
    let store = Arc::new(SqliteStore::open(config).unwrap());
    seed(&h);
    Fx::over(h, store)
}

pub(super) fn add_second(
    fx: &Fx,
    source: &Path,
    worktrees: &Path,
    first: &StoredGitWorktree,
    base: &str,
    fallback: bool,
) -> [(Id, StoredGitWorktree, String, String); 1] {
    let second = fx.h.root.join("another-review-repository");
    git(
        &fx.h.root,
        &[
            "clone",
            "-q",
            "--no-local",
            source.to_str().unwrap(),
            second.to_str().unwrap(),
        ],
    );
    let location = worktrees.join("other-task");
    let branch = "devworks/task-other-review";
    git(
        &second,
        &[
            "worktree",
            "add",
            "-qb",
            branch,
            location.to_str().unwrap(),
            base,
        ],
    );
    std::fs::write(location.join("lib.rs"), "fn second_review_source() {}\n").unwrap();
    git(&location, &["add", "lib.rs"]);
    git(&location, &["commit", "-qm", "Second exact review change"]);
    let head = git(&location, &["rev-parse", "HEAD"]);
    let fs = NativeFilesystem::new();
    use devworks_core::authority::destructive::FilesystemResolver;
    let identity = |path: &str| {
        fs.resolve(path, None)
            .unwrap()
            .target
            .unwrap()
            .identity
            .unwrap()
    };
    let mut tree = first.clone();
    tree.id = id("second-review-worktree");
    tree.repository_id = id("second-review-repository");
    tree.path = std::fs::canonicalize(&location)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    tree.branch = format!("refs/heads/{branch}");
    tree.head.hex = head.clone();
    tree.location = Some(GitWorktreeLocation {
        root: identity(&tree.path),
        git_dir: identity(&git(&location, &["rev-parse", "--absolute-git-dir"])),
        common_dir: identity(&git(
            &location,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )),
    });
    fx.tx({
        let (first, tree, base) = (first.repository_id.clone(), tree.clone(), base.to_owned());
        move |_, tx| {
            let project = ProjectId(id("project-a"));
            let now = tx.now_ms();
            tx.projects().insert_repository(&StoredRepository {
                id: tree.repository_id.clone(),
                location: std::fs::canonicalize(second)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
                name: "Second review fixture".into(),
                remote_url: fallback.then(|| {
                    format!(
                        "https://github.com/fixture/{}.git",
                        tree.repository_id.as_str()
                    )
                }),
                primary: false,
                lifecycle: "Active".into(),
                languages: vec!["rust".into()],
                revision: 1,
                registered_at_ms: now,
            })?;
            let repos = [tree.repository_id.clone(), first];
            tx.projects().set_members(&project, &repos)?;
            tx.work().set_work_repositories(&id("root-f"), &repos)?;
            tx.work().set_work_repositories(&id("task-f1"), &repos)?;
            tx.git().insert_git_worktree(&tree)?;
            tx.history().append(NewEvent {
                id: EventId(id("second-review-worktree-created")),
                actor: tree.owner.clone(),
                project_id: Some(project),
                root_id: Some(rid("root-f")),
                operation_id: None,
                aggregate_kind: "git_worktree".into(),
                aggregate_id: tree.id.as_str().into(),
                aggregate_revision: 1,
                kind: "GitWriteObserved".into(),
                payload: json!({"workId":tree.work_id,"repositoryId":tree.repository_id,
                    "head":{"format":"Sha1","hex":base}}),
            })?;
            Ok(())
        }
    });
    [(tree.repository_id.clone(), tree, base.into(), head)]
}

fn private_artifact(
    fx: &Fx,
    files: &Arc<ArtifactService>,
    bytes: &[u8],
) -> devworks_core::protocol::provider::ArtifactRef {
    let stage = Arc::new(
        files
            .stage_host_bytes(&*fx.store, bytes, json!({"kind":"fixture"}))
            .unwrap()
            .unwrap(),
    );
    let result = fx.tx({
        let files = files.clone();
        let stage = stage.clone();
        let owner = fx.user.principal().clone();
        move |_, tx| {
            let version = files.commit_host_bytes_in_scope(
                tx,
                &stage,
                HostArtifactPublication {
                    title: "Requester-private unrelated artifact",
                    media_type: "text/plain",
                    provenance: json!({"kind":"fixture"}),
                    scope: ArtifactScope::Project(ProjectId(id("project-a"))),
                    owner,
                },
            )?;
            Ok(version_ref(&version))
        }
    });
    files.settle_host_bytes(&*fx.store, &stage, true);
    result
}

pub(super) fn record_final_review(
    fx: &Fx,
    files: &Arc<ArtifactService>,
    diffs: &[(Id, StoredGitWorktree, String, String)],
) -> Value {
    let evidence = private_artifact(fx, files, b"independent delivery-scope evidence");
    let actor = fx.user.principal().clone();
    let refs = diffs.to_vec();
    let plan = "a".repeat(64);
    fx.tx({
        let evidence = evidence.clone();
        let plan = plan.clone();
        move |_, tx| {
            let project = ProjectId(id("project-a"));
            let root = rid("root-f");
            let account = id("fixture-github-account");
            let now = tx.now_ms();
            tx.github().put_github_account(
                &StoredGithubAccount {
                    id: account.clone(),
                    revision: 1,
                    state: "Connected".into(),
                    remote_user_id: Some("7".into()),
                    login: Some("fixture-owner".into()),
                    credential_revision: 1,
                    permission_revision: 1,
                    granted_scopes: vec!["repo".into()],
                    granted_scopes_reported: true,
                    observed_at_ms: now,
                    last_error: None,
                },
                None,
            )?;
            for (i, (repo, tree, base, head)) in refs.iter().enumerate() {
                let url = format!("https://github.com/fixture/{}", repo.as_str());
                let remote = format!("{url}.git");
                let pull = format!("{url}/pull/1");
                let canonical = id(&format!("fixture-github-{i}"));
                let numeric = format!("{}", i + 10);
                tx.github().put_github_repository(
                    &StoredGithubRepository {
                        id: canonical.clone(),
                        account_id: account.clone(),
                        revision: 1,
                        remote_repository_id: numeric.clone(),
                        owner: "fixture".into(),
                        name: repo.as_str().into(),
                        owner_kind: "Organization".into(),
                        url: url.clone(),
                        default_branch: Some("main".into()),
                        permissions: json!({"pull":true,"push":true}),
                        permission_revision: 1,
                        observed_at_ms: now,
                    },
                    None,
                )?;
                let observation =
                    tx.github()
                        .append_github_observation(&StoredGithubObservation {
                            id: id(&format!("fixture-identity-{i}")),
                            repository_id: canonical.clone(),
                            kind: "Repository".into(),
                            subject_id: numeric.clone(),
                            remote_revision: "1".into(),
                            url,
                            head: None,
                            payload: json!({"requestedRemote":remote,
                    "repository":{"node_id":numeric,"owner":{"login":"fixture"},"name":repo}}),
                            observed_at_ms: now,
                            source_updated_at_ms: None,
                        })?;
                tx.github().put_github_repository_binding(
                    &StoredGithubRepositoryBinding {
                        repository_id: repo.clone(),
                        github_repository_id: canonical.clone(),
                        revision: 1,
                        repository_revision: 1,
                        registered_remote: remote,
                        observation_id: observation.id,
                        state: "Active".into(),
                    },
                    None,
                )?;
                tx.github()
                    .append_github_observation(&StoredGithubObservation {
                        id: id(&format!("fixture-observation-{i}")),
                        repository_id: canonical,
                        kind: "PullRequest".into(),
                        subject_id: "1".into(),
                        remote_revision: "1".into(),
                        url: pull.clone(),
                        head: Some(head.clone()),
                        payload: json!({"state":"open","baseRef":"main","baseHead":base}),
                        observed_at_ms: now,
                        source_updated_at_ms: Some(now),
                    })?;
                let operation = OperationId(id(&format!("fixture-pr-operation-{i}")));
                tx.operations().record_intent(NewOperation {
                    id: operation.clone(),
                    root_id: None,
                    assignment_id: None,
                    capability: "git.pull_request".into(),
                    schema_version: 1,
                    args_digest: "fixture".into(),
                    payload: json!({}),
                })?;
                let event = EventId(id(&format!("fixture-pr-event-{i}")));
                let sequence = tx.history().append(NewEvent {
                    id: event.clone(),
                    actor: actor.clone(),
                    project_id: Some(project.clone()),
                    root_id: Some(root.clone()),
                    operation_id: Some(operation),
                    aggregate_kind: "git_worktree".into(),
                    aggregate_id: tree.id.as_str().into(),
                    aggregate_revision: 2,
                    kind: "GitPullRequestObserved".into(),
                    payload: json!({"repositoryId":repo,"pullRequestUrl":pull}),
                })?;
                tx.sessions().insert_link(&StoredLink {
                    id: id(&format!("fixture-pr-link-{i}")),
                    project_id: project.clone(),
                    root_id: root.clone(),
                    kind: "pull_request".into(),
                    target_kind: "pull_request".into(),
                    target_id: pull,
                    parent_id: None,
                    supersedes_id: None,
                    actor: actor.clone(),
                    event_id: event.0,
                    sequence,
                    repository_id: Some(repo.clone()),
                    revision: Some(head.clone()),
                    summary: "Fixture pull request".into(),
                    body: json!({"worktreeId":tree.id,"branch":tree.branch,"head":tree.head}),
                    created_at_ms: now,
                })?;
                let schema = |key| {
                    devworks_core::settings::catalog::descriptor(key)
                        .unwrap()
                        .schema_ref()
                };
                let mut values = json!({"delivery.finalPullRequestReview":{
                    "schema":schema("delivery.finalPullRequestReview"),"value":true
                }});
                if i == 0 {
                    values["reviews.githubBotId"] =
                        json!({"schema":schema("reviews.githubBotId"),"value":42});
                    values["reviews.automationWaitSeconds"] =
                        json!({"schema":schema("reviews.automationWaitSeconds"),"value":1});
                }
                tx.configuration().append_revision(
                    &ConfigScope::Repository {
                        project: project.clone(),
                        repository: repo.clone(),
                    },
                    "settings",
                    1,
                    1,
                    json!({"values": values}),
                )?;
            }
            let previous = tx.work().feature_plan(&root.0)?.map(|slot| slot.revision);
            let repos: Vec<_> = refs.iter().map(|(repo, _, _, _)| repo).collect();
            tx.work().put_feature_plan(
                &StoredFeaturePlan {
                    feature_id: root.0,
                    revision: previous.map_or(1, |r| r + 1),
                    approved: Some(
                        json!({"draft": {"content":evidence,"acceptance":[],"repositoryIds":repos,
                    "goals":[],"requirements":[],"acceptanceTests":[]},"digest":plan,
                    "planRevision":1,"proposalId":"approved-feature-plan"}),
                    ),
                    approved_by: Some(actor),
                    approved_at_ms: Some(now),
                    pending: None,
                    pending_revision: None,
                },
                previous,
            )
        }
    });
    json!({"protocol":PROTOCOL,"deliveryId":"fixture-delivery","rootId":"root-f","kind":"Feature","revision":"1",
        "approvedScopeDigest":plan,"dependencies":[],
        "repositories":diffs.iter().enumerate().map(|(i,(repo,_,base,head))| json!({
            "repositoryId":repo,"pullRequestId":format!("fixture-pr-link-{i}"),"baseRef":"refs/heads/main",
            "expectedHead":{"format":"Sha1","hex":head},"observedBase":{"format":"Sha1","hex":base},
            "reviewSource":if i == 0 {"GitHubAutomated"} else {"InAppIndependent"},
            "mergeMethod":"Squash","evidence":evidence,"policyRevision":"1"
        })).collect::<Vec<_>>()
    })
}

pub(super) async fn await_native_fallback(fx: &Fx, operation: &OperationId) {
    fx.h.advance(2_000);
    tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            let ready = read(&*fx.store, |s| {
                let operation = s
                    .operations()
                    .operation(operation)?
                    .expect("review request");
                let id = serde_json::from_value(operation.payload["reviewId"].clone()).unwrap();
                let row = s.git().code_review(&id)?.expect("review state");
                let rounds = row.body["final_rounds"].as_array().unwrap();
                assert_eq!(rounds.len(), 2);
                Ok(rounds
                    .iter()
                    .all(|round| round["fallback_requested"] == true))
            });
            if ready {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("native effect authorizes the local fallback");
}

pub(super) fn activate_native_reviewer(fx: &Fx, agents: &Arc<AgentService>) {
    let act = fx.launch("source-review-supervisor");
    let root = rid("root-f");
    let host = principal(&*fx.store, "host", PrincipalKind::Host);
    let project = ProjectId(id("project-a"));
    fx.tx({
        let agents = agents.clone();
        let store = fx.store.clone();
        move |_, tx| {
            let coordinator = agents
                .materialize_primary(tx, &host, &act.id, act.owner_epoch)
                .map_err(devworks_core::services::kernel::Failure::into_storage)?;
            let assignment = tx
                .runs()
                .assignment(&coordinator.assignment_id)?
                .expect("primary");
            let session = tx
                .sessions()
                .session(&assignment.session_id)?
                .expect("primary session");
            let ctx = devworks_core::context::HostIngress::new(&*store)
                .context(
                    session.agent_id,
                    PrincipalKind::Agent,
                    id("fixture-code-review-coordinator"),
                    id("agent-turn"),
                    host.restore_epoch().clone(),
                    host.policy_revision().clone(),
                )
                .with_session(session.id)
                .with_lineage(Some(project), Some(root), Some(assignment.id))
                .with_activation(act.id.clone(), act.owner_epoch);
            let reviewer = devworks_core::services::reviews::schedule_local(tx, &agents, &ctx)
                .map_err(devworks_core::services::kernel::Failure::into_storage)?
                .expect("native bound CodeReviewer");
            agents
                .activate_child(tx, &host, &reviewer.assignment_id, &act.id, act.owner_epoch)
                .map_err(devworks_core::services::kernel::Failure::into_storage)?
                .expect("native reviewer runs under its original parent activation");
            Ok(())
        }
    });
}

pub(super) async fn prove_projection(
    fx: &Fx,
    app: &Arc<devworks_engine::Runtime>,
    fallback: bool,
    change: Option<ProjectionChange>,
) {
    let artifacts = app.artifacts();
    let project = ProjectId(id("project-a"));
    let root = rid("root-f");
    let proposal = id("managed-code-review-change");
    fx.tx({
        let proposal = proposal.clone();
        move |_, tx| {
            let key="routing.managedAuto";
            let base = tx.configuration().current(&ConfigScope::Workspace, "settings")?
                .map_or(1, |r| r.revision);
            tx.configuration().stage(NewProposal{id:proposal,scope:ConfigScope::Workspace,namespace:"settings".into(),
                base_revision:base,author:ActorId(id("agent-a")),body:json!({"entries":[{"key":key,
                    "value":{"schema":devworks_core::settings::catalog::descriptor(key).unwrap().schema_ref(),"value":true}}]})})?;
            Ok(())
        }
    });
    let (assignment, session, act, brief) = read(&*fx.store, |s| {
        let a = root_assignments(s.runs(), &root, true)?
            .into_iter()
            .find(|a| {
                s.runs()
                    .agent_assignment_context(&a.id)
                    .unwrap()
                    .is_some_and(|ctx| ctx.role_id.as_str() == AgentRole::CodeReviewer.as_str())
            })
            .expect("native code reviewer");
        let session = s
            .sessions()
            .session(&a.session_id)?
            .expect("review session");
        let act = s
            .runs()
            .activation(a.execution_id.as_ref().unwrap())?
            .expect("review activation");
        let brief = s.runs().agent_assignment_context(&a.id)?.unwrap().brief;
        Ok((a.id, session, act, brief))
    });
    let parent = devworks_core::context::HostIngress::new(&*fx.store)
        .context(
            session.agent_id,
            PrincipalKind::Agent,
            id("fixture-source-reviewer"),
            id("agent-turn"),
            Counter::new(fx.store.info().restore_epoch).unwrap(),
            Revision::new(1).unwrap(),
        )
        .with_session(session.id)
        .with_lineage(
            Some(project.clone()),
            Some(root.clone()),
            Some(assignment.clone()),
        )
        .with_activation(act.id, act.owner_epoch);
    let original = read(&*fx.store, |s| bound_local_review(s, &parent)).expect("bound real review");
    assert_eq!(original.input.source_artifacts.len(), 2);
    if fallback {
        let row = read(&*fx.store, |s| {
            s.git().code_review(&original.input.review_id)
        })
        .unwrap();
        assert_eq!(row.body["target"]["kind"], "PullRequests");
        assert_pull_sources(&row.body);
    }
    let unrelated = private_artifact(fx, artifacts, b"unrelated requester material");
    assert!(
        artifacts
            .read_exact(&*fx.store, &parent, &unrelated, 4096)
            .is_err()
    );
    let person = fx
        .user
        .clone()
        .with_lineage(Some(project.clone()), None, None);
    let owner = ManagedAssignments::new(
        fx.store.clone(),
        artifacts.clone(),
        Arc::new(InferenceRouter::new(
            fx.h.ids.clone(),
            fx.h.clock(),
            Arc::new(devworks_core::ports::router::NoConnections),
        )),
        Arc::new(SqliteManagedProfiles::new(
            fx.h.root.clone(),
            fx.h.clock(),
            fx.h.ids.clone(),
        )),
        fx.h.ids.clone(),
    );
    let case = FrozenTrial::freeze(TrialCase {
        source: "issued code review".into(),
        task: brief,
        captured_at_ms: 1,
        files: Default::default(),
        source_files: Default::default(),
        new_paths: Default::default(),
        read_only: true,
        checks_pass: true,
        review_approved: false,
        grade: Grade {
            expected_answer: "private grader marker".into(),
            accepted_answers: vec![],
            expected_files: Default::default(),
            require_delivery: false,
            private_resources: [Resource::Artifact(unrelated.artifact_id.as_str().into())].into(),
        },
    })
    .unwrap();
    if matches!(change, Some(ProjectionChange::Execute)) {
        crate::managed_effects::execute_code_reviewer(
            fx,
            app.clone(),
            &person,
            &case,
            proposal,
            assignment,
        )
        .await;
        return;
    }
    let campaign = id("managed-code-review-fixture");
    let sealed = |digest: &Digest| {
        read(&*fx.store, |s| {
            let key = format!("managed/render/{}", digest.as_str());
            let count = s
                .evals()
                .eval_evidence(&project, &campaign, &key)?
                .unwrap()
                .as_u64()
                .unwrap();
            let mut payload = String::new();
            for i in 0..count {
                let chunk = s
                    .evals()
                    .eval_evidence(&project, &campaign, &format!("{key}/{i}"))?
                    .unwrap();
                payload.push_str(chunk.as_str().unwrap());
            }
            Ok(payload)
        })
    };
    let mut profiles = Vec::new();
    for arm in [Arm::Baseline, Arm::Candidate] {
        let profile = owner
            .open(
                &person,
                campaign.clone(),
                proposal.clone(),
                assignment.clone(),
                &case,
                id("check"),
                arm,
                1,
            )
            .await
            .unwrap();
        let profile =
            if matches!(change, Some(ProjectionChange::Superseded)) && arm == Arm::Candidate {
                let previous_activation = profile.actor().activation().unwrap().0.clone();
                let previous_session = profile.actor().session_id().cloned();
                let previous_assignment = profile.agent().assignment_id.clone();
                let previous_task = profile.agent_input().clone();
                drop(profile);
                let reopened = Arc::new(
                    owner
                        .open(
                            &person,
                            campaign.clone(),
                            proposal.clone(),
                            assignment.clone(),
                            &case,
                            id("check"),
                            arm,
                            1,
                        )
                        .await
                        .unwrap(),
                );
                assert!(reopened.revalidate().await.is_err());
                let authorization = reopened.restart_request().await.unwrap();
                let current = reopened
                    .continue_before_first_effect(&person, &authorization)
                    .await
                    .unwrap();
                assert_ne!(
                    current.actor().activation().unwrap().0,
                    &previous_activation
                );
                assert_eq!(current.actor().session_id(), previous_session.as_ref());
                assert_eq!(current.agent().assignment_id, previous_assignment);
                assert_eq!(current.agent_input(), &previous_task);
                current
            } else {
                profile
            };
        profile.revalidate().await.unwrap();
        let child = read(&**profile.store(), |s| {
            bound_local_review(s, profile.actor())
        })
        .expect("native child review");
        assert_eq!(child.input, original.input);
        if fallback {
            let row = read(&**profile.store(), |s| {
                s.git().code_review(&child.input.review_id)
            })
            .unwrap();
            assert_pull_sources(&row.body);
        }
        assert_eq!(
            profile.agent().role_id.as_str(),
            AgentRole::CodeReviewer.as_str()
        );
        for source in &child.input.source_artifacts {
            assert!(
                profile
                    .artifacts()
                    .read_exact(&**profile.store(), profile.actor(), &source.reference, 4096)
                    .is_err()
            );
        }
        assert!(
            profile
                .artifacts()
                .read_exact(&**profile.store(), profile.actor(), &unrelated, 4096)
                .is_err()
        );
        let classifier = sealed(profile.classifier_rendered_input());
        assert!(
            classifier.contains("Assigned role: CodeReviewer")
                && classifier.contains("Rubric version")
        );
        assert_ne!(
            profile.classifier_rendered_input(),
            profile.classifier_input()
        );
        let review = sealed(profile.agent_input());
        assert!(
            !classifier.contains("saved_review_source")
                && !classifier.contains("second_review_source")
        );
        assert!(review.contains("Independently review these exact Git diffs"));
        let first = review.find("+fn saved_review_source").expect("first patch");
        let second = review
            .find("+fn second_review_source")
            .expect("second patch");
        assert!(first < second);
        assert!(
            !review.contains("private grader marker")
                && !review.contains("unrelated requester material")
        );
        profiles.push(profile);
    }
    assert_eq!(profiles[0].agent_input(), profiles[1].agent_input());
    assert_eq!(
        profiles[0].classifier_input(),
        profiles[1].classifier_input()
    );
    if let Some(change) = change {
        let selected = original.input.source_artifacts[0].reference.clone();
        let user = fx.user.clone();
        fx.tx(move |_, tx| match change {
            ProjectionChange::Execute => unreachable!("the full execution returned above"),
            ProjectionChange::Superseded => {
                let mut row = tx.git().code_review(&original.input.review_id)?.unwrap();
                let prior = row.revision;
                row.revision += 1;
                row.body["value"]["revision"] = json!(row.revision.to_string());
                tx.git().put_code_review(&row, Some(prior))
            }
            ProjectionChange::Misattributed => {
                let mut row = tx.git().code_review(&original.input.review_id)?.unwrap();
                let prior = row.revision;
                row.revision += 1;
                row.body["value"]["revision"] = json!(row.revision.to_string());
                let sources = row.body["source_artifacts"].as_array_mut().unwrap();
                let first = sources[0]["reference"].clone();
                sources[0]["reference"] = sources[1]["reference"].clone();
                sources[1]["reference"] = first;
                tx.git().put_code_review(&row, Some(prior))
            }
            ProjectionChange::PullChanged => {
                let now = tx.now_ms();
                tx.github()
                    .append_github_observation(&StoredGithubObservation {
                        id: id("fixture-changed-pull"),
                        repository_id: id("fixture-github-0"),
                        kind: "PullRequest".into(),
                        subject_id: "1".into(),
                        remote_revision: "2".into(),
                        url: "https://github.com/fixture/review-git-repository/pull/1".into(),
                        head: Some("b".repeat(40)),
                        payload: json!({"state":"open","baseRef":"main","baseHead":"a".repeat(40)}),
                        observed_at_ms: now + 1,
                        source_updated_at_ms: Some(now + 1),
                    })?;
                Ok(())
            }
            ProjectionChange::Removed => {
                let now = tx.now_ms();
                tx.artifacts().tombstone_version(&selected.version_id, now)
            }
            ProjectionChange::Revoked => {
                let principal = tx.authority().principal(parent.principal())?.unwrap();
                devworks_core::authority::service::revoke_principal(
                    tx,
                    &user,
                    parent.principal(),
                    principal.revision,
                )
                .unwrap();
                Ok(())
            }
        });
        if matches!(
            change,
            ProjectionChange::Misattributed | ProjectionChange::PullChanged
        ) {
            assert!(
                matches!(
                    read(&*fx.store, |s| Ok(FrozenAssignment::capture(
                        s,
                        &person,
                        &assignment
                    ))),
                    Err(StorageError::ScopeDenied)
                ),
                "native source authentication must reject {change:?}",
            );
        }
        for profile in profiles {
            assert!(
                profile.revalidate().await.is_err(),
                "an existing managed arm accepted {change:?}",
            );
        }
    }
}

fn assert_pull_sources(review: &Value) {
    let sources = review["value"]["sources"].as_array().unwrap();
    for kind in ["InAppFallback", "InAppIndependent"] {
        assert!(
            sources.iter().any(|source| source["sourceKind"] == kind
                && source["state"] == "Running"
                && source["runId"].is_string()),
            "missing native running source {kind}"
        );
    }
}
