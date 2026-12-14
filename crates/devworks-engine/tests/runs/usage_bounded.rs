//! The usage host's store work follows the request, not history: a streamed frame costs no
//! store read, and recovery visits only attempts that still hold local custody.
use super::*;
use devworks_core::providers::decode::DecodedFrame;
use devworks_core::services::usage::{
    accounting::{Admission, AttemptEnd},
    host::{
        AttemptHost, CloseFailure, CloseReport, OwnedInferenceSink, WriteFence, recovery_candidates,
    },
};

/// A Host attempt request with its own logical request; `n` keeps admissions distinct.
fn host_attempt(
    f: &Fx,
    n: usize,
) -> (
    devworks_core::context::InvocationContext,
    RequestAdmission,
    AttemptRequest,
) {
    host_attempt_for_model(f, n, "usage-model")
}

fn host_attempt_for_model(
    f: &Fx,
    n: usize,
    model: &str,
) -> (
    devworks_core::context::InvocationContext,
    RequestAdmission,
    AttemptRequest,
) {
    let info = f.store.info();
    let context = devworks_core::context::HostIngress::new(f.store.as_ref()).context(
        info.host_actor,
        PrincipalKind::Host,
        id(&format!("bounded-invocation-{n}")),
        id("native-bounded"),
        devworks_core::protocol::Counter::new(info.restore_epoch).unwrap(),
        Revision::new(1).unwrap(),
    );
    let logical = RequestAdmission {
        request_id: id(&format!("bounded-request-{n}")),
        purpose: Purpose::Conversation,
        session_id: None,
        project_id: None,
        root_id: None,
        model_id: id(model),
        connection_id: id("usage-connection"),
        pin_id: None,
        args_digest: "a".repeat(64),
    };
    let request = AttemptRequest {
        admission_key: id(&format!("bounded-admission-{n}")),
        request_id: logical.request_id.clone(),
        actor_id: context.principal().clone(),
        work_id: None,
        job_run_id: None,
        role: "Host".into(),
        query: PriceQuery {
            catalog_model_id: id(model),
            provider_model_id: Some("native-metadata-source".into()),
            connection_id: id("usage-connection"),
            endpoint_profile: "CompatibleChat".into(),
            service_tier: None,
            input_tokens: Some(10),
            cache_write_ttl_ms: None,
            processing_region: None,
            required_modalities: vec!["Text".into()],
        },
        quote: PriceQuote {
            classification: CostClassification::LocalFree,
            connection_revision: Some(1),
            publication_provider: None,
            snapshot_id: None,
            price_revision: None,
            override_revision: None,
            currency: "USD".into(),
            rates: None,
            tariffs: vec![],
            untracked_reason: None,
        },
        price_generation: 1,
        override_revision: 1,
        pricing: PricingContext {
            input_semantics: InputSemantics::Inclusive,
            cache_read_possible: false,
            cache_write_possible: false,
            cache_write_ttl_ms: None,
        },
        selection: AttemptSelection::Conversation {
            intent: RouteIntent::Model {
                model_id: id(model),
            },
            effort: EffortName::Default,
            required_capabilities: vec![],
            pin: None,
        },
        input_tokens: 10,
        output_headroom: 10,
        unit_headroom: vec![],
        expected_context_epoch: None,
        dispatch: None,
        cache_diagnostics: vec![],
    };
    (context, logical, request)
}

