use super::*;
use devworks_core::context::InvocationContext;
use devworks_core::ports::files::SourceOrigin;
use devworks_core::protocol::Id;
use devworks_core::services::{effect::JournaledEffect, releases::DeliveryService};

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
}
struct Wire {
    sha: String,
    state: Mutex<State>,
}
impl HttpTransport for Wire {
    fn send(&self, request: &HttpRequest) -> Result<HttpResponse, HttpError> {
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
                    .then(|| asset())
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
                    "state":if state.deployed {"success"} else {"in_progress"}}])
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
    json!({"id":73,"name":"release.bin","state":"uploaded","size":BYTES.len(),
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
    // Materialize a real immutable artifact through the same native work-output capture as
    // a production task. The main revision and its source record came from the actual merge.
    let dir = h.root.join("release-output");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("release.bin"), BYTES).unwrap();
    let sources = Arc::new(HostArtifactSources::new(h.clock(), h.ids.clone()));
    let host = principal(store.as_ref(), "release-host", PrincipalKind::Host);
    sources
        .register_work_output(
            &host,
            &id("release-output"),
            human.principal(),
            project,
            Some(root.clone()),
            &dir,
            "release.bin",
            SourceOrigin {
                repository_id: Some(id("second")),
                repository_revision: Some(revision.into()),
                original_name: Some("release.bin".into()),
            },
        )
        .unwrap();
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
    let capture = json!({"protocol":"1.0-draft.1","requestKey":"capture-release-artifact","command":{
        "kind":"Save","projectId":project,"title":"Release test","mediaType":"application/octet-stream",
        "source":{"kind":"WorkOutput","fileHandle":"release-output"},
        "expectedDigest":devworks_core::fingerprint::sha256_hex(BYTES),"expectedBytes":BYTES.len().to_string(),
    }});
    let capture = gateway
        .command(
            human,
            "artifacts.save",
            capture.to_string().as_bytes(),
            artifacts.clone(),
        )
        .unwrap();
    let CommandReply::Recorded { receipt, .. } = capture else {
        panic!("{capture:?}");
    };
    let DomainDecision::Applied {
        result: OperationResult::ArtifactsSave { value },
    } = receipt.decision
    else {
        panic!("{:?}", receipt.decision);
    };
    let reference = value.artifact.clone();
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
    let user = human
        .clone()
        .with_lineage(Some(project.clone()), None, None);
    let issue = |op: &str,
                 action: &str,
                 key: &str,
                 destination: &str,
                 revision: &str,
                 policy: &str| {
        let frame = json!({"protocol":"1.0-draft.1","requestKey":key,"action":action,
            "repositoryId":"second","expectedRevision":{"format":"Sha1","hex":revision},
            "version":VERSION,"destinationId":destination,"artifact":reference,"expectedPolicyRevision":policy});
        let reply = gateway
            .command(&user, op, frame.to_string().as_bytes(), make_service())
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
    let operation = begin(store.as_ref(), &publish);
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

    let deploy_id = prepare("prepare-deploy", "staging", "1");
    assert_ne!(release_id, deploy_id);
    let deploy = approve_deployment(
        h,
        &gateway,
        store,
        &user,
        make_service(),
        &deploy_id,
        json!({"action":"Deploy","repositoryId":"second","expectedRevision":{"format":"Sha1","hex":revision},
            "version":VERSION,"destinationId":"staging","artifact":reference,"expectedPolicyRevision":"1"}),
    );
    let operation = begin(store.as_ref(), &deploy);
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
    wire.state.lock().unwrap().deployed = true;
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

fn approve_deployment(
    h: &Harness,
    gateway: &Gateway<'_>,
    store: &Arc<dyn ApplicationStore>,
    human: &InvocationContext,
    service: Arc<DeliveryService>,
    release_id: &Id,
    input: Value,
) -> OperationId {
    use devworks_core::context::HostIngress;
    use devworks_core::services::{
        UseCases,
        approvals::{
            ApprovalCatalog, ApprovalService, ResumePreparation, owner_preview::NativeOwnerPreviews,
        },
        runs::ControlService,
    };
    const OP: &str = "releases.deploy";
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
    let raw = devworks_core::services::approvals::requests::frame(
        OP,
        1,
        &input,
        "deploy-without-consent",
    )
    .unwrap();
    let reply = gateway
        .command(&agent, OP, raw.to_string().as_bytes(), service.clone())
        .unwrap();
    assert!(
        !matches!(&reply,CommandReply::Recorded {receipt,..} if matches!(receipt.decision,DomainDecision::Accepted {..})),
        "{reply:?}"
    );
    let cases = UseCases::new().with_releases(service.clone());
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
