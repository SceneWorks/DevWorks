use super::*;
use devworks_core::context::InvocationContext;
use devworks_core::ports::http::HttpExchange;
use devworks_core::protocol::{DomainErrorCode, Id};
use devworks_core::services::{
    effect::JournaledEffect,
    releases::{BuildArtifactRequest, DeliveryService},
};

const BYTES: &[u8] = b"native release content";
const VERSION: &str = "v1.4.2-fixture";

#[derive(Default)]
struct State {
    writes: Vec<String>,
    tag: bool,
    draft: Option<bool>,
    note: String,
    asset: bool,
    asset_visible: bool,
    deployment: Option<Value>,
    deployed: bool,
    untrusted_status: bool,
}
struct Wire {
    sha: String,
    state: Mutex<State>,
}
impl HttpTransport for Wire {
    fn send_with_headers(&self, request: &HttpRequest) -> Result<HttpExchange, HttpError> {
        assert_eq!(
            request.url,
            "https://api.github.com/repos/o/second/actions/artifacts/123/zip"
        );
        assert_eq!(
            request.header_value("Authorization"),
            Some("Bearer test-private-token")
        );
        Ok(HttpExchange {
            response: HttpResponse {
                status: 302,
                body: Vec::new(),
            },
            headers: vec![(
                "location".into(),
                "https://productionresultssa9.blob.core.windows.net/build/archive?test=fixture"
                    .into(),
            )],
        })
    }
    fn send(&self, request: &HttpRequest) -> Result<HttpResponse, HttpError> {
        if request
            .url
            .starts_with("https://productionresultssa9.blob.core.windows.net/")
        {
            assert!(request.header_value("Authorization").is_none());
            assert_eq!(request.max_response_bytes, BYTES.len());
            return Ok(HttpResponse {
                status: 200,
                body: BYTES.to_vec(),
            });
        }
        assert_eq!(
            request.header_value("Authorization"),
            Some("Bearer test-private-token")
        );
        let target = request.url.split('?').next().unwrap();
        let path = target
            .split_once("://")
            .unwrap()
            .1
            .split_once('/')
            .unwrap()
            .1;
        let path = path
            .strip_prefix("repos/o/second")
            .expect("bound repository");
        let mut state = self.state.lock().unwrap();
        let mut status = 200;
        let response = match (request.method, path) {
            (Method::Get, "") => {
                json!({"id":11,"full_name":"o/second","permissions":{"push":true},"archived":false,"disabled":false})
            }
            (Method::Get, "/actions/artifacts/123") => json!({
                "id":123,"name":"release","expired":false,"size_in_bytes":BYTES.len(),
                "digest":format!("sha256:{}",devworks_core::fingerprint::sha256_hex(BYTES)),
                "workflow_run":{"id":456,"repository_id":11,"head_repository_id":11,"head_sha":self.sha}
            }),
            (Method::Get, "/actions/runs/456") => json!({
                "id":456,"repository":{"id":11},"head_repository":{"id":11},"head_sha":self.sha,
                "status":"completed","conclusion":"success"
            }),
            (Method::Get, "/environments/staging/variables/DEVWORKS_DEPLOYMENT_EXECUTOR") => {
                json!({"name":"DEVWORKS_DEPLOYMENT_EXECUTOR","value":"72"})
            }
            (Method::Get, "/environments/windows-signing") => {
                json!({"id":63,"name":"windows-signing"})
            }
            (
                Method::Get,
                "/environments/windows-signing/variables/DEVWORKS_DEPLOYMENT_EXECUTOR",
            ) => {
                status = 404;
                json!({})
            }
            (Method::Get, "/environments/staging") => json!({"id":62,"name":"staging"}),
            (Method::Get, "/git/ref/heads/main") => {
                json!({"ref":"refs/heads/main","object":{"type":"commit","sha":self.sha}})
            }
            (Method::Get, "/git/ref/tags/v1.4.2-fixture") if state.tag => {
                json!({"ref":format!("refs/tags/{VERSION}"),"object":{"type":"commit","sha":self.sha}})
            }
            (Method::Get, "/git/ref/tags/v1.4.2-fixture") => {
                status = 404;
                json!({})
            }
            (Method::Post, "/git/refs") => {
                assert!(!state.tag);
                let body: Value = serde_json::from_slice(request.body.as_ref().unwrap()).unwrap();
                assert_eq!(
                    body,
                    json!({"ref":format!("refs/tags/{VERSION}"),"sha":self.sha})
                );
                state.tag = true;
                state.writes.push("tag".into());
                status = 201;
                json!({"ref":format!("refs/tags/{VERSION}"),"object":{"type":"commit","sha":self.sha}})
            }
            (Method::Get, "/releases") => json!(
                state
                    .draft
                    .map(
                        |draft| json!({"id":41,"tag_name":VERSION,"draft":draft,"body":state.note})
                    )
                    .into_iter()
                    .collect::<Vec<_>>()
            ),
            (Method::Post, "/releases") => {
                assert!(state.tag && state.draft.is_none());
                let body: Value = serde_json::from_slice(request.body.as_ref().unwrap()).unwrap();
                assert_eq!(body["target_commitish"], self.sha);
                assert_eq!(body["tag_name"], VERSION);
                assert_eq!(body["draft"], true);
                state.note = body["body"].as_str().unwrap().to_owned();
                state.draft = Some(true);
                state.writes.push("draft".into());
                status = 201;
                json!({"id":41,"tag_name":VERSION,"draft":true,"body":state.note})
            }
            (Method::Get, "/releases/41/assets") => {
                let rows = (state.asset && state.asset_visible)
                    .then(asset)
                    .into_iter()
                    .collect::<Vec<_>>();
                json!(rows)
            }
            (Method::Post, "/releases/41/assets") => {
                assert!(request.url.starts_with("https://uploads.github.com/"));
                assert_eq!(request.body.as_deref(), Some(BYTES));
                assert!(!state.asset && state.draft == Some(true));
                state.asset = true;
                state.writes.push("asset".into());
                return Err(HttpError::Timeout);
            }
            (Method::Patch, "/releases/41") => {
                assert_eq!(state.draft, Some(true));
                assert!(state.asset && state.asset_visible);
                state.draft = Some(false);
                state.writes.push("publish".into());
                json!({"id":41,"tag_name":VERSION,"draft":false,"body":state.note})
            }
            (Method::Get, "/deployments") => json!(state.deployment.iter().collect::<Vec<_>>()),
            (Method::Post, "/deployments") => {
                let body: Value = serde_json::from_slice(request.body.as_ref().unwrap()).unwrap();
                assert_eq!(body["ref"], self.sha);
                assert_eq!(body["environment"], "staging");
                assert_eq!(body["auto_merge"], false);
                assert_eq!(body["payload"]["actionsArtifactId"], 123);
                assert!(body.get("required_contexts").is_none());
                assert!(state.deployment.is_none());
                let row = json!({"id":94,"sha":self.sha,"environment":"staging","payload":body["payload"]});
                state.deployment = Some(row.clone());
                state.writes.push("deploy".into());
                status = 201;
                row
            }
            (Method::Get, "/deployments/94/statuses") => {
                json!([{"deployment_url":"https://api.github.com/repos/o/second/deployments/94","environment":"staging",
                    "state":if state.deployed {"success"} else {"in_progress"},
                    "creator":{"id":if state.untrusted_status {73} else {72}},
                    "description":format!("DevWorks artifact sha256 {}", devworks_core::fingerprint::sha256_hex(BYTES))}])
            }
            _ => panic!("unexpected publication request: {path}"),
        };
        Ok(HttpResponse {
            status,
            body: response.to_string().into_bytes(),
        })
    }
}

