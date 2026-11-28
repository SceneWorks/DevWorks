use super::*;
use devworks_core::authority::redact::SecretRef;
use devworks_core::ports::http::{HttpError, HttpExchange, HttpResponse, HttpTransport};
use devworks_core::ports::secrets::{Secret, SecretResolver, SecretUnavailable};
use devworks_core::services::git::github::GitHubClient;
use devworks_core::services::github::GitHubService;
use std::sync::atomic::AtomicBool;

struct Credentials;

impl SecretResolver for Credentials {
    fn resolve(&self, _: &SecretRef) -> Result<Secret, SecretUnavailable> {
        Ok(Secret::new("native-watcher-fixture"))
    }
}

#[derive(Default)]
struct RecordedWorkflow {
    requests: Mutex<Vec<Option<String>>>,
}

impl HttpTransport for RecordedWorkflow {
    fn send(&self, request: &HttpRequest) -> Result<HttpResponse, HttpError> {
        self.send_with_headers(request)
            .map(|exchange| exchange.response)
    }

    fn send_with_headers(&self, request: &HttpRequest) -> Result<HttpExchange, HttpError> {
        let mut headers = Vec::new();
        let (status, value) = match request.url.as_str() {
            "https://api.github.com/user" => (200, json!({"login":"watch-user","id":17})),
            "https://api.github.com/repos/Acme/watch" => (
                200,
                json!({
                    "id": 12, "node_id":"watch-repo-node", "name":"watch", "full_name":"Acme/watch",
                    "owner":{"login":"Acme", "type":"Organization"},
                    "html_url":"https://github.com/Acme/watch", "default_branch":"main",
                    "archived":false, "disabled":false, "permissions":{"pull":true,"push":false}
                }),
            ),
            "https://api.github.com/repositories/12/actions/runs/42" => {
                let mut requests = self.requests.lock().unwrap();
                requests.push(request.header_value("If-None-Match").map(str::to_owned));
                if requests.len() == 2 {
                    (304, Value::Null)
                } else if requests.len() == 3 {
                    headers.push(("retry-after".to_owned(), "60".to_owned()));
                    (429, Value::Null)
                } else {
                    headers.push(("etag".to_owned(), "\"watch-etag\"".to_owned()));
                    let (status, conclusion) = if matches!(requests.len(), 1 | 5) {
                        ("in_progress", Value::Null)
                    } else {
                        ("completed", json!("failure"))
                    };
                    (
                        200,
                        json!({
                            "id":42, "repository":{"id":12},
                            "html_url":"https://github.com/Acme/watch/actions/runs/42",
                            "status":status, "conclusion":conclusion
                        }),
                    )
                }
            }
            url => panic!("unexpected GitHub request {url}"),
        };
        Ok(HttpExchange {
            response: HttpResponse {
                status,
                body: value.to_string().into_bytes(),
            },
            headers,
        })
    }
}

fn qualify(fx: &Fx, client: Arc<GitHubClient>, remote: &'static str) {
    let location =
        fx.h.root
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
    fx.tx(move |_, tx| {
        let schema = |key| devworks_core::settings::catalog::descriptor(key).unwrap().schema_ref();
        tx.configuration().append_revision(
            &ConfigScope::Workspace,
            "settings",
            1,
            1,
            json!({"values":{
                "github.credential":{
                    "schema":schema("github.credential"), "value":{"secretRef":SecretRef::mint(42).as_str()}
                },
                "github.importOpenIssues":{"schema":schema("github.importOpenIssues"),"value":false},
                "github.syncLinkedIssueFields":{"schema":schema("github.syncLinkedIssueFields"),"value":false},
                "github.pollForChanges":{"schema":schema("github.pollForChanges"),"value":false}
            }}),
        )?;
        let repo = id("watch-github-repo");
        tx.projects().insert_repository(&StoredRepository {
            id: repo.clone(),
            name: remote.rsplit('/').next().unwrap().into(),
            location,
            remote_url: Some(format!("https://github.com/{remote}.git")),
            primary: true,
            lifecycle: "Active".into(),
            languages: Vec::new(),
            revision: 1,
            registered_at_ms: 0,
        })?;
        let project = ProjectId(id("project-a"));
        let mut members = tx.projects().members(&project)?;
        members.push(repo);
        tx.projects().set_members(&project, &members)
    });
    let service = Arc::new(GitHubService::new(
        fx.store.clone(),
        client,
        fx.h.ids.clone(),
        fx.h.clock(),
    ));
    let authority = HostAuthority {
        store: fx.store.as_ref(),
        clock: &*fx.h.clock,
        protected_branches: &[],
    };
    let gateway = Gateway {
        store: fx.store.as_ref(),
        authority: &authority,
        ids: &*fx.h.ids,
    };
    let refresh = serde_json::to_vec(&json!({
        "mode":"Command", "protocol":"1.0-draft.1", "requestKey":"connect-watch-github",
        "body":{"kind":"github.account","action":"Refresh"}
    }))
    .unwrap();
    let reply = gateway
        .command(&fx.user, "github.account", &refresh, service.clone())
        .unwrap();
    assert!(matches!(reply, CommandReply::Recorded { .. }));
    service
        .qualify_registration(&id("watch-github-repo"))
        .unwrap();
}

async fn app_with_github(fx: &Fx, client: Arc<GitHubClient>) -> Runtime {
    github_watch_runtime(fx, client, false).await.0
}

async fn github_watch_runtime(
    fx: &Fx,
    client: Arc<GitHubClient>,
    with_agent: bool,
) -> (Runtime, Wired) {
    let (mut composed, wired) = watch_composition(fx, &fx.h.root);
    composed.application.sessions = Some(devworks_engine::SessionPorts::default());
    composed.git = Some(devworks_engine::git::GitComposition {
        config: devworks_core::services::git::GitConfig {
            github: Some(client),
            ..Default::default()
        },
        github_http: None,
    });
    if with_agent {
        composed.indexing = Some(devworks_engine::IndexComposition {
            parser: Arc::new(devworks_adapters::index::treesitter::TreeSitterParser::new()),
            source: Arc::new(devworks_adapters::index::NativeSourceTree::new()),
            fs: Arc::new(NativeFilesystem::new()),
            settings: Default::default(),
            config: devworks_engine::IndexingConfig {
                discover_at_boot: false,
                ..Default::default()
            },
            enrichers: Vec::new(),
        });
    }
    (devworks_engine::boot(composed).await.unwrap(), wired)
}

fn create_github_watch(app: &Runtime, ctx: &InvocationContext, run_id: &str, key: &str) -> Id {
    let frame = serde_json::to_vec(&json!({
        "mode":"Command", "protocol":"1.0-draft.1", "schemaRevision":9, "requestKey":key,
        "body":{"kind":"watch.create", "github":{"repositoryId":"watch-github-repo", "workflowRunId":run_id}}
    })).unwrap();
    let reply = app.command(ctx, "watch.create", &frame).unwrap();
    let CommandReply::Recorded { receipt, .. } = reply else {
        panic!("{reply:?}")
    };
    let DomainDecision::Applied {
        result: OperationResult::WatchCreate { value },
    } = receipt.decision
    else {
        panic!("{:?}", receipt.decision)
    };
    value.id
}