/// Streams `frames` text deltas, then completes.
struct StreamingSource {
    frames: usize,
}
impl OwnedInferenceSource for StreamingSource {
    fn start(&mut self, _: &StoredInferenceAttempt) -> Result<(), StorageError> {
        Ok(())
    }
    fn next(&mut self, _: &Cancellation) -> Result<Option<InferenceFrame>, StorageError> {
        if self.frames == 0 {
            return Ok(Some(InferenceFrame::Terminal(AttemptEnd::Completed)));
        }
        self.frames -= 1;
        Ok(Some(InferenceFrame::Output(DecodedFrame::TextDelta {
            block_index: 0,
            content_index: 0,
            text: "x".into(),
        })))
    }
    fn close(&mut self) -> Result<(), StorageError> {
        Ok(())
    }
}
struct DiscardingSink;
impl OwnedInferenceSink for DiscardingSink {
    fn accept(
        &mut self,
        _: &StoredInferenceAttempt,
        _: DecodedFrame,
        _: &WriteFence,
        _: &Cancellation,
    ) -> Result<(), StorageError> {
        Ok(())
    }
    fn finish(
        &mut self,
        _: &StoredInferenceAttempt,
        _: AttemptEnd,
        _: &WriteFence,
    ) -> Result<(), StorageError> {
        Ok(())
    }
}

#[test]
fn denied_publication_preserves_a_closed_local_owner_cancellation() {
    struct ClosedSource {
        cancel: bool,
        deliver_output: bool,
        reported_outcome: Option<AttemptEnd>,
    }

    impl OwnedInferenceSource for ClosedSource {
        fn start(&mut self, _: &StoredInferenceAttempt) -> Result<(), StorageError> {
            Ok(())
        }

        fn next(
            &mut self,
            cancellation: &Cancellation,
        ) -> Result<Option<InferenceFrame>, StorageError> {
            if std::mem::take(&mut self.deliver_output) {
                return Ok(Some(InferenceFrame::Output(DecodedFrame::TextDelta {
                    block_index: 0,
                    content_index: 0,
                    text: "revoked output".into(),
                })));
            }
            if self.cancel {
                cancellation.cancel();
            }
            Ok(None)
        }

        fn close(&mut self) -> Result<(), StorageError> {
            Ok(())
        }

        fn close_with_report(&mut self) -> Result<Option<CloseReport>, CloseFailure> {
            Ok(self.reported_outcome.map(|outcome| CloseReport {
                outcome,
                usage: None,
                failure: None,
            }))
        }
    }

    struct RevokedSink {
        deny_output: bool,
    }

    impl OwnedInferenceSink for RevokedSink {
        fn accept(
            &mut self,
            _: &StoredInferenceAttempt,
            _: DecodedFrame,
            _: &WriteFence,
            _: &Cancellation,
        ) -> Result<(), StorageError> {
            assert!(
                self.deny_output,
                "cancelled source must not publish content"
            );
            Err(StorageError::ScopeDenied)
        }

        fn finish(
            &mut self,
            _: &StoredInferenceAttempt,
            _: AttemptEnd,
            _: &WriteFence,
        ) -> Result<(), StorageError> {
            Err(StorageError::ScopeDenied)
        }
    }

    let _native_case = native_runtime_case();
    for (number, profile, cancel, deny_output, reported_outcome, outcome) in [
        (
            1,
            "EmbeddedLocal",
            true,
            false,
            Some(AttemptEnd::Cancelled),
            AttemptEnd::Cancelled,
        ),
        (
            2,
            "EmbeddedLocal",
            false,
            false,
            Some(AttemptEnd::Cancelled),
            AttemptEnd::UnknownTail,
        ),
        (
            3,
            "EmbeddedLocal",
            true,
            false,
            None,
            AttemptEnd::UnknownTail,
        ),
        (
            4,
            "CompatibleChat",
            true,
            false,
            None,
            AttemptEnd::UnknownTail,
        ),
        (
            5,
            "EmbeddedLocal",
            true,
            false,
            Some(AttemptEnd::Failed),
            AttemptEnd::UnknownTail,
        ),
        (
            6,
            "EmbeddedLocal",
            false,
            true,
            Some(AttemptEnd::Cancelled),
            AttemptEnd::Cancelled,
        ),
        (
            7,
            "CompatibleChat",
            false,
            true,
            None,
            AttemptEnd::UnknownTail,
        ),
    ] {
        let f = Fx::new();
        let (router, model) = if profile == "EmbeddedLocal" {
            let model = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
            (
                router_with_fixture(&f, profile, "embedded-local", model),
                model,
            )
        } else {
            (router(&f), "usage-model")
        };
        let host = AttemptHost::new(f.store.clone(), f.service.clone(), router);
        let (context, logical, mut request) = host_attempt_for_model(&f, number, model);
        request.query.endpoint_profile = profile.into();
        let admission = host
            .admit(context, logical, ReportCategory::Other, request)
            .unwrap();
        let Admission::Admitted { attempt, .. } = admission else {
            panic!("expected admitted {profile} attempt: {admission:?}");
        };
        assert!(matches!(
            host.drive_with_sink(
                attempt.attempt_id.clone(),
                Box::new(ClosedSource {
                    cancel,
                    deliver_output: deny_output,
                    reported_outcome
                }),
                Some(Box::new(RevokedSink { deny_output })),
                Cancellation::new(),
            ),
            Err(StorageError::ScopeDenied)
        ));
        let balance = read(&*f.store, |snapshot| {
            snapshot.usage().attempt_balance(&attempt.attempt_id)
        })
        .unwrap();
        let summary = devworks_core::services::usage::accounting::summary(&balance).unwrap();
        assert!(balance.local_quiescent);
        assert_eq!(summary.cancellation_requested, cancel || deny_output);
        assert_eq!(summary.outcome.as_deref(), Some(outcome.label()));
        assert_eq!(balance.unknown_tail, outcome == AttemptEnd::UnknownTail);
    }
}