fn asset() -> Value {
    json!({"id":73,"name":"release.zip","state":"uploaded","size":BYTES.len(),
        "digest":format!("sha256:{}",devworks_core::fingerprint::sha256_hex(BYTES))})
}

pub(super) fn exercise(
    h: &Harness,
    store: &Arc<dyn ApplicationStore>,
    human: &InvocationContext,
    project: &ProjectId,
    root: &RootId,
    revision: &str,
) {
    let sources = Arc::new(HostArtifactSources::new(h.clock(), h.ids.clone()));
    let artifacts = Arc::new(ArtifactService::new(
        Arc::new(NativeArtifactFiles::new(
            h.root.clone(),
            h.root.join("cache"),
        )),
        sources,
        Arc::new(NativeFilesystem::new()),
        h.clock(),
        h.ids.clone(),
    ));
    let authority = HostAuthority {
        store: store.as_ref(),
        clock: h.clock.as_ref(),
        protected_branches: &[],
    };
    let gateway = Gateway {
        store: store.as_ref(),
        authority: &authority,
        ids: h.ids.as_ref(),
    };
    let wire = Arc::new(Wire {
        sha: revision.into(),
        state: Mutex::new(State::default()),
    });
    let make_service = || {
        Arc::new(DeliveryService::new(
            store.clone(),
            artifacts.clone(),
            Arc::new(GitHubClient {
                http: wire.clone(),
                secrets: Arc::new(GitHubSecrets),
            }),
            h.ids.clone(),
        ))
    };
    // The invoking context is separate from the completed feature that produced the artifact.
    let scoped_user = human
        .clone()
        .with_lineage(Some(project.clone()), None, None);
    let user = human.clone().with_lineage(None, None, None);
    let build = |revision: &str| BuildArtifactRequest {
        project: project.clone(),
        work: root.clone(),
        repository: id("second"),
        expected_revision: devworks_core::protocol::data::GitOid {
            format: devworks_core::protocol::data::ObjectFormat::Sha1,
            hex: revision.into(),
        },
        artifact_id: 123,
    };
    let releases = make_service();
    assert!(
        releases
            .prepare_build_archive(&user, build(&"a".repeat(40)))
            .is_err()
    );
    let prepared = releases
        .prepare_build_archive(&user, build(revision))
        .unwrap();
    let reference = releases.finish_build_archive(prepared, true).unwrap();
    let repeated = releases
        .finish_build_archive(
            releases
                .prepare_build_archive(&user, build(revision))
                .unwrap(),
            true,
        )
        .unwrap();
    assert_eq!(
        serde_json::to_value(&reference).unwrap(),
        serde_json::to_value(&repeated).unwrap()
    );
    assert_eq!(reference.media_type, "application/zip");
    let issue = |op: &str,
                 action: &str,
                 key: &str,
                 destination: &str,
                 revision: &str,
                 policy: &str| {
        let frame = json!({"protocol":"1.0-draft.1","requestKey":key,"action":action,
            "repositoryId":"second","expectedRevision":{"format":"Sha1","hex":revision},
            "version":VERSION,"destinationId":destination,"artifact":reference,"expectedPolicyRevision":policy});
        let context = if op == "releases.publish" {
            let request = serde_json::from_value(frame.clone()).unwrap();
            devworks_core::context::HostIngress::new(store.as_ref())
                .human_release_context(&user, &request)
                .unwrap()
        } else {
            user.clone()
        };
        let reply = gateway
            .command(&context, op, frame.to_string().as_bytes(), make_service())
            .unwrap();
        let CommandReply::Recorded { receipt, .. } = reply else {
            panic!("{reply:?}");
        };
        receipt.decision
    };
    assert!(matches!(
        issue(
            "releases.prepare",
            "Prepare",
            "reject-stale-artifact",
            "second",
            &"a".repeat(40),
            "1"
        ),
        DomainDecision::Refused { .. }
    ));
    let prepare = |key: &str, destination: &str, policy: &str| {
        let result = issue(
            "releases.prepare",
            "Prepare",
            key,
            destination,
            revision,
            policy,
        );
        let DomainDecision::Applied {
            result: OperationResult::ReleasesPrepare { value },
        } = result
        else {
            panic!("prepare: {result:?}");
        };
        value.id
    };
    let accepted = |decision| match decision {
        DomainDecision::Accepted { operation_id } => operation_id,
        other => panic!("{other:?}"),
    };
    let release_id = prepare("prepare-release", "second", "1");
    assert_eq!(release_id, prepare("prepare-same-release", "second", "1"));
    let publish = accepted(issue(
        "releases.publish",
        "Publish",
        "publish-release",
        "second",
        revision,
        "1",
    ));
    assert_eq!(
        publish,
        accepted(issue(
            "releases.publish",
            "Publish",
            "publish-release-again",
            "second",
            revision,
            "1"
        ))
    );
    let operation = begin_publication(store.as_ref(), &publish);
    assert!(matches!(
        make_service().execute(&operation),
        EffectOutcome::Unknown(_)
    ));
    assert_eq!(wire.state.lock().unwrap().writes, ["tag", "draft", "asset"]);
    assert!(matches!(
        make_service().observe(&operation),
        EffectOutcome::Unknown(_)
    ));
    wire.state.lock().unwrap().asset_visible = true;
    assert!(matches!(
        make_service().observe(&operation),
        EffectOutcome::NotApplied(_)
    ));
    let observed = make_service().execute(&operation);
    assert!(
        matches!(&observed,EffectOutcome::Completed(value)
        if value["result"]["value"]["state"]=="ObservedComplete"),
        "{observed:?}"
    );
    mark_settled(store.as_ref(), &publish, observed);

    assert!(matches!(
        issue(
            "releases.prepare",
            "Prepare",
            "no-windows-signing-deployment",
            "windows-signing",
            revision,
            "1"
        ),
        DomainDecision::Refused { .. }
    ));
    let deploy_id = prepare("prepare-deploy", "staging", "1");
    assert_ne!(release_id, deploy_id);
    let deploy = approve_deployment(
        h,
        &gateway,
        store,
        &scoped_user,
        (make_service(), artifacts.clone()),
        &deploy_id,
        json!({"action":"Deploy","repositoryId":"second","expectedRevision":{"format":"Sha1","hex":revision},
            "version":VERSION,"destinationId":"staging","artifact":reference,"expectedPolicyRevision":"1"}),
    );
    let operation = begin_publication(store.as_ref(), &deploy);
    assert!(matches!(
        make_service().execute(&operation),
        EffectOutcome::Unknown(_)
    ));
    assert!(matches!(
        make_service().observe(&operation),
        EffectOutcome::Unknown(_)
    ));
    let queue: Id = serde_json::from_value(operation.payload["queue"].clone()).unwrap();
    write(store.as_ref(), move |tx| {
        tx.queue().cancel(&queue)?;
        Ok(())
    })
    .unwrap();
    {
        let mut state = wire.state.lock().unwrap();
        state.deployed = true;
        state.untrusted_status = true;
    }
    assert!(matches!(
        make_service().observe(&operation),
        EffectOutcome::Unknown(_)
    ));
    wire.state.lock().unwrap().untrusted_status = false;
    let observed = make_service().observe(&operation);
    assert!(
        matches!(&observed,EffectOutcome::Completed(value)
        if value["result"]["value"]["deploymentState"]=="ObservedComplete"),
        "{observed:?}"
    );
    mark_settled(store.as_ref(), &deploy, observed);
    assert_eq!(
        wire.state.lock().unwrap().writes,
        ["tag", "draft", "asset", "publish", "deploy"]
    );
    let (project_policy, repository_policy) = write(store.as_ref(), {
        let project = project.clone();
        move |tx| {
            let mut change = |scope, entries: &[(&str, &str)]| {
                let mut current =
                    devworks_core::settings::model::current_layer(tx.configuration(), &scope)?;
                for (key, value) in entries {
                    let descriptor = devworks_core::settings::catalog::descriptor(key).unwrap();
                    current.values.insert(
                        (*key).into(),
                        json!({"schema":descriptor.schema_ref(),"value":value}),
                    );
                }
                tx.configuration()
                    .append_revision(
                        &scope,
                        "settings",
                        current.revision,
                        1,
                        json!({"values":current.values}),
                    )
                    .map(|row| row.revision.to_string())
            };
            change(
                ConfigScope::Workspace,
                &[
                    ("delivery.releasePublishing", "Automatic"),
                    ("delivery.deployment", "Disabled"),
                ],
            )?;
            let project_policy = change(
                ConfigScope::Project(project.clone()),
                &[
                    ("delivery.releasePublishing", "Disabled"),
                    ("delivery.deployment", "Automatic"),
                ],
            )?;
            let repository_policy = change(
                ConfigScope::Repository {
                    project,
                    repository: id("second"),
                },
                &[("delivery.deployment", "AskMe")],
            )?;
            Ok((project_policy, repository_policy))
        }
    })
    .unwrap();
    assert!(matches!(
        issue("releases.publish","Publish","stale-publish-policy","second",revision,"1"),
        DomainDecision::Refused {fault} if fault.code==DomainErrorCode::SourceChanged
    ));
    assert!(matches!(
        issue("releases.publish","Publish","project-disabled-publish","second",revision,&project_policy),
        DomainDecision::Refused {fault} if fault.code==DomainErrorCode::PermissionDenied
    ));
    assert_eq!(
        prepare("repository-deploy-override", "staging", &repository_policy),
        deploy_id
    );
    assert_eq!(wire.state.lock().unwrap().writes.len(), 5);
    let query = json!({"mode":"Query","protocol":"1.0-draft.1","queryId":"inspect-published",
        "body":{"kind":"releases.inspect","releaseId":release_id}});
    let service = make_service();
    let inspected = gateway
        .query(
            &user,
            "releases.inspect",
            query.to_string().as_bytes(),
            service.as_ref(),
        )
        .unwrap();
    assert!(
        matches!(inspected,DomainQueryReply::Result {result:OperationResult::ReleasesInspect {value},..}
        if value.release_url.is_some() && value.state==OperationState::ObservedComplete)
    );
    assert_eq!(
        read(store.as_ref(), |s| s.work().work(&root.0))
            .unwrap()
            .completion
            .as_deref(),
        Some(VERIFIED)
    );
}