#[test]
fn a_github_run_shares_conditional_polls_and_the_backup_reads_it_directly() {
    let _native_case = native_runtime_case();
    runtime().block_on(async {
        let fx = Fx::new();
        let wire = Arc::new(RecordedWorkflow::default());
        let client = Arc::new(GitHubClient {
            http: wire.clone(),
            secrets: Arc::new(Credentials),
        });
        qualify(&fx, client.clone(), "Acme/watch");
        let app = app_with_github(&fx, client).await;
        let (ctx, _) = agent_context(&fx);
        let mut watchers = Vec::new();
        for key in ["github-watch-first", "github-watch-second"] {
            watchers.push(create_github_watch(&app, &ctx, "42", key));
        }
        let supervisor = app.watchers().unwrap();
        assert_eq!(supervisor.settle().unwrap(), 0);
        assert_eq!(*wire.requests.lock().unwrap(), vec![None]);
        fx.h.advance(30_000);
        assert_eq!(supervisor.settle().unwrap(), 0);
        assert_eq!(
            *wire.requests.lock().unwrap(),
            vec![None, Some("\"watch-etag\"".into())]
        );
        let host = principal(
            fx.store.as_ref(),
            "watch-github-backup",
            PrincipalKind::Host,
        );
        let _ = supervisor.service().backup_pass(&host).unwrap();
        assert_eq!(
            *wire.requests.lock().unwrap(),
            vec![None, Some("\"watch-etag\"".into()), None]
        );
        assert_eq!(supervisor.settle().unwrap(), 0);
        assert_eq!(wire.requests.lock().unwrap().len(), 3);
        fx.h.advance(60_000);
        let _ = supervisor.service().backup_pass(&host).unwrap();
        assert_eq!(
            *wire.requests.lock().unwrap(),
            vec![None, Some("\"watch-etag\"".into()), None, None]
        );
        for watcher in watchers {
            let event = read(&*fx.store, |snapshot| {
                snapshot.watchers().watch_event_for_watcher(&watcher)
            })
            .unwrap();
            assert_eq!(event.payload["outcome"]["kind"], "Failed");
            assert!(
                event.payload["outcome"]["detail"]
                    .as_str()
                    .unwrap()
                    .contains("/actions/runs/42")
            );
        }
        let rerun = create_github_watch(&app, &ctx, "42", "watch-rerun");
        assert_eq!(
            supervisor.settle().unwrap(),
            0,
            "old terminal state is not reused"
        );
        assert_eq!(wire.requests.lock().unwrap().len(), 4);
        fx.h.advance(30_000);
        assert_eq!(supervisor.settle().unwrap(), 0);
        assert_eq!(wire.requests.lock().unwrap().len(), 5);
        assert!(
            read(&*fx.store, |snapshot| {
                snapshot.watchers().watch_event_for_watcher(&rerun)
            })
            .is_none()
        );
        app.shutdown().await;
    });
}

#[derive(Default)]
struct RecordedPull {
    requests: Mutex<Vec<String>>,
    suite_queued: std::sync::atomic::AtomicBool,
    workflow_conclusion: Option<&'static str>,
    suite_conclusion: Option<&'static str>,
}

const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

impl HttpTransport for RecordedPull {
    fn send(&self, request: &HttpRequest) -> Result<HttpResponse, HttpError> {
        self.send_with_headers(request)
            .map(|exchange| exchange.response)
    }

    fn send_with_headers(&self, request: &HttpRequest) -> Result<HttpExchange, HttpError> {
        let path = request.url.as_str();
        if path.ends_with("/user") || path.ends_with("/repos/Acme/watch") {
            return RecordedWorkflow::default().send_with_headers(request);
        }
        let mut requests = self.requests.lock().unwrap();
        requests.push(path.to_owned());
        let mut headers = Vec::new();
        let value = if path.ends_with("/pulls/7") {
            if requests.len() == 1 {
                headers.push(("x-ratelimit-remaining".into(), "0".into()));
            }
            json!({"number":7,"base":{"repo":{"id":12}},"head":{"sha":HEAD},
                "html_url":"https://github.com/Acme/watch/pull/7"})
        } else if path.contains("/check-runs?") {
            json!({"total_count":1,"check_runs":[
                {"id":1,"head_sha":HEAD,"status":"completed","conclusion":"success"}
            ]})
        } else if path.contains("/status?") {
            json!({"total_count":0,"sha":HEAD,"state":"pending"})
        } else if path.contains("/check-suites?") {
            let queued = self.suite_queued.load(std::sync::atomic::Ordering::Relaxed);
            json!({"total_count":1,"check_suites":[
                {"id":3,"head_sha":HEAD,"status":if queued {"queued"} else {"completed"},
                    "conclusion":if queued {None} else {self.suite_conclusion.or(Some("success"))}}
            ]})
        } else if path.contains("/actions/runs?") {
            if let Some(conclusion) = self.workflow_conclusion {
                json!({"total_count":1,"workflow_runs":[
                    {"id":4,"head_sha":HEAD,"status":"completed","conclusion":conclusion}
                ]})
            } else {
                json!({"total_count":0,"workflow_runs":[]})
            }
        } else {
            panic!("unexpected request {path}");
        };
        Ok(HttpExchange {
            response: HttpResponse {
                status: 200,
                body: value.to_string().into_bytes(),
            },
            headers,
        })
    }
}

#[test]
fn pr_check_settlement_waits_for_pending_suites_and_honors_head_pacing() {
    pr_check_settlement(None, None, "Succeeded");
}

#[test]
fn pr_check_settlement_counts_failed_workflows_and_suites() {
    pr_check_settlement(Some("startup_failure"), None, "Failed");
    pr_check_settlement(None, Some("failure"), "Failed");
}

fn pr_check_settlement(
    workflow_conclusion: Option<&'static str>,
    suite_conclusion: Option<&'static str>,
    expected: &str,
) {
    let _native_case = native_runtime_case();
    runtime().block_on(async {
        let fx = Fx::new();
        let wire = Arc::new(RecordedPull {
            workflow_conclusion,
            suite_conclusion,
            ..Default::default()
        });
        wire.suite_queued.store(true, std::sync::atomic::Ordering::Relaxed);
        let client = Arc::new(GitHubClient {
            http: wire.clone(),
            secrets: Arc::new(Credentials),
        });
        qualify(&fx, client.clone(), "Acme/watch");
        let app = app_with_github(&fx, client).await;
        let (ctx, _) = agent_context(&fx);
        let frame = json!({
            "mode":"Command", "protocol":"1.0-draft.1", "schemaRevision":9, "requestKey":"watch-pull",
            "body":{"kind":"watch.create","github":{"repositoryId":"watch-github-repo","pullRequestNumber":"7"}}
        });
        let reply = app.command(&ctx, "watch.create", frame.to_string().as_bytes()).unwrap();
        let CommandReply::Recorded { receipt, .. } = reply else { panic!("{reply:?}") };
        let DomainDecision::Applied { result: OperationResult::WatchCreate { value } } =
            receipt.decision else { panic!("{:?}", receipt.decision) };
        let event = || read(&*fx.store, |snapshot| {
            snapshot.watchers().watch_event_for_watcher(&value.id)
        });
        let supervisor = app.watchers().unwrap();
        assert_eq!(supervisor.settle().unwrap(), 0);
        assert_eq!(wire.requests.lock().unwrap().len(), 1, "head exhausted the budget");
        fx.h.advance(60_000);
        assert_eq!(supervisor.settle().unwrap(), 0, "check suite is still queued");
        assert_eq!(wire.requests.lock().unwrap().len(), 5);
        assert!(event().is_none());
        wire.suite_queued.store(false, std::sync::atomic::Ordering::Relaxed);
        fx.h.advance(30_000);
        assert_eq!(supervisor.settle().unwrap(), 1);
        assert_eq!(event().unwrap().payload["outcome"]["kind"], expected);
        app.shutdown().await;
    });
}