#[test]
fn a_stale_assignment_dispatch_releases_the_reservation_in_the_same_boot() {
    use devworks_core::ports::usage::PriceResolver;
    use devworks_core::services::prices::CatalogPriceResolver;

    let _native_case = native_runtime_case();
    let f = Fx::new();
    let router = router(&f);
    seed_usage_prices(&f);
    let host = AttemptHost::new(f.store.clone(), f.service.clone(), router);
    applied(&f.start(&f.user, "root-f", 1, 1));
    let activation = f.launch("usage-supervisor");
    let assignment = f.assign("root-f", "root-f", None, None);
    let begin_turn = || {
        let assignment = assignment.clone();
        let activation = activation.clone();
        f.tx(move |service, tx| {
            service
                .begin_turn(
                    tx,
                    &assignment.session_id,
                    &assignment.id,
                    &activation.id,
                    activation.owner_epoch,
                )
                .map(|gate| gate.unwrap())
        })
    };
    let boot = f.store.info().boot_id;
    let admit = |n, turn: &StoredTurn, generation| {
        let (context, mut logical, mut request) = host_attempt(&f, n);
        let project = ProjectId(id("project-a"));
        let context = context
            .with_lineage(
                Some(project.clone()),
                Some(assignment.root_id.clone()),
                None,
            )
            .with_session(assignment.session_id.clone());
        logical.project_id = Some(project);
        logical.root_id = Some(assignment.work_id.clone());
        logical.session_id = Some(assignment.session_id.clone());
        request.work_id = Some(assignment.work_id.0.clone());
        request.expected_context_epoch = Some(0);
        request.quote = read(f.store.as_ref(), |s| {
            CatalogPriceResolver.quote(s, &request.query)
        });
        request.override_revision = 2;
        request.dispatch = Some(DispatchIdentity {
            root_id: assignment.root_id.clone(),
            execution_id: activation.id.clone(),
            owner_epoch: activation.owner_epoch,
            assignment_id: None,
            assignment_generation: generation,
            turn_id: turn.turn_id.clone(),
            implementation: false,
        });
        host.admit_fenced(context, logical, ReportCategory::Assistant, request, vec![])
            .unwrap()
    };
    let turn = begin_turn();
    let Admission::Admitted { attempt, .. } = admit(1, &turn, assignment.generation) else {
        panic!("initial turn was not admitted");
    };
    let read_balance = || {
        read(f.store.as_ref(), |s| {
            s.usage().attempt_balance(&attempt.attempt_id)
        })
        .unwrap()
    };
    assert_eq!(read_balance().reserved_micro_usd, Some(30));

    let assignment_id = assignment.id.clone();
    let generation = f.tx(move |_, tx| {
        let mut current = tx.runs().assignment(&assignment_id)?.unwrap();
        let revision = current.revision;
        current.revision += 1;
        current.generation += 1;
        tx.runs().update_assignment(&current, revision)?;
        Ok(current.generation)
    });
    assert!(matches!(
        host.drive_with_sink(
            attempt.attempt_id.clone(),
            Box::new(StreamingSource { frames: 0 }),
            Some(Box::new(DiscardingSink)),
            Cancellation::new(),
        ),
        Err(StorageError::ScopeDenied)
    ));
    let state = read(f.store.as_ref(), |s| {
        s.usage().inference_attempt(&attempt.attempt_id)
    })
    .unwrap();
    assert_eq!(state.state, AttemptState::CancelledBeforeDispatch);
    let released = read_balance();
    assert_eq!(released.reserved_micro_usd, None);
    assert!(released.local_quiescent);

    let session_id = assignment.session_id.clone();
    f.tx(move |service, tx| {
        service
            .end_turn(tx, &session_id, &turn.turn_id, false)
            .map(|gate| gate.unwrap())
    });
    let next = begin_turn();
    let admission = admit(2, &next, generation);
    assert!(
        matches!(admission, Admission::Admitted { .. }),
        "{admission:?}"
    );
    assert_eq!(f.store.info().boot_id, boot);
}