fn begin_publication(store: &dyn ApplicationStore, op: &OperationId) -> OperationRecord {
    let op = op.clone();
    write(store, move |tx| {
        use devworks_core::ports::storage::ClaimRequest;
        use devworks_core::services::releases::EFFECT_CONSUMER;
        let row = tx.operations().operation(&op)?.unwrap();
        let queue: Id = serde_json::from_value(row.payload["queue"].clone()).unwrap();
        let claim = tx
            .queue()
            .claim_ready(&ClaimRequest {
                consumer: EFFECT_CONSUMER.into(),
                owner: id("release-fixture-dispatcher"),
                lease_ms: 60_000,
                limit: 25,
            })?
            .into_iter()
            .find(|entry| entry.id == queue)
            .unwrap();
        let attempt = tx.operations().begin_attempt(
            &op,
            row.revision,
            AttemptBinding {
                owner_generation: Some(claim.generation),
                ..AttemptBinding::default()
            },
        )?;
        let row = tx.operations().operation(&op)?.unwrap();
        tx.operations().transition(
            &op,
            row.revision,
            Some(&attempt.fence()),
            OperationState::Dispatching,
            None,
        )
    })
    .unwrap()
}

fn approve_deployment(
    h: &Harness,
    gateway: &Gateway<'_>,
    store: &Arc<dyn ApplicationStore>,
    human: &InvocationContext,
    release_services: (Arc<DeliveryService>, Arc<ArtifactService>),
    release_id: &Id,
    input: Value,
) -> OperationId {
    use devworks_core::context::HostIngress;
    use devworks_core::providers::materialize::SchemaDocuments;
    use devworks_core::services::{
        UseCases,
        approvals::{
            ApprovalCatalog, ApprovalService, ResumePreparation, owner_preview::NativeOwnerPreviews,
        },
        runs::ControlService,
    };
    const OP: &str = "releases.deploy";
    let (service, artifacts) = release_services;
    let store_ref = store.as_ref();
    let project = human.project_id().unwrap().clone();
    let agent = principal(store_ref, "release-agent", PrincipalKind::Agent).with_lineage(
        Some(project.clone()),
        None,
        None,
    );
    write(store_ref, {
        let actor = agent.principal().clone();
        let human = human.clone();
        let project = project.clone();
        move |tx| {
            devworks_core::authority::service::bind_principal(
                tx,
                &human,
                NewPrincipalBinding {
                    actor,
                    kind: PrincipalKind::Agent,
                    role: Some(devworks_core::settings::catalog::AgentRole::Worker),
                    project_id: Some(project),
                    tool_families: None,
                    bound_by: human.principal().clone(),
                },
                None,
            )
            .map_err(|error| StorageError::InvalidRecord(format!("{error:?}")))
        }
    })
    .unwrap();
    let cases = UseCases::new().with_releases(service.clone());
    let schemas = devworks_engine::providers::schemas::RegisteredSchemas::new(
        store.clone(),
        cases.clone(),
        None,
        artifacts,
    );
    let tools = schemas.selected_agent_tools(&agent).unwrap();
    for (name, capability) in [
        ("releases_inspect_query", "devworks-query/releases.inspect"),
        (
            "releases_prepare_command",
            "devworks-command/releases.prepare",
        ),
        (
            "releases_publish_command",
            "devworks-command/releases.publish",
        ),
        (
            "releases_deploy_command",
            "devworks-command/releases.deploy",
        ),
    ] {
        let tool = tools.iter().find(|tool| tool.wire_name == name).unwrap();
        assert_eq!(tool.capability_id.as_str(), capability);
        schemas.tool(&agent, tool).unwrap();
    }
    let query = json!({"mode":"Query","protocol":"1.0-draft.1","queryId":"agent-release-inspect",
        "body":{"kind":"releases.inspect","releaseId":release_id}});
    assert!(matches!(
        cases.query(gateway, &agent, "releases.inspect", query.to_string().as_bytes()).unwrap(),
        DomainQueryReply::Result { result: OperationResult::ReleasesInspect { value }, .. }
          if value.id == *release_id
    ));
    let mut prepare = input.clone();
    prepare["action"] = json!("Prepare");
    let prepare = devworks_core::services::approvals::requests::frame(
        "releases.prepare",
        1,
        &prepare,
        "agent-release-prepare",
    )
    .unwrap();
    let reply = cases
        .command(
            gateway,
            &agent,
            "releases.prepare",
            prepare.to_string().as_bytes(),
        )
        .unwrap();
    assert!(
        matches!(&reply, CommandReply::Recorded { receipt, .. }
        if matches!(&receipt.decision, DomainDecision::Applied { result: OperationResult::ReleasesPrepare { value } }
            if value.id == *release_id)),
        "{reply:?}"
    );

    let mut publish = input.clone();
    publish["action"] = json!("Publish");
    publish["destinationId"] = publish["repositoryId"].clone();
    let publish = devworks_core::services::approvals::requests::frame(
        "releases.publish",
        1,
        &publish,
        "publish-without-consent",
    )
    .unwrap();
    let reply = cases
        .command(
            gateway,
            &agent,
            "releases.publish",
            publish.to_string().as_bytes(),
        )
        .unwrap();
    assert!(
        matches!(&reply, CommandReply::Recorded { receipt, .. }
        if matches!(&receipt.decision, DomainDecision::Refused { fault }
            if fault.code == DomainErrorCode::ApprovalRequired)),
        "{reply:?}"
    );

    let raw = devworks_core::services::approvals::requests::frame(
        OP,
        1,
        &input,
        "deploy-without-consent",
    )
    .unwrap();
    let reply = cases
        .command(gateway, &agent, OP, raw.to_string().as_bytes())
        .unwrap();
    assert!(
        matches!(&reply,CommandReply::Recorded {receipt,..}
            if matches!(&receipt.decision,DomainDecision::Refused { fault }
                if fault.code == DomainErrorCode::ApprovalRequired)),
        "{reply:?}"
    );
    let approvals = Arc::new(
        ApprovalService::new(
            h.ids.clone(),
            h.clock(),
            Arc::new(devworks_core::authority::HostRoles {
                store: store.clone(),
            }),
            Arc::new(ControlService::new(h.ids.clone())),
        )
        .with_catalog(ApprovalCatalog::qualified(&cases))
        .with_owners(Arc::new(
            NativeOwnerPreviews::default().register(service.clone()),
        )),
    );
    let cases = cases.with_approvals(approvals.clone());
    let decoded =
        devworks_core::services::approvals::requests::decode(OP, 1, &input, true).unwrap();
    let request = json!({"mode":"Command","protocol":"1.0-draft.1","requestKey":"propose-exact-deployment",
        "schemaRevision":3,"body":{"kind":"approvals.propose","scope":{"kind":"Project","projectId":project},
        "operationKind":OP,"target":{"id":release_id,"revision":"1"},"contentDigest":decoded.fingerprint.as_str(),
        "summary":"Deploy the prepared artifact","payload":{"kind":"SavedOperation","schemaRevision":"1","input":input}}});
    let proposal = cases
        .command(
            gateway,
            &agent,
            "approvals.propose",
            request.to_string().as_bytes(),
        )
        .unwrap();
    let CommandReply::Recorded { receipt, .. } = proposal else {
        panic!("{proposal:?}");
    };
    let DomainDecision::Applied { result } = receipt.decision else {
        panic!("{:?}", receipt.decision);
    };
    let value = serde_json::to_value(result).unwrap();
    let p = &value["value"];
    let decision = json!({"proposalId":p["id"],"expectedRevision":p["revision"],"contentDigest":p["contentDigest"],
        "decision":"Approve","rationale":"Approve deployment to the exact staging environment"});
    let trusted = HostIngress::new(store_ref)
        .human_decision_context(human, &serde_json::from_value(decision.clone()).unwrap())
        .unwrap();
    let mut body = decision;
    body["kind"] = json!("approvals.record_human_decision");
    let request = json!({"mode":"Command","protocol":"1.0-draft.1","schemaRevision":3,
        "requestKey":"approve-exact-deployment","body":body});
    let reply = cases
        .command(
            gateway,
            &trusted,
            "approvals.record_human_decision",
            request.to_string().as_bytes(),
        )
        .unwrap();
    assert!(
        matches!(&reply,CommandReply::Recorded {receipt,..} if matches!(receipt.decision,DomainDecision::Applied {..})),
        "{reply:?}"
    );
    let approval_id = serde_json::from_value(p["id"].clone()).unwrap();
    let ResumePreparation::Ready(command) =
        approvals.prepare_resume(store_ref, &approval_id).unwrap()
    else {
        panic!("exact approved deployment must be resumable");
    };
    assert_eq!(command.context.principal(), agent.principal());
    let reply = gateway
        .command(&command.context, OP, &command.frame, service)
        .unwrap();
    let CommandReply::Recorded { receipt, .. } = &reply else {
        panic!("{reply:?}");
    };
    let DomainDecision::Accepted { operation_id } = &receipt.decision else {
        panic!("{reply:?}");
    };
    let operation = operation_id.clone();
    approvals
        .settle_resume(store_ref, &command, &Ok(reply))
        .unwrap();
    operation
}