struct LiveCredentials(Secret);

impl SecretResolver for LiveCredentials {
    fn resolve(&self, _: &SecretRef) -> Result<Secret, SecretUnavailable> {
        Ok(self.0.clone())
    }
}

#[derive(Default)]
struct LiveWorkflow {
    http: devworks_adapters::http::NativeHttp,
    last_status: Mutex<Option<String>>,
}

impl HttpTransport for LiveWorkflow {
    fn send(&self, request: &HttpRequest) -> Result<HttpResponse, HttpError> {
        self.send_with_headers(request)
            .map(|exchange| exchange.response)
    }

    fn send_with_headers(&self, request: &HttpRequest) -> Result<HttpExchange, HttpError> {
        let exchange = self.http.send_with_headers(request)?;
        if request.url.contains("/actions/runs/") && exchange.response.status == 200 {
            let body = serde_json::from_slice::<Value>(&exchange.response.body).unwrap();
            *self.last_status.lock().unwrap() = body["status"].as_str().map(str::to_owned);
        }
        Ok(exchange)
    }
}

#[test]
#[ignore = "requires a separately started real DevWorks Actions run and GitHub credential"]
fn a_live_github_run_reaches_the_saved_watcher_after_a_runtime_restart() {
    let _native_case = native_runtime_case();
    let run =
        std::env::var("DEVWORKS_WATCH_ACCEPTANCE_RUN_ID").expect("a live DevWorks Actions run");
    let token =
        Secret::new(std::env::var("DEVWORKS_WATCH_ACCEPTANCE_TOKEN").expect("GitHub credential"));
    runtime().block_on(async {
        let fx = Fx::new();
        let wire = Arc::new(LiveWorkflow::default());
        let client = Arc::new(GitHubClient {
            http: wire.clone(),
            secrets: Arc::new(LiveCredentials(token)),
        });
        qualify(&fx, client.clone(), "SceneWorks/DevWorks");
        let app = app_with_github(&fx, client.clone()).await;
        let (ctx, _) = agent_context(&fx);
        let watcher = create_github_watch(&app, &ctx, &run, "live-github-watch");
        let session = ctx.session_id().unwrap().clone();
        let event = |fx: &Fx| {
            read(&*fx.store, |snapshot| {
                snapshot.watchers().watch_event_for_watcher(&watcher)
            })
        };
        assert_eq!(
            app.watchers().unwrap().settle().unwrap(),
            0,
            "target must still be running"
        );
        assert_eq!(
            wire.last_status.lock().unwrap().as_deref(),
            Some("in_progress")
        );
        assert!(event(&fx).is_none(), "work cannot settle before restart");
        app.shutdown().await;
        drop(app);
        let (harness, store) = fx.into_parts();
        drop(store);
        harness.wait_released();
        let store = harness.open();
        let fx = Fx::over(harness, store);
        let (app, wired) = github_watch_runtime(&fx, client, true).await;
        let app = Arc::new(app);
        let limit = std::time::Instant::now() + Duration::from_secs(40 * 60);
        let completed = loop {
            app.watchers().unwrap().settle().unwrap();
            if let Some(done) = event(&fx) {
                break done;
            }
            assert!(std::time::Instant::now() < limit, "live run did not settle");
            tokio::time::sleep(Duration::from_secs(30)).await;
            fx.h.advance(30_000);
        };
        let detail = completed.payload["outcome"]["detail"].as_str().unwrap();
        assert!(detail.starts_with("GitHub conclusion: "));
        assert!(detail.contains(&format!(
            "https://github.com/SceneWorks/DevWorks/actions/runs/{run}"
        )));
        acknowledge_github_notice(&fx, &app, &wired, &watcher, &session, &completed.id).await;
        println!("{}", detail);
        app.shutdown().await;
    });
}

async fn acknowledge_github_notice(
    fx: &Fx,
    app: &Arc<Runtime>,
    wired: &Wired,
    watcher: &Id,
    session: &Id,
    event_id: &Id,
) {
    let event = || {
        read(&*fx.store, |snapshot| {
            snapshot.watchers().watch_event_for_watcher(watcher)
        })
    };
    applied(&fx.resume(&fx.user, "root-i"));
    let (ctx, primary) = bind(fx, "watch-after-live-github-restart");
    assert_eq!(ctx.session_id(), Some(session));
    *wired.session.lock().unwrap() = Some(session.clone());
    let supervisor = app.watchers().unwrap();
    assert_eq!(supervisor.deliver().unwrap(), 1);
    assert_eq!(event().unwrap().state, WatchEventState::Delivered);
    let (_stop_tx, stop) = tokio::sync::watch::channel(false);
    let end = tokio::time::timeout(
        Duration::from_secs(120),
        NativeAgentTurnExecutor::new(app).run(ctx, primary, stop),
    )
    .await
    .unwrap();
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
    let recorded = event().unwrap();
    assert_eq!(
        (recorded.id, recorded.state),
        (event_id.clone(), WatchEventState::Acknowledged)
    );
    assert_eq!(supervisor.deliver().unwrap(), 0);
    let marker = format!("Watcher event {}:", event_id.as_str());
    assert_eq!(
        wired
            .bodies
            .lock()
            .unwrap()
            .iter()
            .map(|body| body.matches(&marker).count())
            .sum::<usize>(),
        1
    );
    assert_eq!(
        notices(fx, session)
            .iter()
            .filter(|notice| notice["source"] == event_id.as_str())
            .count(),
        1
    );
}

#[test]
fn github_restart_composes_the_native_carrying_turn() {
    let _native_case = native_runtime_case();
    runtime().block_on(async {
        let fx = Fx::new();
        let client = Arc::new(GitHubClient {
            http: Arc::new(RecordedWorkflow::default()),
            secrets: Arc::new(Credentials),
        });
        qualify(&fx, client.clone(), "Acme/watch");
        let app = app_with_github(&fx, client.clone()).await;
        let (ctx, _) = agent_context(&fx);
        let session = ctx.session_id().unwrap().clone();
        let watcher = create_github_watch(&app, &ctx, "42", "scripted-github-restart");
        assert_eq!(app.watchers().unwrap().settle().unwrap(), 0);
        app.shutdown().await;
        drop(app);
        let (harness, store) = fx.into_parts();
        drop(store);
        harness.wait_released();
        let store = harness.open();
        let fx = Fx::over(harness, store);
        let (app, wired) = github_watch_runtime(&fx, client, true).await;
        let app = Arc::new(app);
        let mut completed = None;
        for _ in 0..8 {
            fx.h.advance(60_000);
            app.watchers().unwrap().settle().unwrap();
            completed = read(&*fx.store, |snapshot| {
                snapshot.watchers().watch_event_for_watcher(&watcher)
            });
            if completed.is_some() {
                break;
            }
        }
        let completed = completed.expect("GitHub reported the terminal result");
        acknowledge_github_notice(&fx, &app, &wired, &watcher, &session, &completed.id).await;
        app.shutdown().await;
    });
}