#[test]
fn a_busy_dispatch_can_retry_the_same_admission() {
    let _native_case = native_runtime_case();
    let f = Fx::new();
    let store = devworks_test_support::LoseAcks::over(f.store.clone());
    let host = AttemptHost::new(store.clone(), f.service.clone(), router(&f));
    let (context, logical, request) = host_attempt(&f, 1);
    let admit = || {
        host.admit(
            context.clone(),
            logical.clone(),
            ReportCategory::Other,
            request.clone(),
        )
        .unwrap()
    };
    let Admission::Admitted { attempt, .. } = admit() else {
        panic!("initial attempt was not admitted");
    };
    let busy = AtomicBool::new(true);
    store.lose_when_around(move |tx, run| {
        if busy.swap(false, Ordering::SeqCst) {
            return Err(StorageError::Busy);
        }
        run(tx)?;
        Ok(false)
    });
    let drive = |id| {
        host.drive(
            id,
            Box::new(StreamingSource { frames: 0 }),
            Cancellation::new(),
        )
    };
    assert!(matches!(
        drive(attempt.attempt_id.clone()),
        Err(StorageError::Busy)
    ));
    let Admission::Admitted {
        attempt: retry,
        reused: true,
    } = admit()
    else {
        panic!("retry did not reuse the admission");
    };
    assert_eq!(retry.attempt_id, attempt.attempt_id);
    assert!(matches!(
        drive(retry.attempt_id).unwrap(),
        DriveOutcome::Settled(_)
    ));
}

/// AC2 and the recovery scan: a drive opens the same read snapshots and does the same read
/// work for 3 frames as for 30, and a recovery page costs the same behind 10 or 100 settled
/// attempts.
#[test]
fn a_streamed_frame_and_settled_history_cost_the_usage_host_no_store_work() {
    let _native_case = native_runtime_case();
    let h = Harness::new();
    let counted = h.open_counted();
    seed(&h);
    let f = Fx::over(h, counted.store.clone());
    let host = AttemptHost::new(f.store.clone(), f.service.clone(), router(&f));
    let mut n = 0;
    let mut admit = || {
        n += 1;
        let (context, logical, request) = host_attempt(&f, n);
        let Admission::Admitted { attempt, .. } = host
            .admit(context, logical, ReportCategory::Other, request)
            .unwrap()
        else {
            panic!("not admitted")
        };
        attempt.attempt_id
    };
    let drive = |attempt: Id, frames: usize| {
        counted
            .count(|| {
                let outcome = host
                    .drive_with_sink(
                        attempt,
                        Box::new(StreamingSource { frames }),
                        Some(Box::new(DiscardingSink)),
                        Cancellation::new(),
                    )
                    .unwrap();
                assert!(matches!(outcome, DriveOutcome::Settled(_)), "{outcome:?}");
            })
            .1
    };
    let few = drive(admit(), 3);
    let many = drive(admit(), 30);
    eprintln!("usage drive: 3 frames {few:?}, 30 frames {many:?}");
    assert_eq!(
        (few.snapshots, few.read_steps),
        (many.snapshots, many.read_steps),
        "a streamed frame must cost no store read"
    );

    // One attempt still holds custody; settled history grows from 10 to 100 attempts.
    let _open = admit();
    let boot = f.store.info().boot_id.unwrap();
    let recovery = || {
        counted
            .count(|| {
                read(f.store.as_ref(), |s| {
                    recovery_candidates(s, boot.clone(), None, 64).map(|_| ())
                })
            })
            .1
    };
    for _ in 0..10 {
        let attempt = admit();
        drive(attempt, 0);
    }
    let small = recovery();
    for _ in 0..90 {
        let attempt = admit();
        drive(attempt, 0);
    }
    let large = recovery();
    assert_no_growth("usage recovery page", small, large);
}

