use super::workspace_reply::workspace_ports;
use super::*;
use devworks_core::context::HostIngress;
use devworks_core::protocol::{
    Counter,
    provider::{ArtifactRef, EndpointProfile, NativeBinding},
    records::RouteChoice,
};
use devworks_core::providers::capabilities::{Capabilities, EffortEncoding};
use devworks_core::services::artifacts::{host::HostArtifactPublication, version_ref};
use devworks_core::services::usage::host::DriveOutcome;
use devworks_engine::agent_turns::{plan_generation, publish_first_context};

#[derive(Default)]
struct ManagedWire(Mutex<Vec<Value>>);

impl StreamingHttp for ManagedWire {
    fn open(
        &self,
        request: &HttpRequest,
        _: &StreamLimits,
        _: &Cancellation,
    ) -> Result<Box<dyn HttpStream>, TransportError> {
        self.0
            .lock()
            .unwrap()
            .push(serde_json::from_slice(request.body.as_ref().unwrap()).unwrap());
        let body = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Input received\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        Ok(Box::new(AgentStream {
            head: ResponseHead {
                status: 200,
                headers: vec![("content-type".into(), "text/event-stream".into())],
            },
            body: Some(body.as_bytes().to_vec()),
        }))
    }
}

fn attachment(
    app: &devworks_engine::Runtime,
    f: &Fx,
    media: &'static str,
    bytes: &[u8],
) -> ArtifactRef {
    let store = app.store();
    let artifacts = app.artifacts();
    let staged = artifacts
        .stage_host_bytes(store.as_ref(), bytes, json!({"kind":"ChatFixture"}))
        .unwrap()
        .unwrap();
    let pending = staged.clone();
    let writer = artifacts.clone();
    let owner = f.user.principal().clone();
    let saved = run_write(store.as_ref(), WriteOptions::observed(), move |tx| {
        writer.commit_host_bytes_in_scope(
            tx,
            &pending,
            HostArtifactPublication {
                title: "Chat attachment",
                media_type: media,
                provenance: json!({"kind":"ChatFixture"}),
                scope: ArtifactScope::Project(ProjectId(id("project-a"))),
                owner,
            },
        )
    });
    artifacts.settle_host_bytes(store.as_ref(), &staged, saved.is_ok());
    version_ref(&saved.unwrap())
}

fn route(
    app: &devworks_engine::Runtime,
    f: &Fx,
    session: &Id,
    operation: &str,
    mut body: Value,
) -> RouteChoice {
    body["kind"] = json!(operation);
    body["sessionId"] = json!(session);
    body["intent"] = json!({"kind":"Model","modelId":"watch-model"});
    let frame = json!({
        "mode":"Command","protocol":PROTOCOL,"schemaRevision":3,"requestKey":f.key(),"body":body
    });
    let result = applied(
        &app.command(&f.user, operation, frame.to_string().as_bytes())
            .unwrap(),
    );
    serde_json::from_value(result).unwrap()
}