struct RecordedCodeReviews {
    base: String,
    head: String,
    requests: Mutex<Vec<String>>,
    reported: AtomicBool,
    throttle_policy: AtomicBool,
    graphql_policy: bool,
}

impl HttpTransport for RecordedCodeReviews {
    fn send(&self, request: &HttpRequest) -> Result<HttpResponse, HttpError> {
        self.requests.lock().unwrap().push(request.url.clone());
        let value = match request.url.as_str() {
            "https://api.github.com/user" => json!({"login":"watch-user","id":17}),
            "https://api.github.com/repos/Acme/watch" => json!({
                "id":12, "node_id":"watch-repo-node", "name":"watch", "full_name":"Acme/watch",
                "owner":{"login":"Acme", "type":"Organization"},
                "html_url":"https://github.com/Acme/watch", "default_branch":"main",
                "archived":false, "disabled":false, "permissions":{"pull":true,"push":false}
            }),
            path if path.ends_with("/pulls/42") => json!({
                "number":42, "html_url":"https://github.com/Acme/watch/pull/42",
                "state":"open", "base":{"repo":{"id":12},"ref":"main","sha":self.base},
                "head":{"sha":self.head}
            }),
            path if path.contains("/pulls/42/reviews?")
                && !self.reported.load(Ordering::SeqCst) =>
            {
                json!([])
            }
            path if path.contains("/pulls/42/reviews?") => json!([{
                "id":15, "commit_id":self.head, "state":"COMMENTED",
                "user":{"id":42,"type":"Bot","login":"test-review[bot]"},
                "submitted_at":"2023-11-14T22:13:19Z", "body":"Actionable comments posted: 0"
            }]),
            path if path.contains("/pulls/42/comments?") => json!([]),
            path if path.ends_with("/branches/main/protection") => json!({
                "required_status_checks":{"checks":[{"context":"build","app_id":999}]}
            }),
            path if path.ends_with("/rules/branches/main") => json!([]),
            url => panic!("unexpected final review observation endpoint {url}"),
        };
        Ok(HttpResponse {
            status: 200,
            body: value.to_string().into_bytes(),
        })
    }

    fn send_with_headers(&self, request: &HttpRequest) -> Result<HttpExchange, HttpError> {
        let throttle = self.throttle_policy.load(Ordering::SeqCst);
        if self.graphql_policy {
            let response = match request.url.as_str() {
                path if path.ends_with("/branches/main/protection") => Some((404, Value::Null)),
                path if path.ends_with("/branches/main") => Some((
                    200,
                    json!({
                        "name":"main", "protected":true,
                    }),
                )),
                "https://api.github.com/graphql" if throttle => Some((
                    200,
                    json!({
                        "errors":[{"message":"You have exceeded a secondary rate limit."}]
                    }),
                )),
                "https://api.github.com/graphql" => Some((
                    200,
                    json!({
                        "data":{"repository":{"nameWithOwner":"Acme/watch","ref":{
                            "name":"main", "prefix":"refs/heads/", "branchProtectionRule":null,
                        }}}
                    }),
                )),
                _ => None,
            };
            if let Some((status, body)) = response {
                self.requests.lock().unwrap().push(request.url.clone());
                return Ok(HttpExchange {
                    response: HttpResponse {
                        status,
                        body: body.to_string().into_bytes(),
                    },
                    headers: Vec::new(),
                });
            }
        }
        if throttle && request.url.ends_with("/branches/main/protection") {
            self.requests.lock().unwrap().push(request.url.clone());
            return Ok(HttpExchange {
                response: HttpResponse {
                    status: 429,
                    body: Vec::new(),
                },
                headers: vec![("retry-after".into(), "120".into())],
            });
        }
        self.send(request).map(|response| HttpExchange {
            response,
            headers: Vec::new(),
        })
    }
}

struct RateLimitedReviewHead {
    upstream: Arc<RecordedCodeReviews>,
    head_requests: std::sync::atomic::AtomicUsize,
}

impl HttpTransport for RateLimitedReviewHead {
    fn send(&self, request: &HttpRequest) -> Result<HttpResponse, HttpError> {
        self.send_with_headers(request).map(|page| page.response)
    }

    fn send_with_headers(&self, request: &HttpRequest) -> Result<HttpExchange, HttpError> {
        if request.url.ends_with("/pulls/42")
            && self.head_requests.fetch_add(1, Ordering::SeqCst) == 0
        {
            return Ok(HttpExchange {
                response: HttpResponse {
                    status: 429,
                    body: Vec::new(),
                },
                headers: vec![("retry-after".into(), "120".into())],
            });
        }
        self.upstream.send_with_headers(request)
    }
}

#[test]
fn native_final_review_qualifies_current_bot_evidence_and_exact_post_cap_repair() {
    final_review_case(ReviewExercise::Repair);
}

#[test]
fn native_final_review_recovers_one_fallback_and_holds_while_its_late_bot_result_arrives() {
    final_review_case(ReviewExercise::RecoverFallback);
}

#[test]
fn native_final_review_requires_fresh_bot_evidence_after_base_change_and_honors_dismissal() {
    final_review_case(ReviewExercise::BaseChangeAndDismissal);
}

#[test]
fn native_final_review_branch_policy_shares_account_cooldown() {
    final_review_case(ReviewExercise::PolicyPacing);
}