/// A usage report page reads the attempts of its range: an Attempts page and an AssistantUsage
/// page cost the same with 10 or 100 attempts made after the range.
#[test]
fn a_usage_report_page_costs_the_same_behind_tenfold_history_outside_its_range() {
    use devworks_core::operations::router::UsageInput;
    use devworks_core::services::usage::reports;
    const DAY: i64 = 86_400_000;
    let _native_case = native_runtime_case();
    let h = Harness::new();
    let counted = h.open_counted();
    seed(&h);
    let f = Fx::over(h, counted.store.clone());
    let host = AttemptHost::new(f.store.clone(), f.service.clone(), router(&f));
    let mut n = 0;
    let mut attempt = || {
        n += 1;
        let (context, logical, request) = host_attempt(&f, n);
        let Admission::Admitted { attempt, .. } = host
            .admit(context, logical, ReportCategory::Other, request)
            .unwrap()
        else {
            panic!("not admitted")
        };
        host.drive(
            attempt.attempt_id,
            Box::new(StreamingSource { frames: 0 }),
            Cancellation::new(),
        )
        .unwrap();
    };
    let start = f.h.now();
    for _ in 0..3 {
        attempt();
    }
    f.h.advance(2 * DAY);
    let info = f.store.info();
    let ctx = devworks_core::context::HostIngress::new(f.store.as_ref()).context(
        info.host_actor,
        PrincipalKind::Host,
        id("usage-report"),
        id("native-report"),
        devworks_core::protocol::Counter::new(info.restore_epoch).unwrap(),
        Revision::new(1).unwrap(),
    );
    let page = |kind: &str| {
        let input: UsageInput = serde_json::from_value(json!({"page": {"limit": 50},
            "reportKind": kind, "startMs": start.to_string(),
            "endMs": (start + DAY).to_string()}))
        .unwrap();
        counted
            .count(|| {
                read(f.store.as_ref(), |s| {
                    reports::query(s, &ctx, &input, f.h.now())
                        .map(|_| ())
                        .map_err(|_| StorageError::InvalidRecord("usage report".into()))
                })
            })
            .1
    };
    for _ in 0..10 {
        attempt();
    }
    let small = (page("Attempts"), page("AssistantUsage"));
    for _ in 0..90 {
        attempt();
    }
    let large = (page("Attempts"), page("AssistantUsage"));
    assert_no_growth("usage report Attempts page", small.0, large.0);
    assert_no_growth("usage report AssistantUsage page", small.1, large.1);
}

