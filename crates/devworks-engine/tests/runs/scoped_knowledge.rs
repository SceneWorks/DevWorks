//! Real knowledge and convention owners with a pinned native assignment; no model execution.
use super::*;
use devworks_adapters::storage::sqlite::{SqliteConfig, SqliteStore};
use devworks_core::{
    protocol::{
        Counter,
        provider::{Digest, EndpointProfile, NativeBinding},
    },
    providers::instructions::bind_lessons,
    services::{
        artifacts::version_ref,
        evals::{adoption, applicability::*},
        knowledge,
    },
};

fn fixture() -> Fx {
    let h = Harness::new();
    let mut config = SqliteConfig::new(
        h.root.clone(),
        h.clock(),
        h.ids.clone(),
        ActorId(id("host")),
    );
    config.running_image = Some(Digest::try_from("e".repeat(64)).unwrap());
    config.relax_durability_for_tests();
    let store = Arc::new(SqliteStore::open(config).unwrap());
    seed(&h);
    Fx::over(h, store)
}

fn approve(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
    source: &Id,
    revision: &devworks_core::services::evals::trial::SubjectRevision,
    text: &str,
) -> Result<(), StorageError> {
    let d = assignment_decision_in(tx, ctx, None)?.expect("active assignment with automatic pin");
    let model = tx.router().route_model(&d.context.model)?.unwrap();
    let conn = tx.router().connection(&d.connection)?.unwrap();
    let approved = ApprovedRevision {
        candidate: None,
        run: id("confirmed-revision"),
        scope: FrozenScope {
            groups: vec![d.context.clone()],
        },
        build: tx.running_image().unwrap(),
        baseline: adoption::knowledge::delivery_binding(source, revision)?,
        route: RouteBinding {
            model: model.id,
            model_revision: model.revision,
            connection: conn.id,
            connection_revision: conn.revision,
            account_revision: conn.account_revision,
        },
        treatment: Treatment::Text(text.into()),
    };
    append(tx, &d.context.project, source, 0, Some(&approved))
}

#[test]
fn scoped_knowledge_delivers_exact_lesson_and_convention_text_for_the_current_assignment() {
    let _case = native_runtime_case();
    let fx = fixture();
    runtime().block_on(exercise(fx));
}