#[test]
fn native_final_review_graphql_policy_shares_body_only_rate_limit() {
    final_review_case(ReviewExercise::GraphqlPolicyPacing);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReviewExercise {
    Repair,
    RecoverFallback,
    BaseChangeAndDismissal,
    PolicyPacing,
    GraphqlPolicyPacing,
}

#[derive(Default)]
struct ReviewFallback {
    count: AtomicUsize,
    release: AtomicBool,
}

impl StreamingHttp for ReviewFallback {
    fn open(
        &self,
        request: &HttpRequest,
        _: &StreamLimits,
        cancel: &Cancellation,
    ) -> Result<Box<dyn HttpStream>, TransportError> {
        let payload: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
        let text = payload.to_string();
        let reviewing = text.contains("+fn candidate() {}");
        if reviewing {
            assert!(text.contains("Independently review these exact Git diffs"));
            self.count.fetch_add(1, Ordering::SeqCst);
            let until = std::time::Instant::now() + Duration::from_secs(25);
            while !self.release.load(Ordering::SeqCst)
                && !cancel.is_cancelled()
                && std::time::Instant::now() < until
            {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        let content = if reviewing {
            r#"{"findings":[]}"#
        } else {
            "done"
        };
        let frame =
            json!({"choices":[{"index":0,"delta":{"content":content},"finish_reason":"stop"}]});
        Ok(Box::new(AgentStream {
            head: ResponseHead {
                status: 200,
                headers: vec![("content-type".into(), "text/event-stream".into())],
            },
            body: Some(format!("data: {frame}\n\ndata: [DONE]\n\n").into_bytes()),
        }))
    }
}

fn final_review_case(exercise: ReviewExercise) {
    let recover = exercise == ReviewExercise::RecoverFallback;
    let change_base = exercise == ReviewExercise::BaseChangeAndDismissal;
    let graphql_policy = exercise == ReviewExercise::GraphqlPolicyPacing;
    let pace_policy = exercise == ReviewExercise::PolicyPacing || graphql_policy;
    use crate::code_review_tests::git;
    use devworks_core::authority::destructive::FilesystemResolver;
    use devworks_core::ports::storage::{
        NewEvent, NewOperation, StoredGithubObservation, StoredLink,
    };
    use devworks_core::protocol::EventId;
    use devworks_core::protocol::data::{GitOid, ObjectFormat};
    use devworks_core::services::artifacts::evidence::Evidence;

    let _case = native_runtime_case();
    let fx = Fx::new();
    runtime().block_on(async {
        let source = &fx.h.root;
        let trees = source.join("final-review-worktrees");
        std::fs::create_dir(&trees).unwrap();
        git(source, &["init", "-qb", "main"]);
        std::fs::write(source.join("lib.rs"), "fn before() {}\n").unwrap();
        git(source, &["add", "lib.rs"]);
        git(source, &["commit", "-qm", "Base"]);
        let base = git(source, &["rev-parse", "HEAD"]);
        let location = trees.join("issue");
        git(source, &["worktree", "add", "-qb", "review-candidate", location.to_str().unwrap(), &base]);
        std::fs::write(location.join("lib.rs"), "fn candidate() {}\n").unwrap();
        git(&location, &["add", "lib.rs"]);
        git(&location, &["commit", "-qm", "Candidate"]);
        let head = git(&location, &["rev-parse", "HEAD"]);
        let oid = |hex: &str| GitOid { format:ObjectFormat::Sha1, hex:hex.into() };
        let wire = Arc::new(RecordedCodeReviews {
            base:base.clone(), head:head.clone(), requests:Mutex::default(),
            reported:AtomicBool::new(!recover),
            throttle_policy:AtomicBool::new(pace_policy),
            graphql_policy,
        });
        let client = Arc::new(GitHubClient { http:wire.clone(), secrets:Arc::new(Credentials) });
        qualify(&fx, client.clone(), "Acme/watch");
        let fallback = Arc::new(ReviewFallback::default());
        let build = |fx: &Fx| {
            let (mut composed, _) = watch_composition(fx, &fx.h.root);
            composed.git = Some(devworks_engine::git::GitComposition {
                github_http: None,
                config:devworks_core::services::git::GitConfig {
                    github:Some(client.clone()),
                    roots:vec![devworks_core::services::git::RegisteredGitRoot {
                        id:id("final-review-root"), path:std::fs::canonicalize(&trees).unwrap(),
                    }],
                    filesystem:Some(Arc::new(NativeFilesystem::new())),
                    ..Default::default()
                },
            });
            if recover {
                composed.indexing = Some(devworks_engine::IndexComposition {
                    parser:Arc::new(devworks_adapters::index::treesitter::TreeSitterParser::new()),
                    source:Arc::new(devworks_adapters::index::NativeSourceTree::new()),
                    fs:Arc::new(NativeFilesystem::new()),
                    settings:Default::default(), enrichers:vec![],
                    config:devworks_engine::IndexingConfig {discover_at_boot:false,..Default::default()},
                });
                composed.config.providers = Some(
                    devworks_engine::providers::driver::ProviderComposition::new(fallback.clone())
                );
            }
            composed
        };
        let app = boot(build(&fx)).await.unwrap();
        let project = ProjectId(id("project-a"));
        let repository = id("watch-github-repo");
        let root = rid("root-i");
        let owner = fx.user.principal().clone();
        let evidence = app.artifacts().publish_evidence(&*fx.store, Evidence {
            scope:ArtifactScope::Project(project.clone()),producer:owner.clone(),
            principal_kind:"Human".into(),agent_session:None,root:Some(root.clone()),
            assignment:None,title:"PR delivery evidence".into(),media_type:"text/plain".into(),
            tags:vec![],source:json!({"kind":"Fixture"}),
        }, b"Qualified PR candidate", |_,_| Ok(())).unwrap().0;
        let fs = NativeFilesystem::new();
        let identity = |path: &str| fs.resolve(path, None).unwrap().target.unwrap().identity.unwrap();
        let real_path = std::fs::canonicalize(&location).unwrap().to_string_lossy().into_owned();
        let worktree = StoredGitWorktree {
            id:id("final-review-worktree"),repository_id:repository.clone(),work_id:root.0.clone(),
            owner:owner.clone(),ownership_revision:1,owner_root_id:Some(root.clone()),
            owner_assignment_id:None,registered_root_id:id("final-review-root"),path:real_path.clone(),
            branch:"refs/heads/review-candidate".into(),head:oid(&head),revision:1,removed:false,
            location:Some(GitWorktreeLocation {
                root:identity(&real_path),
                git_dir:identity(&git(&location, &["rev-parse", "--absolute-git-dir"])),
                common_dir:identity(&git(&location, &["rev-parse", "--path-format=absolute", "--git-common-dir"])),
            }),pending_operation_id:None,last_operation_id:None,last_result:None,
        };
        let pull = "https://github.com/Acme/watch/pull/42";
        let remote = fx.tx({
            let (project, repository, root, base, head) = (project.clone(), repository.clone(), root.clone(), base.clone(), head.clone());
            move |_,tx| {
                let scope = ConfigScope::Repository { project:project.clone(), repository:repository.clone() };
                let bot = "reviews.githubBotId";
                let schema = |key| devworks_core::settings::catalog::descriptor(key).unwrap().schema_ref();
                tx.configuration().append_revision(&scope, "settings", 1, 1,
                    json!({"values":{"reviews.githubBotId":{"schema":schema(bot),"value":42},
                        "delivery.maxReviewFixCycles":{"schema":schema("delivery.maxReviewFixCycles"),"value":if change_base {2} else {1}},
                        "reviews.automationWaitSeconds":{"schema":schema("reviews.automationWaitSeconds"),"value":if change_base {120} else {1}}
                    }}))?;
                tx.work().set_work_repositories(&root.0, std::slice::from_ref(&repository))?;
                tx.git().insert_git_worktree(&worktree)?;
                let operation = OperationId(id("observed-pr-operation"));
                tx.operations().record_intent(NewOperation {
                    id:operation.clone(), root_id:Some(root.clone()),assignment_id:None,
                    capability:"git.pr.create".into(),schema_version:1,args_digest:"fixture".into(),
                    payload:json!({}),
                })?;
                let event = EventId(id("observed-pr-event"));
                let sequence = tx.history().append(NewEvent {
                    id:event.clone(),actor:owner.clone(),project_id:Some(project.clone()),
                    root_id:Some(root.clone()),operation_id:Some(operation),aggregate_kind:"git_pull_request".into(),
                    aggregate_id:"42".into(),aggregate_revision:1,kind:"GitPullRequestObserved".into(),
                    payload:json!({"repositoryId":repository,"pullRequestUrl":pull}),
                })?;
                tx.sessions().insert_link(&StoredLink {
                    id:id("observed-pr-link"),project_id:project,root_id:root,
                    kind:"pull_request".into(),target_kind:"pull_request".into(),target_id:pull.into(),
                    parent_id:None,supersedes_id:None,actor:owner,event_id:event.0,
                    sequence,repository_id:Some(repository.clone()),revision:None,
                    summary:"Observed pull request".into(),body:json!({"worktreeId":worktree.id}),
                    created_at_ms:T0,
                })?;
                let remote = tx.github().github_repository_binding(&repository)?.unwrap().github_repository_id;
                tx.github().append_github_observation(&StoredGithubObservation {
                    id:id("observed-pr-first-head"),repository_id:remote.clone(),kind:"PullRequest".into(),
                    subject_id:"42".into(),remote_revision:"first-head".into(),url:pull.into(),head:Some(head),
                    payload:json!({"resourceId":25,"state":"open","baseRef":"main","baseHead":base}),
                    source_updated_at_ms:Some(T0),observed_at_ms:T0,
                })?;
                Ok(remote)
            }
        });
        let barrier = json!({
            "protocol":PROTOCOL,"deliveryId":"final-review-delivery","rootId":root,
            "kind":"StandaloneIssue","revision":"1","approvedScopeDigest":"0".repeat(64),
            "dependencies":[],"repositories":[{
                "repositoryId":repository,"pullRequestId":"observed-pr-link","baseRef":"refs/heads/main",
                "expectedHead":oid(&head),"observedBase":oid(&base),"reviewSource":"GitHubAutomated",
                "mergeMethod":"Squash","evidence":evidence,"policyRevision":"1"
            }]
        });
        let receipt = app.command(&fx.user, "reviews.request", json!({
            "mode":"Command","protocol":PROTOCOL,"schemaRevision":15,"requestKey":"native-final-review",
            "body":{"kind":"reviews.request","rootId":root,"expectedRevision":"1","policyRevision":"1","barrier":barrier}
        }).to_string().as_bytes()).unwrap();
        let operation = match receipt {
            CommandReply::Recorded {receipt,..} => match receipt.decision {
                DomainDecision::Accepted {operation_id} => operation_id,
                other => panic!("review admission {other:?}"),
            },
            other => panic!("review receipt {other:?}"),
        };
        if pace_policy {
            let git = app.git().unwrap().clone();
            let artifacts = app.artifacts().clone();
            app.shutdown().await;
            wire.requests.lock().unwrap().clear();
            let github = Arc::new(GitHubService::new(
                fx.store.clone(), client, fx.h.ids.clone(), fx.h.clock(),
            ));
            let reviews = devworks_core::services::reviews::ReviewService::new(
                fx.h.ids.clone(), fx.store.clone(), git, artifacts, fx.h.clock(), Some(github.clone()),
            );
            let operation = read(&*fx.store, |s| s.operations().operation(&operation)).unwrap();
            let policy_requests = || wire.requests.lock().unwrap().iter()
                .filter(|url| url.ends_with("/branches/main/protection")
                    || url.as_str() == "https://api.github.com/graphql").count();
            let requests_per_read = if graphql_policy { 2 } else { 1 };
            reviews.poll_final_review(&operation, true).unwrap();
            assert_eq!(policy_requests(), requests_per_read, "policy sends once and receives a rate limit");
            assert!(!wire.requests.lock().unwrap().iter().any(|url| url.ends_with("/pulls/42")),
                "the review watcher shares the branch policy deadline");
            wire.throttle_policy.store(false, Ordering::SeqCst);
            fx.h.advance(if graphql_policy { 59_999 } else { 119_999 });
            reviews.poll_final_review(&operation, true).unwrap();
            assert_eq!(policy_requests(), requests_per_read, "protection rate limit extends account cooldown");
            fx.h.advance(1);
            reviews.poll_final_review(&operation, true).unwrap();
            assert_eq!(policy_requests(), 2 * requests_per_read);
            assert!(wire.requests.lock().unwrap().iter().any(|url| url.ends_with("/rules/branches/main")));
            return;
        }
        if recover {
            let status = |fx: &Fx| read(&*fx.store, |s| {
                Ok(s.git().code_reviews(Some(&project),Some(&root),None,3)?.remove(0))
            });
            within("first boot observes an active final review", async {
                while status(&fx).state != "Running" {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            }).await;
            app.shutdown().await;
            drop(app);
            let (h, original_store) = fx.into_parts();
            drop(original_store);
            h.advance(2_000);
            let store = h.open();
            let fx = Fx::over(h, store);
            let app = Arc::new(boot(build(&fx)).await.unwrap());
            app.runs().install_launcher(Arc::new(AgentLauncher::new(
                fx.store.clone(),fx.h.ids.clone(),app.agents().clone(),
                Arc::new(NativeAgentTurnExecutor::new(&app)),
            ))).unwrap();
            seed_local_route(&fx);
            applied(&app.command(&fx.user,"router.configure",json!({
                "mode":"Command","protocol":PROTOCOL,"schemaRevision":3,"requestKey":"configure-fallback-route",
                "body":{"kind":"router.configure","action":{"kind":"Tier","tier":"High","expectedRevision":"2","memberIds":["watch-model"]}}
            }).to_string().as_bytes()).unwrap());
            applied(&app.command(&fx.user,"runs.start",json!({
                "protocol":PROTOCOL,"requestKey":"start-final-review-coordinator",
                "command":{"kind":"runs.start","rootId":root,"expectedWorkRevision":"1","expectedControlRevision":"1"}
            }).to_string().as_bytes()).unwrap());
            tokio::time::timeout(Duration::from_secs(15), async {
                while fallback.count.load(Ordering::SeqCst) == 0 {
                    assert_ne!(status(&fx).state,"Blocked","{:?}",status(&fx));
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            }).await.unwrap_or_else(|_| {
                let observed = read(&*fx.store, |s| s.operations().operation(&operation));
                let events = read(&*fx.store, |s| Ok(s.history().page(&EventFilter::Root(root.clone()),0,120)?.events.into_iter()
                    .map(|event| (event.kind, event.payload)).collect::<Vec<_>>()));
                panic!("resumed fallback did not reach its provider: {:?}; {observed:?}; {events:?}",status(&fx));
            });
            let bot = |source: &Value| source["sourceKind"] == "GitHubAutomation" && source["state"] == "Completed";
            wire.reported.store(true, Ordering::SeqCst);
            fx.tx({
                let (remote,head) = (remote.clone(),head.clone());
                move |_,tx| {
                    let now = tx.now_ms();
                    for kind in ["Review","ReviewComment"] {
                        let key = format!("pull:42:{head}:{kind}");
                        let mut cursor = tx.github().github_poll_cursor(&remote,&key)?.unwrap();
                        let revision = cursor.revision;
                        cursor.revision += 1;
                        cursor.next_poll_at_ms = now;
                        tx.github().put_github_poll_cursor(&cursor,Some(revision))?;
                    }
                    Ok(())
                }
            });
            let observations = app.query(&fx.user,"github.reviews", json!({
                "mode":"Query","protocol":PROTOCOL,"schemaRevision":1,"queryId":"late-configured-review",
                "body":{"kind":"github.reviews","repositoryId":repository,"pullRequestNumber":"42","head":oid(&head),"page":{"limit":10}}
            }).to_string().as_bytes()).unwrap();
            assert!(matches!(observations,DomainQueryReply::Result{..}),"{observations:?}");
            within("the late bot result is recorded while fallback is running", async {
                while !status(&fx).body["value"]["sources"].as_array().unwrap().iter().any(bot) {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            }).await;
            let readiness = |key: &str| app.query(&fx.user,"reviews.readiness",json!({
                "mode":"Query","protocol":PROTOCOL,"schemaRevision":15,"queryId":key,
                "body":{"kind":"reviews.readiness","rootId":root,"policyRevision":"1","barrier":barrier}
            }).to_string().as_bytes()).unwrap();
            assert!(matches!(readiness("fallback-running"),DomainQueryReply::Result {
                result:OperationResult::ReviewsReadiness {value},..
            } if !value.ready));
            fallback.release.store(true, Ordering::SeqCst);
            within("the same durable operation settles its one fallback", async {
                while read(&*fx.store, |s| s.operations().operation(&operation)).unwrap().state != OperationState::ObservedComplete {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            }).await;
            assert!(matches!(readiness("fallback-complete"),DomainQueryReply::Result {
                result:OperationResult::ReviewsReadiness {value},..
            } if value.ready));
            let result = status(&fx);
            assert_eq!(result.body["value"]["sources"].as_array().unwrap().len(),2);
            assert_eq!(result.body["final_rounds"][0]["cycle"],1);
            assert_eq!(fallback.count.load(Ordering::SeqCst),1);
            app.shutdown().await;
            return;
        }
        tokio::time::timeout(Duration::from_secs(12), async {
            loop {
                let current = read(&*fx.store, |snapshot| snapshot.operations().operation(&operation)).unwrap();
                if current.state == OperationState::ObservedComplete {
                    break;
                }
                assert_ne!(current.state, OperationState::Failed, "{current:?}");
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }).await.unwrap_or_else(|_| {
            let state = read(&*fx.store, |snapshot| {
                let observations = snapshot.github().github_observations(&GithubObservationFilter {
                     scope: GithubScope { repositories:vec![repository.clone()], project_id:Some(project.clone()) },
                     ..Default::default()
                }, None, 25)?;
                Ok((snapshot.operations().operation(&operation)?,
                    snapshot.git().code_reviews(Some(&project),Some(&root),None,5)?, observations))
            });
            panic!("final review did not finish: {state:?}; {:?}", wire.requests.lock().unwrap().iter().take(20).collect::<Vec<_>>());
        });
        let readiness = |query: &str, candidate: &Value| app.query(&fx.user,"reviews.readiness",json!({
            "mode":"Query","protocol":PROTOCOL,"schemaRevision":15,"queryId":query,
            "body":{"kind":"reviews.readiness","rootId":root,"policyRevision":"1","barrier":candidate}
        }).to_string().as_bytes()).unwrap();
        assert!(matches!(readiness("current-review", &barrier), DomainQueryReply::Result {
            result:OperationResult::ReviewsReadiness {value},..
        } if value.ready && value.review_ids.0.len() == 1));
        let review = read(&*fx.store, |s| {
            Ok(s.git().code_reviews(Some(&project), Some(&root), None, 10)?.remove(0))
        });
        assert_eq!(review.body["value"]["sources"][0]["head"], json!(oid(&head)));
        assert_eq!(review.body["value"]["sources"][0]["zeroFindingsConfirmed"], true);

        if change_base {
            std::fs::write(source.join("base-only"), "New base").unwrap();
            git(source, &["add", "base-only"]);
            git(source, &["commit", "-qm", "Advance base without changing PR head"]);
            let new_base = git(source, &["rev-parse", "HEAD"]);
            fx.tx({
                let (remote, head, new_base) = (remote.clone(), head.clone(), new_base.clone());
                move |_,tx| {
                    tx.github().append_github_observation(&StoredGithubObservation {
                        id:id("observed-pr-new-base"),repository_id:remote,kind:"PullRequest".into(),
                        subject_id:"42".into(),remote_revision:"new-base".into(),url:pull.into(),head:Some(head),
                        payload:json!({"resourceId":25,"state":"open","baseRef":"main","baseHead":new_base}),
                        source_updated_at_ms:Some(T0+1),observed_at_ms:T0,
                    })?;
                    Ok(())
                }
            });
            let mut changed = barrier.clone();
            changed["revision"] = json!("2");
            changed["repositories"][0]["observedBase"] = json!(oid(&new_base));
            let response = app.command(&fx.user, "reviews.request", json!({
                "mode":"Command","protocol":PROTOCOL,"schemaRevision":15,
                "requestKey":"native-final-review-new-base",
                "body":{"kind":"reviews.request","rootId":root,"expectedRevision":"1","policyRevision":"1","barrier":changed}
            }).to_string().as_bytes()).unwrap();
            let CommandReply::Recorded {receipt,..} = response else { panic!("{response:?}") };
            let DomainDecision::Accepted {operation_id} = receipt.decision else { panic!("{receipt:?}") };
            let second = read(&*fx.store, |s| s.operations().operation(&operation_id)).unwrap();
            let throttled = Arc::new(RateLimitedReviewHead {
                upstream: wire.clone(), head_requests: Default::default(),
            });
            let source = Arc::new(GitHubService::new(
                fx.store.clone(),
                Arc::new(GitHubClient {http:throttled.clone(), secrets:Arc::new(Credentials)}),
                fx.h.ids.clone(), fx.h.clock(),
            ));
            let review_service = devworks_core::services::reviews::ReviewService::new(
                fx.h.ids.clone(), fx.store.clone(), app.git().unwrap().clone(), app.artifacts().clone(),
                fx.h.clock(), Some(source),
            );
            for _ in 0..2 {
                review_service.poll_final_review(&second, true).unwrap();
            }
            assert_eq!(throttled.head_requests.load(Ordering::SeqCst), 1);
            review_service.poll_final_review(&second, false).unwrap();
            assert!(matches!(readiness("await-fresh-bot", &changed), DomainQueryReply::Result {
                result:OperationResult::ReviewsReadiness {value}, ..
            } if !value.ready));

            let record_bot_review = |state: &'static str, observed: i64| {
                let (remote, head) = (remote.clone(), head.clone());
                fx.tx(move |_,tx| {
                    tx.github().append_github_observation(&StoredGithubObservation {
                        id: id(if state == "DISMISSED" { "dismissed-new-review" } else { "approved-new-review" }),
                        repository_id: remote.clone(), kind: "Review".into(), subject_id: "42".into(),
                        remote_revision: state.into(), url: format!("{pull}#pullrequestreview-16"),
                        head: Some(head.clone()),
                        payload: json!({"resourceId":"16","authorId":42,"authorType":"Bot",
                            "state":state,"submittedAt":"2023-11-14T22:13:21Z"}),
                        source_updated_at_ms: None, observed_at_ms: observed,
                    })?;
                    for kind in ["Review", "ReviewComment"] {
                        let key = format!("pull:42:{head}:{kind}");
                        let mut row = tx.github().github_poll_cursor(&remote, &key)?.unwrap();
                        let revision = row.revision;
                        row.revision += 1;
                        row.last_polled_at_ms = Some(observed);
                        tx.github().put_github_poll_cursor(&row, Some(revision))?;
                    }
                    Ok(())
                });
            };
            fx.h.advance(2_000);
            record_bot_review("APPROVED", T0+2_000);
            review_service.poll_final_review(&second, false).unwrap();
            assert!(matches!(readiness("fresh-bot-ready", &changed), DomainQueryReply::Result {
                result:OperationResult::ReviewsReadiness {value}, ..
            } if value.ready));

            within("the fresh review's operation settles", async {
                while read(&*fx.store, |s| s.operations().operation(&operation_id)).unwrap().state
                    != OperationState::ObservedComplete {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            }).await;
            fx.h.advance(1_000);
            record_bot_review("DISMISSED", T0+3_000);
            assert!(matches!(readiness("dismissed-bot-blocked", &changed), DomainQueryReply::Result {
                result:OperationResult::ReviewsReadiness {value}, ..
            } if !value.ready));
            review_service.reconcile_late_page(None).unwrap();
            let review_id = serde_json::from_value(second.payload["reviewId"].clone()).unwrap();
            let dropped = read(&*fx.store, |s| s.git().code_review(&review_id)).unwrap();
            assert_eq!(dropped.body["value"]["sources"][0]["state"], "Failed");
            assert_eq!(throttled.head_requests.load(Ordering::SeqCst), 1);
            fx.h.advance(120_000);
            review_service.poll_final_review(&second, true).unwrap();
            assert_eq!(throttled.head_requests.load(Ordering::SeqCst), 2);
            app.shutdown().await;
            return;
        }

        let changed_path = "ci/retry.env";
        std::fs::create_dir(location.join("ci")).unwrap();
        std::fs::write(location.join(changed_path), "CI_RETRY=1\n").unwrap();
        git(&location, &["add", changed_path]);
        git(&location, &["commit", "-qm", "Repair CI fixture"]);
        let candidate = git(&location, &["rev-parse", "HEAD"]);
        let patch = git(&location, &[
            "--no-replace-objects", "diff", "--no-color", "--no-ext-diff", "--no-textconv",
            "--ignore-submodules=none", "--submodule=short", "--binary", "--no-renames",
            "--src-prefix=a/", "--dst-prefix=b/", &head, &candidate, "--", changed_path,
        ]) + "\n";
        let patch_digest = devworks_core::fingerprint::sha256_hex(patch.as_bytes());
        let change = devworks_core::fingerprint::canonical_digest(&json!([changed_path, patch_digest])).unwrap();
        fx.tx({
            let (base, head, candidate) = (base.clone(), head.clone(), candidate.clone());
            move |_,tx| {
                let mut tree = tx.git().git_worktree(&id("final-review-worktree"))?.unwrap();
                tree.revision += 1;
                tree.head.hex = candidate.clone();
                tx.git().update_git_worktree(&tree, 1)?;
                tx.github().append_github_observation(&StoredGithubObservation {
                    id:id("observed-pr-replacement-head"),repository_id:remote.clone(),kind:"PullRequest".into(),
                    subject_id:"42".into(),remote_revision:"replacement-head".into(),url:pull.into(),head:Some(candidate.clone()),
                    payload:json!({"resourceId":25,"state":"open","baseRef":"main","baseHead":base}),
                    source_updated_at_ms:Some(T0+1),observed_at_ms:T0+1,
                })?;
                for (check_id, name, head, conclusion) in [
                    ("build-original-failure", "build", head, "failure"),
                    ("unrelated-candidate-success", "style", candidate.clone(), "success"),
                    ("build-repaired-success", "build", candidate, "success"),
                ] {
                    tx.github().append_github_observation(&StoredGithubObservation {
                        id:id(check_id),repository_id:remote.clone(),kind:"CheckRun".into(),subject_id:"42".into(),
                        remote_revision:check_id.into(),url:format!("{pull}/checks"),head:Some(head),
                        payload:json!({"name":name,"appId":999,"state":"completed","conclusion":conclusion}),
                        source_updated_at_ms:Some(T0+1),observed_at_ms:T0+1,
                    })?;
                }
                Ok(())
            }
        });
        assert!(matches!(readiness("stale-review", &barrier), DomainQueryReply::Result {
            result:OperationResult::ReviewsReadiness {value},..
        } if !value.ready && value.blocker_ids.0 == vec![repository.clone()]));
        let mut candidate_barrier = barrier.clone();
        candidate_barrier["repositories"][0]["expectedHead"] = json!(oid(&candidate));
        let request = |key: &str, args: &str, payload: &Value| {
            let mut body = json!({"kind":"reviews.request","rootId":root,"expectedRevision":"1","policyRevision":"1"});
            body[args] = payload.clone();
            app.command(&fx.user,"reviews.request",json!({
                "mode":"Command","protocol":PROTOCOL,"schemaRevision":15,"requestKey":key,"body":body
            }).to_string().as_bytes()).unwrap()
        };
        let refused = |reply: DomainCommandReply, expected: &str| {
            assert!(matches!(&reply,
                CommandReply::Recorded {receipt,..}
                if matches!(&receipt.decision, DomainDecision::Refused {fault}
                    if fault.target_kind.as_ref().is_some_and(|kind| kind.0 == expected))
            ), "{reply:?}");
        };
        refused(request("review-at-cap", "barrier", &candidate_barrier), "review_round_cap");
        let report = json!({
            "repositoryId":repository,"originalReviewId":review.id,"reviewedHead":oid(&head),
            "candidateHead":oid(&candidate),"preservesProductBehavior":true,"preservesCoverage":true,
            "preservesRequiredGates":true,"rationale":"Only the CI environment fixture changes.",
            "focusedChecks":[{"id":"build-repaired-success","findingsVerified":[]}]
        });
        let save_report = |report: &Value| app.artifacts().publish_evidence(&*fx.store, Evidence {
            scope:ArtifactScope::Project(project.clone()),producer:fx.user.principal().clone(),
            principal_kind:"Human".into(),agent_session:None,root:Some(root.clone()),
            assignment:None,title:"Focused CI verification".into(),media_type:"application/json".into(),
            tags:vec![],source:json!({"kind":"Fixture"}),
        }, report.to_string().as_bytes(), |_,_| Ok(())).unwrap().0;
        let mut unrelated_report = report.clone();
        unrelated_report["focusedChecks"][0]["id"] = json!("unrelated-candidate-success");
        let proof = json!({
            "originalReviewId":review.id,"expectedReviewRevision":review.revision.to_string(),
            "repositoryId":repository,"reviewedHead":oid(&head),"candidateHead":oid(&candidate),
            "diagnoses":[{"failedCheckId":"build-original-failure","diagnosis":"The test runner lacked its CI retry flag."}],
            "changes":[{"changeDigest":change,"reason":{"kind":"RequiredCheck","failedCheckId":"build-original-failure"}}],
            "focusedCheckIds":["build-repaired-success"],"verificationReport":save_report(&report)
        });
        let mut unrelated = proof.clone();
        unrelated["changes"][0]["changeDigest"] = json!("f".repeat(64));
        refused(request("unrelated-repair", "candidateRepair", &unrelated), "review_candidate_delta");
        unrelated = proof.clone();
        unrelated["focusedCheckIds"] = json!(["unrelated-candidate-success"]);
        unrelated["verificationReport"] = json!(save_report(&unrelated_report));
        refused(request("unrelated-check", "candidateRepair", &unrelated), "review_candidate_delta");
        applied(&request("exact-ci-repair", "candidateRepair", &proof));
        assert!(matches!(readiness("verified-ci-repair", &candidate_barrier), DomainQueryReply::Result {
            result:OperationResult::ReviewsReadiness {value},..
        } if value.ready && value.review_ids.0 == vec![review.id]
            && value.candidate_repairs.as_ref().unwrap().0[0].reviewed_head == oid(&head)));
        app.shutdown().await;
    });
}