#[test]
fn managed_chat_sends_the_saved_attachments_and_effort_using_the_current_pin() {
    let _native_case = native_runtime_case();
    let f = Fx::new();
    seed_local_route(&f);
    f.tx(|_, tx| {
        let mut model = tx.router().route_model(&id("watch-model"))?.unwrap();
        let expected = model.revision;
        model.revision += 1;
        model.image_input = true;
        model.efforts = vec!["High".into()];
        model.context_tokens = Some(128_000);
        tx.router().put_route_model(&model, Some(expected))
    });
    let wire = Arc::new(ManagedWire::default());
    let mut ports = workspace_ports(&f, wire.clone());
    let mut capability = Capabilities::unknown(NativeBinding {
        connection_id: id("watch-connection"),
        account_revision: Revision::new(1).unwrap(),
        endpoint_profile: EndpointProfile::CompatibleChat,
        model_id: id("watch-model"),
        context_epoch: Counter::new(0).unwrap(),
    });
    capability.efforts.push("high".into());
    capability.effort_encodings.insert(
        "high".into(),
        EffortEncoding::ReasoningEffort {
            value: "high".into(),
        },
    );
    ports
        .config
        .providers
        .as_mut()
        .unwrap()
        .capabilities
        .push(capability);

    runtime().block_on(async {
        let app = Arc::new(boot(ports).await.unwrap());
        applied(&f.start(&f.user, "root-i", 1, 1));
        let activation = f.launch("chat-coordinator");
        let execution = activation.id.clone();
        let owner_epoch = activation.owner_epoch;
        let host = principal(&*f.store, "chat-host", PrincipalKind::Host);
        let agents = AgentService::new(f.h.ids.clone(), f.service.clone());
        let primary = f.tx(move |_, tx| {
            agents
                .materialize_primary(tx, &host, &execution, owner_epoch)
                .map_err(|error| StorageError::InvalidRecord(format!("primary: {error:?}")))
        });
        let assignment = read(&*f.store, |s| s.runs().assignment(&primary.assignment_id)).unwrap();
        let session = read(&*f.store, |s| s.sessions().session(&assignment.session_id)).unwrap();
        let context = HostIngress::new(&*f.store)
            .context(
                session.agent_id.clone(),
                PrincipalKind::Agent,
                id("chat-invocation"),
                id("chat-ingress"),
                Counter::new(f.store.info().restore_epoch).unwrap(),
                Revision::new(1).unwrap(),
            )
            .with_session(session.id.clone())
            .with_lineage(
                session.project_id.clone(),
                session.root_id.clone(),
                Some(assignment.id.clone()),
            )
            .with_activation(activation.id.clone(), owner_epoch);
        let first = route(
            &app,
            &f,
            &session.id,
            "router.route",
            json!({
                "expectedContextEpoch":"0", "expectedPinRevision":"0", "effort":"Default",
                "requiredCapabilities":["tools"]
            }),
        );
        let (head, binding) =
            publish_first_context(app.turn_engine(), &context, &primary, &first).unwrap();
        let sid = session.id.clone();
        let assignment_id = assignment.id.clone();
        let execution = activation.id.clone();
        let turn = f.tx(move |service, tx| {
            service
                .begin_turn(tx, &sid, &assignment_id, &execution, owner_epoch)?
                .map_err(|fence| StorageError::InvalidRecord(format!("turn: {fence:?}")))
        });
        let stale_invocation =
            plan_generation(app.turn_engine(), &context, &first, &binding, &head).unwrap();
        let chosen = route(
            &app,
            &f,
            &session.id,
            "router.pin",
            json!({
                "expectedPinRevision":first.pin_revision, "effort":"High"
            }),
        );
        assert_ne!(first.pin_revision, chosen.pin_revision);
        let stale_plan = plan_generation(app.turn_engine(), &context, &first, &binding, &head);
        assert!(
            matches!(stale_plan, Err(StorageError::RevisionConflict(conflict))
            if conflict.expected == first.pin_revision && conflict.current == chosen.pin_revision)
        );
        let refused = app
            .produce_and_dispatch_native_turn(stale_invocation, None)
            .await
            .unwrap();
        assert!(matches!(
            refused.provider.accounting,
            DriveOutcome::Refused(_)
        ));
        assert!(wire.0.lock().unwrap().is_empty());
        let sid = session.id.clone();
        f.tx(move |service, tx| {
            service
                .end_turn(tx, &sid, &turn.turn_id, true)?
                .map_err(|fence| StorageError::InvalidRecord(format!("turn end: {fence:?}")))
        });

        let text = attachment(&app, &f, "text/plain", b"detail for the issue");
        // A one-pixel PNG; the scripted provider checks the actual data URL.
        let png = [
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1,
            8, 4, 0, 0, 0, 181, 28, 12, 2, 0, 0, 0, 11, 73, 68, 65, 84, 120, 218, 99, 252, 255, 31,
            0, 3, 3, 2, 0, 239, 163, 41, 91, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
        ];
        let image = attachment(&app, &f, "image/png", &png);
        let frame = json!({"protocol":PROTOCOL,"schemaRevision":2,"requestKey":f.key(),
            "sessionId":session.id,"expectedSessionRevision":session.revision.to_string(),
            "content":[{"kind":"Text","text":"Review the saved attachments."},
                {"kind":"Attachment","artifact":text},{"kind":"Attachment","artifact":image}]});
        applied(
            &app.command(
                &f.user,
                "sessions.append_message",
                frame.to_string().as_bytes(),
            )
            .unwrap(),
        );
        let (_stop_tx, stop) = tokio::sync::watch::channel(false);
        let end = NativeAgentTurnExecutor::new(&app)
            .run(context, primary, stop)
            .await;
        assert!(
            matches!(
                end,
                LaunchEnd::Finished {
                    outcome: ActivationOutcome::Completed,
                    ..
                }
            ),
            "{end:?}"
        );
        {
            let requests = wire.0.lock().unwrap();
            let [request] = requests.as_slice() else {
                panic!("one current generation: {requests:?}")
            };
            assert_eq!(request["model"], "fixture-model");
            assert_eq!(request["reasoning_effort"], "high");
            let material = request["messages"].to_string();
            assert!(material.contains("Review the saved attachments."));
            assert!(material.contains(text.artifact_id.as_str()));
            assert!(material.contains(text.version_id.as_str()));
            assert!(material.contains("data:image/png;base64,iVBORw0KGgo"));
        }
        app.shutdown().await;
    });
}