async fn exercise(fx: Fx) {
    let app = runtime_with(
        &fx,
        Arc::new(Authority),
        Arc::new(Recording::default()),
        |_| {},
    )
    .await;
    let (ctx, _) = pinned_agent_session(&fx);
    let project = ctx.project_id().unwrap().clone();
    let claim = record_lesson(
        &fx,
        &app,
        project.0.as_str(),
        "Original rule.",
        applying(&[], None),
    );
    let artifacts = app.artifacts().clone();
    let staged = artifacts
        .stage_host_bytes(
            &*fx.store,
            b"Original convention.",
            json!({"fixture":"scoped knowledge"}),
        )
        .unwrap()
        .unwrap();
    let pending = staged.clone();
    let setup_ctx = ctx.clone();
    let lesson = claim.clone();
    let owner = fx.tx(move |control, tx| {
        let (execution, epoch) = setup_ctx.activation().unwrap();
        control
            .begin_turn(
                tx,
                setup_ctx.session_id().unwrap(),
                setup_ctx.assignment_id().unwrap(),
                execution,
                epoch,
            )?
            .unwrap();
        let mut pin = tx
            .router()
            .session_pin(setup_ctx.session_id().unwrap())?
            .unwrap();
        pin.intent = json!({"kind":"DevWorksAuto"}).to_string();
        tx.router().put_session_pin(&pin, Some(pin.revision))?;
        let baseline = tx.knowledge().knowledge_claim(&lesson)?.unwrap();
        let history = tx
            .knowledge()
            .knowledge_history_at(&lesson, baseline.revision)?
            .unwrap();
        let revision = adoption::revision(
            baseline.revision,
            &adoption::knowledge::rule_content(&history.snapshot),
        )?;
        approve(
            tx,
            &setup_ctx,
            &lesson,
            &revision,
            "Revised rule.\nPreserve quoting.",
        )?;
        let version = artifacts.commit_host_bytes(
            tx,
            &pending,
            "Convention",
            "text/markdown",
            json!({"fixture":"convention"}),
        )?;
        let row = StoredConvention {
            id: id("exact-convention"),
            scope: KnowledgeScope::Workspace,
            revision: 1,
            slug: "policy".into(),
            title: "Policy".into(),
            parent_id: None,
            sort_order: 0,
            lifecycle: "Active".into(),
            content_ref: Some(json!(version_ref(&version))),
            raw_content_ref: None,
            applicability: vec![],
            provenance: json!({"kind":"Authored","actorId":"user-a"}),
            author_id: ActorId(id("user-a")),
            created_at_ms: 0,
            updated_at_ms: 0,
            legacy_approved: false,
        };
        tx.conventions().create_convention(&row)?;
        let revision = adoption::knowledge::convention_revision(tx.conventions(), &row)?;
        approve(tx, &setup_ctx, &row.id, &revision, "Revised convention.")?;
        Ok(row)
    });
    app.artifacts().settle_host_bytes(&*fx.store, &staged, true);
    let query = |viewer: &InvocationContext, options: Value| {
        let mut body = json!({"kind":"conventions.read","conventionId":owner.id,"scope":{"kind":"Project","projectId":ctx.project_id().unwrap()}});
        body.as_object_mut()
            .unwrap()
            .extend(options.as_object().unwrap().clone());
        let frame = json!({"mode":"Query","protocol":"1.0-draft.1","schemaRevision":3,"queryId":"read-scoped-convention","body":body});
        serde_json::to_value(
            app.query(viewer, "conventions.read", frame.to_string().as_bytes())
                .unwrap(),
        )
        .unwrap()
    };
    let passage = |viewer: &InvocationContext, options: Value| {
        let reply = query(viewer, options);
        let view = &reply["result"]["value"]["view"];
        assert_eq!(view["convention"]["id"], json!(owner.id), "{reply}");
        assert_eq!(view["convention"]["revision"], "1", "{reply}");
        view["passage"].clone()
    };
    assert_eq!(passage(&ctx, json!({}))["text"], "Revised convention.");
    assert_eq!(
        passage(&ctx, json!({"revision":"1"}))["text"],
        "Original convention."
    );
    assert_eq!(passage(&fx.user, json!({}))["text"], "Original convention.");
    let page = passage(&ctx, json!({"maxChars":"8"}));
    assert_eq!(page["text"], "Revised ");
    let next = json!({"maxChars":"8","cursor":page["nextCursor"]});
    assert_eq!(passage(&ctx, next.clone())["text"], "conventi");
    let revert_project = ctx.project_id().unwrap().clone();
    let revert_source = owner.id.clone();
    fx.tx(move |_, tx| append(tx, &revert_project, &revert_source, 1, None));
    assert_eq!(query(&ctx, next)["fault"]["code"], "CursorExpired");
    assert_eq!(passage(&ctx, json!({}))["text"], "Original convention.");

    let base = read(&*fx.store, |read| {
        let selection = knowledge::session_lesson_rules(read, ctx.session_id().unwrap(), &[])?;
        let empty = ProviderContext {
            version: 1,
            instructions: vec![],
            instruction_stamps: vec![],
            skill_stamp: None,
            lesson_stamp: None,
            messages: vec![
                serde_json::from_value(
                    json!({"role":"User","content":[{"kind":"Text","text":"task"}]}),
                )
                .unwrap(),
            ],
            parameters: Default::default(),
        };
        Ok(bind_lessons(empty, &selection.rules, selection.truncated).unwrap())
    });
    let route = NativeBinding {
        connection_id: id("approval-wait-connection"),
        model_id: id("approval-wait-model"),
        account_revision: Revision::new(1).unwrap(),
        context_epoch: Counter::new(1).unwrap(),
        endpoint_profile: EndpointProfile::CompatibleChat,
    };
    let materialize = |phase: &str| {
        read(&*fx.store, |read| {
            let mut material = base.clone();
            let fences = knowledge::apply_scoped_lessons(read, &ctx, phase, &route, &mut material)?;
            material.validate().unwrap();
            Ok((material.instructions[0].text.clone(), fences))
        })
    };
    let phase = read(&*fx.store, |read| {
        Ok(assignment_decision(read, &ctx, None)?
            .unwrap()
            .context
            .phase)
    });
    let unsupported = if phase.as_str() == "implementation" {
        "planning"
    } else {
        "implementation"
    };
    assert!(materialize(unsupported).0.contains("Original rule."));
    let (revised, fences) = materialize(phase.as_str());
    assert!(
        revised.contains(r"Revised rule.\nPreserve quoting."),
        "{revised}"
    );
    assert_eq!(fences.len(), 1);
    let actor = ctx.clone();
    fx.tx(move |_, tx| {
        assert!(devworks_core::services::fences::inference_fences_hold(
            tx, &actor, &fences
        )?);
        append(tx, actor.project_id().unwrap(), &claim, 1, None)?;
        assert!(!devworks_core::services::fences::inference_fences_hold(
            tx, &actor, &fences
        )?);
        Ok(())
    });
    assert!(materialize(phase.as_str()).0.contains("Original rule."));
    app.shutdown().await;
}