/// Late attempts (made after the range, for requests made in it) page in request-time order:
/// collecting 10,000 costs about ten times 1,000, not a hundred, because no page revisits
/// requests an earlier page returned.
#[test]
fn late_attempts_of_a_usage_report_page_linearly() {
    use devworks_core::operations::router::UsageInput;
    use devworks_core::services::usage::reports;
    const DAY: i64 = 86_400_000;
    let _native_case = native_runtime_case();
    let h = Harness::new();
    let counted = h.open_counted();
    seed(&h);
    let f = Fx::over(h, counted.store.clone());
    let host = AttemptHost::new(f.store.clone(), f.service.clone(), router(&f));
    let start = f.h.now();
    f.h.advance(2 * DAY);
    // One real late attempt, copied row for row; each copy's request is dated in the range.
    let (context, logical, request) = host_attempt(&f, 1);
    let Admission::Admitted { attempt, .. } = host
        .admit(context, logical, ReportCategory::Other, request)
        .unwrap()
    else {
        panic!("not admitted")
    };
    let db = rusqlite::Connection::open(f.h.root.join("workspace.sqlite")).unwrap();
    let copy = |from: i64, to: i64| {
        let tables: [(&str, &str, &[&str]); 5] = [
            ("operations", "id", &["id"]),
            (
                "operation_attempts",
                "operation_id",
                &["id", "operation_id"],
            ),
            (
                "router_requests",
                "request_id",
                &["request_id", "operation_id"],
            ),
            (
                "usage_attempts",
                "attempt_id",
                &["attempt_id", "request_id", "operation_id"],
            ),
            ("usage_attempt_balances", "attempt_id", &["attempt_id"]),
        ];
        let key = |table: &str| -> String {
            match table {
                "operations" | "operation_attempts" => attempt.operation_id.0.as_str().into(),
                "router_requests" => attempt.request_id.as_str().into(),
                _ => attempt.attempt_id.as_str().into(),
            }
        };
        for (table, key_column, renamed) in tables {
            let columns = db
                .prepare(&format!(
                    "SELECT name FROM pragma_table_info('{table}') ORDER BY cid"
                ))
                .unwrap()
                .query_map([], |r| r.get::<_, String>(0))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            let values = columns
                .iter()
                .map(|c| {
                    if renamed.contains(&c.as_str()) {
                        format!("{c}||'-copy-'||n.i")
                    } else if table == "router_requests" && c == "created_at" {
                        start.to_string()
                    } else {
                        c.clone()
                    }
                })
                .collect::<Vec<_>>()
                .join(",");
            db.execute(
                &format!(
                    "WITH RECURSIVE n(i) AS (SELECT ?1 UNION ALL SELECT i+1 FROM n WHERE i<?2) \
                     INSERT INTO {table}({}) SELECT {values} FROM {table}, n WHERE {key_column}=?3",
                    columns.join(",")
                ),
                rusqlite::params![from, to, key(table)],
            )
            .unwrap();
        }
    };
    let info = f.store.info();
    let ctx = devworks_core::context::HostIngress::new(f.store.as_ref()).context(
        info.host_actor,
        PrincipalKind::Host,
        id("usage-report"),
        id("native-report"),
        devworks_core::protocol::Counter::new(info.restore_epoch).unwrap(),
        Revision::new(1).unwrap(),
    );
    let page = || {
        let input: UsageInput = serde_json::from_value(json!({"page": {"limit": 50},
            "reportKind": "AssistantUsage", "startMs": start.to_string(),
            "endMs": (start + DAY).to_string()}))
        .unwrap();
        counted
            .count(|| {
                read(f.store.as_ref(), |s| {
                    reports::query(s, &ctx, &input, f.h.now())
                        .map(|_| ())
                        .map_err(|_| StorageError::InvalidRecord("usage report".into()))
                })
            })
            .1
    };
    copy(1, 1_000);
    let small = page();
    copy(1_001, 10_000);
    let large = page();
    eprintln!("late attempts: 1,000 {small:?}, 10,000 {large:?}");
    assert!(
        large.read_steps <= small.read_steps * 12,
        "late attempts cost more than linearly: {small:?} -> {large:?}"
    );
}

#[test]
fn managed_custody_rolls_back_reservation_and_retries_only_before_native_dispatch() {
    use devworks_core::services::usage::host::AttemptCustody;
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct Custody(AtomicUsize);
    impl AttemptCustody for Custody {
        fn claim(
            &self,
            _: &mut dyn WriteTransaction,
            _: &StoredInferenceAttempt,
        ) -> Result<(), StorageError> {
            if self.0.load(Ordering::SeqCst) == 0 {
                Err(StorageError::ScopeDenied)
            } else {
                Ok(())
            }
        }
        fn dispatch(
            &self,
            _: &mut dyn WriteTransaction,
            _: &StoredInferenceAttempt,
        ) -> Result<(), StorageError> {
            match self.0.load(Ordering::SeqCst) {
                1 => Err(StorageError::Busy),
                2 => Err(StorageError::ScopeDenied),
                _ => Ok(()),
            }
        }
        fn before_send(
            &self,
            _: &mut dyn WriteTransaction,
            _: &StoredInferenceAttempt,
        ) -> Result<(), StorageError> {
            Ok(())
        }
    }
    struct Count(Arc<AtomicUsize>, AttemptEnd);
    impl OwnedInferenceSource for Count {
        fn start(&mut self, _: &StoredInferenceAttempt) -> Result<(), StorageError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn next(&mut self, _: &Cancellation) -> Result<Option<InferenceFrame>, StorageError> {
            Ok(Some(InferenceFrame::Terminal(self.1)))
        }
        fn close(&mut self) -> Result<(), StorageError> {
            Ok(())
        }
    }
    let _case = native_runtime_case();
    let f = Fx::new();
    let host = AttemptHost::new(f.store.clone(), f.service.clone(), router(&f));
    let guard = Arc::new(Custody(AtomicUsize::new(0)));
    let sent = Arc::new(AtomicUsize::new(0));
    for (n, gate, tail) in [
        (1, 2, AttemptEnd::Completed),
        (2, 3, AttemptEnd::Completed),
        (3, 3, AttemptEnd::UnknownTail),
    ] {
        let (ctx, logical, request) = host_attempt(&f, n);
        let admit = || {
            host.admit_with_custody(
                ctx.clone(),
                logical.clone(),
                ReportCategory::Other,
                request.clone(),
                vec![],
                Some(guard.clone()),
            )
        };
        guard.0.store(0, Ordering::SeqCst);
        assert!(matches!(admit(), Err(StorageError::ScopeDenied)));
        assert!(read(&*f.store, |s| s.router().route_request(&logical.request_id)).is_none());
        guard.0.store(1, Ordering::SeqCst);
        let Admission::Admitted { attempt, .. } = admit().unwrap() else {
            panic!("expected native admission")
        };
        let drive = || {
            host.drive_with_custody(
                attempt.attempt_id.clone(),
                Box::new(Count(sent.clone(), tail)),
                None,
                Cancellation::new(),
                Some(guard.clone()),
            )
        };
        let count = sent.load(Ordering::SeqCst);
        assert!(matches!(drive(), Err(StorageError::Busy)));
        assert_eq!(count, sent.load(Ordering::SeqCst));
        assert_eq!(
            read(&*f.store, |s| s
                .usage()
                .inference_attempt(&attempt.attempt_id))
            .unwrap()
            .state,
            AttemptState::Admitted
        );
        guard.0.store(gate, Ordering::SeqCst);
        if gate == 2 {
            assert!(matches!(drive(), Err(StorageError::ScopeDenied)));
            assert_eq!(
                read(&*f.store, |s| s
                    .usage()
                    .inference_attempt(&attempt.attempt_id))
                .unwrap()
                .state,
                AttemptState::CancelledBeforeDispatch
            );
            assert_eq!(sent.load(Ordering::SeqCst), count);
        } else {
            let DriveOutcome::Settled(balance) = drive().unwrap() else {
                panic!("attempt did not settle")
            };
            assert_eq!(balance.unknown_tail, tail == AttemptEnd::UnknownTail);
            assert!(matches!(drive().unwrap(), DriveOutcome::AlreadyDispatched));
            assert_eq!(sent.load(Ordering::SeqCst), count + 1);
        }
    }
}
