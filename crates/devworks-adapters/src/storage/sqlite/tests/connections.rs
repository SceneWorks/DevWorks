//! Provider connections end to end on the real SQLite store (DW-18): `router.connections` and
//! `router.configure` through the gateway and host authority, with receipts, the router reading
//! the same rows, credentials in a session-only secret store and every provider request answered
//! by a scripted in-memory transport. Nothing here contacts a provider or runs inference.
use super::{Harness, T0};
use crate::storage::sqlite::{MIGRATION_0015_SHA256, MIGRATIONS, SqliteStore};
use devworks_core::authority::HostAuthority;
use devworks_core::authority::service as auth;
use devworks_core::context::{HostIngress, InvocationContext, PrincipalKind};
use devworks_core::gateway::Gateway;
use devworks_core::ports::http::{
    Entropy, HttpError, HttpRequest, HttpResponse, HttpTransport, Method, base64url,
};
use devworks_core::ports::secrets::{Secret, SecretKey, SecretStore, SessionSecrets};
use devworks_core::ports::storage::*;
use devworks_core::protocol::records::{
    ConnectionLifecycle, ConnectionRecord, RouteAvailability, TierName,
};
use devworks_core::protocol::results::{
    DomainCommandReply, DomainDecision, DomainQueryReply, OperationResult,
};
use devworks_core::protocol::{
    ActorId, CommandReply, Counter, DomainErrorCode, DomainFault, Id, Revision,
};
use devworks_core::services::UseCases;
use devworks_core::services::router::InferenceRouter;
use devworks_core::services::router::connections::auth::Tokens;
use devworks_core::services::router::connections::profiles::{AuthEndpoints, risk_notice_sha256};
use devworks_core::services::router::connections::{
    AccessCredential, AccessError, ConnectionService, DISCOVERY_INTERVAL_MS,
    open_router_request_fields,
};
use devworks_core::settings::catalog::AgentRole;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

fn id(s: &str) -> Id {
    Id::new(s).unwrap()
}
fn actor(s: &str) -> ActorId {
    ActorId(id(s))
}

/// One scripted route: method, URL prefix and its queued (status, body, served) responses.
type Route = (Method, String, VecDeque<(u16, String, bool)>);
/// A scripted provider: responses per (method, URL prefix), in order (the last one repeats).
/// Status 0 is a transport failure.
#[derive(Default)]
struct FakeHttp {
    routes: Mutex<Vec<Route>>,
    seen: Mutex<Vec<HttpRequest>>,
    /// Runs once, while the first request to its URL prefix is in flight (a concurrent change).
    during: Mutex<Option<During>>,
}
type During = (String, Box<dyn FnOnce() + Send>);
/// A change to run while one handle is read.
type HandleHook = (Id, Box<dyn FnOnce() + Send>);
type KeyHook = Box<dyn FnOnce(&SecretKey) + Send>;
impl FakeHttp {
    fn during(&self, prefix: &str, f: impl FnOnce() + Send + 'static) {
        *self.during.lock().unwrap() = Some((prefix.to_owned(), Box::new(f)));
    }
    fn on(&self, method: Method, prefix: &str, status: u16, body: Value) {
        let mut routes = self.routes.lock().unwrap();
        let entry = (status, body.to_string(), false);
        if let Some(r) = routes
            .iter_mut()
            .find(|(m, p, _)| *m == method && p == prefix)
        {
            r.2.retain(|e| !e.2);
            r.2.push_back(entry);
        } else {
            routes.push((method, prefix.to_owned(), VecDeque::from([entry])));
        }
    }
    /// Replaces every scripted response of a route.
    fn reset(&self, method: Method, prefix: &str, status: u16, body: Value) {
        self.routes
            .lock()
            .unwrap()
            .retain(|(m, p, _)| !(*m == method && p == prefix));
        self.on(method, prefix, status, body);
    }
    fn requests(&self, prefix: &str) -> Vec<HttpRequest> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.url.starts_with(prefix))
            .cloned()
            .collect()
    }
}
impl HttpTransport for FakeHttp {
    fn send(&self, r: &HttpRequest) -> Result<HttpResponse, HttpError> {
        self.seen.lock().unwrap().push(r.clone());
        let hook = {
            let mut during = self.during.lock().unwrap();
            match during.as_ref() {
                Some((prefix, _)) if r.url.starts_with(prefix.as_str()) => during.take(),
                _ => None,
            }
        };
        if let Some((_, f)) = hook {
            f();
        }
        let mut routes = self.routes.lock().unwrap();
        let Some((_, _, queue)) = routes
            .iter_mut()
            .filter(|(m, p, _)| *m == r.method && r.url.starts_with(p.as_str()))
            .max_by_key(|(_, p, _)| p.len())
        else {
            return Err(HttpError::Unreachable("nothing listens there".into()));
        };
        let (status, body) = if queue.len() > 1 {
            let (s, b, _) = queue.pop_front().unwrap();
            (s, b)
        } else {
            // The last response repeats until a newer one is scripted.
            let front = queue.front_mut().unwrap();
            front.2 = true;
            (front.0, front.1.clone())
        };
        if status == 0 {
            return Err(HttpError::Unreachable("scripted failure".into()));
        }
        Ok(HttpResponse {
            status,
            body: body.into_bytes(),
        })
    }
}

/// The session store, with a change that runs once while a `get` of one handle is in flight
/// (a concurrent rotation or replacement).
struct Hooked {
    inner: Arc<SessionSecrets>,
    during_get: Mutex<Option<HandleHook>>,
    during_put: Mutex<Option<KeyHook>>,
    during_delete: Mutex<Option<KeyHook>>,
}
impl Hooked {
    fn during_get(&self, handle: &Id, f: impl FnOnce() + Send + 'static) {
        *self.during_get.lock().unwrap() = Some((handle.clone(), Box::new(f)));
    }
}
impl SecretStore for Hooked {
    fn name(&self) -> &'static str {
        self.inner.name()
    }
    fn put(
        &self,
        key: &SecretKey,
        secret: &Secret,
    ) -> Result<(), devworks_core::ports::secrets::SecretError> {
        let hook = self.during_put.lock().unwrap().take();
        if let Some(hook) = hook {
            self.inner.put(key, secret)?;
            hook(key);
        }
        // With a hook, model an external write completing after the interleaved work.
        self.inner.put(key, secret)
    }
    fn get(
        &self,
        key: &SecretKey,
    ) -> Result<Option<Secret>, devworks_core::ports::secrets::SecretError> {
        let hook = {
            let mut during = self.during_get.lock().unwrap();
            match during.as_ref() {
                Some((h, _)) if *h == key.handle => during.take(),
                _ => None,
            }
        };
        if let Some((_, f)) = hook {
            f();
        }
        self.inner.get(key)
    }
    fn delete(&self, key: &SecretKey) -> Result<bool, devworks_core::ports::secrets::SecretError> {
        let hook = self.during_delete.lock().unwrap().take();
        if let Some(hook) = hook {
            hook(key);
        }
        self.inner.delete(key)
    }
    fn list(&self, namespace: &str) -> Result<Vec<Id>, devworks_core::ports::secrets::SecretError> {
        self.inner.list(namespace)
    }
}

/// Deterministic "randomness" (tests only).
struct Counting(AtomicU8);
impl Entropy for Counting {
    fn fill(&self, buf: &mut [u8]) {
        for b in buf {
            *b = self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
}

const ANTHROPIC: &str = "https://api.anthropic.test";
const CLAUDE_TOKEN: &str = "https://console.anthropic.test/v1/oauth/token";
const CODEX_ISSUER: &str = "https://auth.openai.test";
const CODEX_API: &str = "https://chatgpt.test/backend-api/codex";
const OPENROUTER: &str = "https://openrouter.test/api/v1";

struct Cx {
    h: Harness,
    store: Arc<SqliteStore>,
    svc: Arc<ConnectionService>,
    cases: UseCases,
    http: Arc<FakeHttp>,
    transport: Option<Arc<dyn HttpTransport>>,
    secrets: Arc<SessionSecrets>,
    hooked: Arc<Hooked>,
    n: AtomicU64,
}

impl Cx {
    fn new() -> Self {
        Self::with_transport(None)
    }
    fn with_transport(transport: Option<Arc<dyn HttpTransport>>) -> Self {
        let cx = Self::open(
            Harness::new(),
            Arc::new(FakeHttp::default()),
            Arc::new(SessionSecrets::new()),
            transport,
        );
        cx.write(|tx| {
            for (a, k) in [
                ("user-a", PrincipalKind::Human),
                ("user-b", PrincipalKind::Human),
                ("agent-a", PrincipalKind::Agent),
            ] {
                tx.actors().register(&actor(a), k, a)?;
            }
            Ok(())
        });
        let by = cx.user();
        cx.write(move |tx| {
            auth::bind_principal(
                tx,
                &by,
                NewPrincipalBinding {
                    actor: actor("agent-a"),
                    kind: PrincipalKind::Agent,
                    role: Some(AgentRole::Worker),
                    project_id: None,
                    tool_families: None,
                    bound_by: actor("user-a"),
                },
                None,
            )
            .map_err(|e| StorageError::InvalidRecord(format!("{e:?}")))
        });
        cx
    }
    fn open(
        h: Harness,
        http: Arc<FakeHttp>,
        secrets: Arc<SessionSecrets>,
        transport: Option<Arc<dyn HttpTransport>>,
    ) -> Self {
        let store = Arc::new(h.store());
        let hooked = Arc::new(Hooked {
            inner: secrets.clone(),
            during_get: Mutex::new(None),
            during_put: Mutex::new(None),
            during_delete: Mutex::new(None),
        });
        let svc = Arc::new(
            ConnectionService::new(
                h.ids.clone(),
                h.clock.clone(),
                store.clone(),
                transport.clone().unwrap_or_else(|| http.clone()),
                hooked.clone(),
                Arc::new(Counting(AtomicU8::new(0))),
            )
            .with_endpoints(AuthEndpoints {
                claude_authorize_url: "https://claude.test/oauth/authorize".into(),
                claude_token_url: CLAUDE_TOKEN.into(),
                codex_issuer: CODEX_ISSUER.into(),
                ..AuthEndpoints::default()
            }),
        );
        let router = Arc::new(InferenceRouter::new(
            h.ids.clone(),
            h.clock.clone(),
            svc.clone(),
        ));
        let cases = UseCases::new()
            .with_settings(Arc::new(
                devworks_core::services::settings::SettingsService {
                    roles: Arc::new(devworks_core::authority::HostRoles {
                        store: store.clone(),
                    }),
                    paths: Arc::new(NoPaths),
                    ids: h.ids.clone(),
                },
            ))
            .with_router(router)
            .with_connections(svc.clone());
        Self {
            h,
            store,
            svc,
            cases,
            http,
            transport,
            secrets,
            hooked,
            n: AtomicU64::new(0),
        }
    }
    /// A process restart over the same data root, secret store and provider.
    fn restart(self) -> Self {
        let Cx {
            h,
            store,
            svc,
            cases,
            http,
            transport,
            secrets,
            hooked,
            n,
        } = self;
        drop((cases, svc, store, hooked));
        let cx = Self::open(h, http, secrets, transport);
        cx.n.store(n.load(Ordering::SeqCst), Ordering::SeqCst);
        cx
    }
    fn advance(&self, ms: i64) {
        self.h.clock.0.fetch_add(ms, Ordering::SeqCst);
    }
    fn now(&self) -> i64 {
        self.h.clock.0.load(Ordering::SeqCst)
    }
    fn ctx(&self, who: &str, kind: PrincipalKind) -> InvocationContext {
        let info = self.store.info();
        HostIngress::new(&*self.store).context(
            actor(who),
            kind,
            id("invocation-1"),
            id("ui-main"),
            Counter::new(info.restore_epoch).unwrap(),
            Revision::new(1).unwrap(),
        )
    }
    fn user(&self) -> InvocationContext {
        self.ctx("user-a", PrincipalKind::Human)
    }
    fn write<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut dyn WriteTransaction) -> Result<T, StorageError> + Send + 'static,
    ) -> T {
        run_write(&*self.store, WriteOptions::fixture(), f).expect("write")
    }
    fn read<T>(&self, f: impl FnOnce(&dyn ReadSnapshot) -> Result<T, StorageError>) -> T {
        read_snapshot(&*self.store, &ReadOptions::default(), f).expect("read")
    }
    fn authority(&self) -> HostAuthority<'_> {
        HostAuthority {
            store: &*self.store,
            clock: &*self.h.clock,
            protected_branches: &[],
        }
    }
    fn command_keyed(
        &self,
        ctx: &InvocationContext,
        op: &str,
        key: &str,
        mut body: Value,
        revision: Option<u32>,
    ) -> DomainCommandReply {
        body["kind"] = json!(op);
        let mut frame =
            json!({"mode": "Command", "protocol": "1.0-draft.1", "requestKey": key, "body": body});
        if let Some(r) = revision {
            frame["schemaRevision"] = json!(r);
        }
        let authority = self.authority();
        let gateway = Gateway {
            authority: &authority,
            store: &*self.store,
            ids: &*self.h.ids,
        };
        self.cases
            .command(&gateway, ctx, op, frame.to_string().as_bytes())
            .expect("addressable")
    }
    fn configure_as(&self, ctx: &InvocationContext, action: Value) -> DomainCommandReply {
        let key = format!("key-{}", self.n.fetch_add(1, Ordering::SeqCst));
        self.command_keyed(
            ctx,
            "router.configure",
            &key,
            json!({"action": action}),
            Some(2),
        )
    }
    fn configure(&self, action: Value) -> DomainCommandReply {
        self.configure_as(&self.user(), action)
    }
    fn query(
        &self,
        ctx: &InvocationContext,
        op: &str,
        mut body: Value,
        revision: Option<u32>,
    ) -> DomainQueryReply {
        body["kind"] = json!(op);
        let mut frame =
            json!({"mode": "Query", "protocol": "1.0-draft.1", "queryId": "q-1", "body": body});
        if let Some(r) = revision {
            frame["schemaRevision"] = json!(r);
        }
        let authority = self.authority();
        let gateway = Gateway {
            authority: &authority,
            store: &*self.store,
            ids: &*self.h.ids,
        };
        self.cases
            .query(&gateway, ctx, op, frame.to_string().as_bytes())
            .expect("addressable")
    }
    fn connections_as(&self, ctx: &InvocationContext, revision: u32) -> Vec<ConnectionRecord> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let mut page = json!({"limit": 2});
            if let Some(c) = &cursor {
                page["cursor"] = json!(c);
            }
            match result(self.query(
                ctx,
                "router.connections",
                json!({"page": page}),
                Some(revision),
            )) {
                OperationResult::RouterConnections { value } => {
                    out.extend(value.items.0);
                    match value.next_cursor {
                        Some(c) => cursor = Some(c.0),
                        None => return out,
                    }
                }
                other => panic!("{other:?}"),
            }
        }
    }
    fn connection(&self, connection: &str) -> ConnectionRecord {
        self.connections_as(&self.user(), 2)
            .into_iter()
            .find(|c| c.id.as_str() == connection)
            .expect("listed")
    }
    fn row(&self, connection: &str) -> StoredConnection {
        let c = id(connection);
        self.read(move |r| r.router().connection(&c))
            .expect("stored")
    }
    fn availability(&self, model: &str) -> RouteAvailability {
        match result(self.query(
            &self.user(),
            "router.availability",
            json!({"intent": {"kind": "Model", "modelId": model}, "effort": "Default",
                "requiredCapabilities": []}),
            Some(2),
        )) {
            OperationResult::RouterAvailability { value } => value,
            other => panic!("{other:?}"),
        }
    }
    /// Creates a connection with a caller-chosen ID.
    fn add(&self, connection: &str, profile: &str, endpoint: &str, key: Option<&Id>) -> i64 {
        let mut action = json!({"kind": "Connection", "connectionId": connection,
            "name": connection, "profile": profile, "endpoint": endpoint});
        if let Some(k) = key {
            action["credentialRef"] = json!(k.as_str());
        }
        summary(self.configure(action)).1
    }
    fn stage(&self, key: &str) -> Id {
        self.svc
            .stage_api_key(&actor("user-a"), Secret::new(key))
            .expect("staged")
    }
    fn secret(&self, handle: &Id) -> Option<Secret> {
        let ns = self.store.info().store_id.0.as_str().to_owned();
        self.secrets
            .get(&SecretKey::new(ns, handle.clone()))
            .unwrap()
    }
    /// Every text value of every table, to prove a secret never reached SQLite.
    fn database_text(&self) -> String {
        self.store
            .with_writer_connection(|c| {
                let tables: Vec<String> = super::super::conn::db(
                    c.prepare("SELECT name FROM sqlite_schema WHERE type='table'")
                        .and_then(|mut s| {
                            s.query_map([], |r| r.get::<_, String>(0))?
                                .collect::<rusqlite::Result<Vec<_>>>()
                        }),
                )?;
                let mut out = String::new();
                for t in tables {
                    let mut st =
                        super::super::conn::db(c.prepare(&format!("SELECT * FROM \"{t}\"")))?;
                    let n = st.column_count();
                    let rows = super::super::conn::db(
                        st.query_map([], |r| {
                            let mut line = String::new();
                            for i in 0..n {
                                if let Ok(rusqlite::types::ValueRef::Text(b)) = r.get_ref(i) {
                                    line.push_str(&String::from_utf8_lossy(b));
                                    line.push('|');
                                }
                            }
                            Ok(line)
                        })
                        .and_then(|r| r.collect::<rusqlite::Result<Vec<_>>>()),
                    )?;
                    out.push_str(&rows.join("\n"));
                }
                Ok(out)
            })
            .unwrap()
    }
}

struct NoPaths;
impl devworks_core::services::settings::PathProbe for NoPaths {
    fn probe(&self, _: &str) -> devworks_core::services::settings::PathHealth {
        devworks_core::services::settings::PathHealth::Missing
    }
}

fn recorded(reply: DomainCommandReply) -> DomainDecision {
    match reply {
        CommandReply::Recorded { receipt, .. } => receipt.decision,
        other => panic!("expected a recorded decision, got {other:?}"),
    }
}
/// `(id, revision, applied)` of a `router.configure` summary.
fn summary(reply: DomainCommandReply) -> (String, i64, bool) {
    match recorded(reply) {
        DomainDecision::Applied {
            result: OperationResult::RouterConfigure { value },
        } => (value.id.as_str().to_owned(), value.revision.get(), true),
        DomainDecision::NoChange {
            result: OperationResult::RouterConfigure { value },
        } => (value.id.as_str().to_owned(), value.revision.get(), false),
        other => panic!("expected a configure summary, got {other:?}"),
    }
}
fn refused(reply: DomainCommandReply) -> DomainFault {
    match recorded(reply) {
        DomainDecision::Refused { fault } => fault,
        other => panic!("expected a refusal, got {other:?}"),
    }
}
fn result(reply: DomainQueryReply) -> OperationResult {
    match reply {
        DomainQueryReply::Result { result, .. } => result,
        other => panic!("expected a result, got {other:?}"),
    }
}
fn codes(a: &RouteAvailability) -> Vec<&str> {
    a.blocked_reason_codes
        .0
        .iter()
        .map(|c| c.0.as_str())
        .collect()
}
fn lifecycle(c: &ConnectionRecord) -> ConnectionLifecycle {
    c.lifecycle
        .clone()
        .expect("revision 2 carries the lifecycle")
}
fn is(l: ConnectionLifecycle, want: &str) -> bool {
    serde_json::to_value(l).unwrap() == json!(want)
}
fn jwt(claims: Value) -> String {
    format!("e30.{}.sig", base64url(claims.to_string().as_bytes()))
}
fn header<'a>(r: &'a HttpRequest, name: &str) -> Option<&'a str> {
    r.header_value(name)
}
fn body_json(r: &HttpRequest) -> Value {
    serde_json::from_slice(r.body.as_deref().unwrap()).unwrap()
}
fn body_form(r: &HttpRequest) -> String {
    String::from_utf8(r.body.clone().unwrap()).unwrap()
}

// ---------------------------------------------------------------------------------------------

#[test]
fn api_key_connections_publish_test_replace_and_remove_their_credential() {
    let cx = Cx::new();
    let key = cx.stage("sk-ant-api-first");
    cx.add("anthropic", "AnthropicMessages", ANTHROPIC, Some(&key));
    let c = cx.connection("anthropic");
    assert!(is(lifecycle(&c), "Connected"));
    assert_eq!(
        c.credential_ref.as_ref().map(Id::as_str),
        Some(key.as_str())
    );
    assert_eq!(c.credential_revision.as_ref().map(Counter::get), Some(1));
    assert_eq!(
        cx.secret(&key),
        Some(Secret::new(r#"{"key":"sk-ant-api-first","kind":"apiKey"}"#,))
    );

    // A catalog model of this profile, its context window unknown until discovered.
    let model = json!({"id": "opus-api", "displayName": "Opus (API)",
        "endpointProfile": "AnthropicMessages", "upstreamModelId": "claude-opus-5-5",
        "enabled": true, "tierMemberships": [], "efforts": ["Low", "High"],
        "imageInput": true, "tools": true, "revision": "1"});
    assert!(summary(cx.configure(json!({"kind": "Model", "model": model}))).2);

    // The connection test is an authenticated model list, never an inference.
    cx.http.on(
        Method::Get,
        &format!("{ANTHROPIC}/v1/models"),
        200,
        json!({
        "data": [{"id": "claude-opus-5-5", "max_input_tokens": 1000000},
                 {"id": "claude-haiku-5-5"}],
        "has_more": false}),
    );
    let (_, _, changed) = summary(
        cx.configure(json!({"kind": "SignIn", "connectionId": "anthropic",
        "action": "Inspect"})),
    );
    assert!(changed);
    let sent = cx.http.requests(&format!("{ANTHROPIC}/v1/models"));
    assert_eq!(header(&sent[0], "x-api-key"), Some("sk-ant-api-first"));
    assert_eq!(header(&sent[0], "anthropic-version"), Some("2023-06-01"));
    // Never the subscription identity or beta on the API-key profile.
    assert_eq!(header(&sent[0], "anthropic-beta"), None);
    assert_eq!(header(&sent[0], "authorization"), None);
    let c = cx.connection("anthropic");
    assert_eq!(c.healthy, Some(true));
    assert_eq!(c.discovered_model_count.as_ref().map(Counter::get), Some(2));
    let m = cx
        .read(|r| r.router().route_model(&id("opus-api")))
        .unwrap();
    assert_eq!(
        m.context_tokens,
        Some(1_000_000),
        "discovered context window applied"
    );
    assert!(cx.availability("opus-api").available);

    // Replacement: a new handle, the next credential revision, the old secret deleted.
    let revision = c.revision.get();
    let second = cx.stage("sk-ant-api-second");
    assert!(
        summary(
            cx.configure(json!({"kind": "Connection", "connectionId": "anthropic",
        "expectedRevision": revision.to_string(), "name": "Anthropic",
        "profile": "AnthropicMessages", "endpoint": ANTHROPIC,
        "credentialRef": second.as_str()}))
        )
        .2
    );
    let c = cx.connection("anthropic");
    assert_eq!(
        c.credential_ref.as_ref().map(Id::as_str),
        Some(second.as_str())
    );
    assert_eq!(c.credential_revision.as_ref().map(Counter::get), Some(2));
    assert_eq!(cx.secret(&key), None, "the replaced key is deleted");
    // A stale revision is a conflict, not a silent overwrite.
    let stale = refused(
        cx.configure(json!({"kind": "Connection", "connectionId": "anthropic",
        "expectedRevision": revision.to_string(), "name": "x", "profile": "AnthropicMessages",
        "endpoint": ANTHROPIC})),
    );
    assert_eq!(stale.code, DomainErrorCode::RevisionConflict);

    // Removal of the key keeps the connection; the router then needs credentials.
    assert!(
        summary(
            cx.configure(json!({"kind": "SignIn", "connectionId": "anthropic",
        "action": "Disconnect"}))
        )
        .2
    );
    let c = cx.connection("anthropic");
    assert!(is(lifecycle(&c), "Disconnected"));
    assert_eq!(c.credential_ref, None);
    assert_eq!(cx.secret(&second), None);
    assert!(codes(&cx.availability("opus-api")).contains(&"CredentialsRequired"));

    // The bound-model guard: a connection a model is bound to cannot be removed.
    let c = cx.connection("anthropic");
    let bound = json!({"id": "opus-api", "displayName": "Opus (API)",
        "endpointProfile": "AnthropicMessages", "upstreamModelId": "claude-opus-5-5",
        "enabled": true, "tierMemberships": [], "efforts": ["Low", "High"],
        "imageInput": true, "tools": true, "revision": "1", "connectionId": "anthropic",
        "contextTokens": "1000000"});
    let m = cx
        .read(|r| r.router().route_model(&id("opus-api")))
        .unwrap();
    assert!(
        summary(cx.configure(json!({"kind": "Model", "model": bound,
        "expectedRevision": m.revision.to_string()})))
        .2
    );
    let in_use = refused(cx.configure(json!({"kind": "RemoveConnection",
        "connectionId": "anthropic", "expectedRevision": c.revision.get().to_string()})));
    assert_eq!(in_use.code, DomainErrorCode::Conflict);

    // No key ever reached SQLite (rows, receipts, history).
    let text = cx.database_text();
    assert!(!text.contains("sk-ant-api-first") && !text.contains("sk-ant-api-second"));
}

#[test]
fn connection_removal_confirms_all_discovered_models_and_retires_the_credential() {
    let cx = Cx::new();
    let key = cx.stage("claude-fixture-key");
    let (connection, models) = removal_fixture(&cx, &key, 11);
    let preview = connection.removal_preview.as_ref().unwrap();
    assert_eq!(preview.discovered_model_count.get(), 11);
    assert_eq!(preview.protected_model_count.get(), 0);
    assert!(
        cx.connection(connection.id.as_str())
            .removal_preview
            .is_none()
    );
    assert_eq!(
        refused(cx.configure(
            json!({"kind":"RemoveConnection","connectionId":connection.id,
            "expectedRevision":connection.revision})
        ))
        .target_kind
        .unwrap()
        .0,
        "connection_in_use"
    );
    // Historical route evidence does not depend on the catalog row continuing to exist.
    let pin_model = models[0].clone();
    let connection_id = connection.id.clone();
    let pin = cx.write(move |tx| {
        tx.router().put_session_pin(
            &StoredPin {
                session_id: id("old-chat"),
                pin_id: id("old-route"),
                revision: 1,
                model_id: pin_model,
                connection_id,
                upstream_model_id: Some("claude-fixture-0".into()),
                endpoint_profile: Some("AnthropicMessages".into()),
                identity_origin: "Resolved".into(),
                intent: json!({"kind":"DevWorksAuto"}).to_string(),
                requested_effort: "Default".into(),
                effective_effort: "Default".into(),
                required_capabilities: vec![],
                replaced_pin_id: None,
                reason: "Initial".into(),
                updated_at_ms: T0,
            },
            None,
        )
    });
    let action = confirmed_removal(&connection);
    let scope = cx.user();
    for _ in 0..2 {
        assert!(
            summary(cx.command_keyed(
                &scope,
                "router.configure",
                "confirmed-removal",
                json!({"action":action}),
                Some(5)
            ))
            .2
        );
    }
    assert!(cx.read(|r| r.router().connection(&connection.id)).is_none());
    for model in &models {
        assert!(cx.read(|r| r.router().route_model(model)).is_none());
    }
    assert_eq!(
        cx.read(|r| r.router().session_pin(&id("old-chat"))),
        Some(pin)
    );
    assert!(cx.secret(&key).is_none());
}

fn removal_fixture(cx: &Cx, key: &Id, model_count: usize) -> (ConnectionRecord, Vec<Id>) {
    use devworks_core::services::router::connections::discovered_model_id;
    let connection = id("remove-provider");
    cx.add(
        connection.as_str(),
        "AnthropicMessages",
        ANTHROPIC,
        Some(key),
    );
    let names: Vec<_> = (0..model_count)
        .map(|i| format!("claude-fixture-{i}"))
        .collect();
    let data: Vec<_> = names.iter().map(|name| json!({"id":name})).collect();
    cx.http.on(
        Method::Get,
        &format!("{ANTHROPIC}/v1/models"),
        200,
        json!({"data":data,"has_more":false}),
    );
    summary(cx.configure(json!({"kind":"SignIn","connectionId":connection,"action":"Inspect"})));
    let models = names
        .iter()
        .map(|name| discovered_model_id("AnthropicMessages", &connection, name))
        .collect();
    (removal_record(cx, &connection), models)
}

fn removal_record(cx: &Cx, id: &Id) -> ConnectionRecord {
    cx.connections_as(&cx.user(), 4)
        .into_iter()
        .find(|c| &c.id == id)
        .expect("listed")
}

fn confirmed_removal(connection: &ConnectionRecord) -> Value {
    json!({"kind":"RemoveConnectionWithDiscoveredModels","connectionId":connection.id,
        "expectedRevision":connection.revision,
        "bindingDigest":connection.removal_preview.as_ref().unwrap().binding_digest})
}

#[test]
fn connection_removal_refuses_stale_and_manually_configured_discovery_shaped_bindings() {
    use devworks_core::services::router::connections::discovered_model_id;
    let cx = Cx::new();
    let key = cx.stage("claude-fixture-key");
    let (connection, models) = removal_fixture(&cx, &key, 1);
    let model = models[0].clone();
    cx.write(move |tx| {
        let mut current = tx.router().route_model(&model)?.unwrap();
        current.context_tokens = Some(9000);
        tx.router()
            .put_route_model(&current, Some(current.revision))
    });
    let changed = removal_record(&cx, &connection.id);
    assert_eq!(
        changed
            .removal_preview
            .as_ref()
            .unwrap()
            .discovered_model_count
            .get(),
        1
    );
    let refused_stale = refused(cx.command_keyed(
        &cx.user(),
        "router.configure",
        "stale-removal",
        json!({"action":confirmed_removal(&connection)}),
        Some(5),
    ));
    assert_eq!(
        refused_stale.target_kind.unwrap().0,
        "connection_models_changed"
    );

    let configured = discovered_model_id("AnthropicMessages", &connection.id, "manual-model");
    summary(cx.configure(json!({"kind":"Model","model":{"id":configured,"displayName":"My Claude",
        "endpointProfile":"AnthropicMessages","upstreamModelId":"manual-model","connectionId":connection.id,
        "enabled":false,"tierMemberships":[],"efforts":[],"imageInput":false,"tools":false,"revision":"1"}})));
    let current = removal_record(&cx, &connection.id);
    assert_eq!(
        current
            .removal_preview
            .as_ref()
            .unwrap()
            .protected_model_count
            .get(),
        1
    );
    let refused_protected = refused(cx.command_keyed(
        &cx.user(),
        "router.configure",
        "protected-removal",
        json!({"action":confirmed_removal(&current)}),
        Some(5),
    ));
    assert_eq!(
        refused_protected.target_kind.unwrap().0,
        "connection_in_use"
    );
    assert!(cx.read(|r| r.router().route_model(&models[0])).is_some());
    assert!(cx.read(|r| r.router().route_model(&configured)).is_some());
    assert!(cx.secret(&key).is_some());
}

#[test]
fn connection_removal_rolls_back_models_and_credential_if_connection_deletion_fails() {
    let cx = Cx::new();
    let key = cx.stage("claude-fixture-key");
    let (connection, models) = removal_fixture(&cx, &key, 2);
    // The adapter deletes the connection last. A trigger abort here exercises rollback after
    // the model rows were already deleted inside the transaction.
    cx.h.raw()
        .execute_batch(
            "CREATE TRIGGER fixture_connection_delete BEFORE DELETE ON router_connections
         BEGIN SELECT RAISE(ABORT, 'fixture connection delete'); END;",
        )
        .unwrap();
    let frame = json!({"mode":"Command","protocol":"1.0-draft.1","schemaRevision":5,"requestKey":"fail-removal",
        "body":{"kind":"router.configure","action":confirmed_removal(&connection)}});
    let gateway = Gateway {
        authority: &cx.authority(),
        store: &*cx.store,
        ids: &*cx.h.ids,
    };
    let outcome = cx.cases.command(
        &gateway,
        &cx.user(),
        "router.configure",
        frame.to_string().as_bytes(),
    );
    assert!(
        !matches!(outcome, Ok(CommandReply::Recorded { receipt, .. }) if matches!(receipt.decision, DomainDecision::Applied { .. }))
    );
    assert!(cx.read(|r| r.router().connection(&connection.id)).is_some());
    for model in models {
        assert!(cx.read(|r| r.router().route_model(&model)).is_some());
    }
    assert!(cx.secret(&key).is_some());
}

#[test]
fn connection_removal_counts_discovery_suffixes_and_protects_tier_and_decision_models() {
    use devworks_core::services::router::connections::discovered_model_id;
    let cx = Cx::new();
    let key = cx.stage("claude-fixture-key");
    let connection_id = id("remove-provider");
    cx.add(
        connection_id.as_str(),
        "AnthropicMessages",
        ANTHROPIC,
        Some(&key),
    );
    let canonical = discovered_model_id("AnthropicMessages", &connection_id, "claude-fixture-0");
    summary(cx.configure(json!({"kind":"Model","model":{"id":canonical,"displayName":"Manual",
        "endpointProfile":"AnthropicMessages","upstreamModelId":"other-model",
        "enabled":false,"tierMemberships":[],"efforts":[],"imageInput":false,"tools":false,"revision":"1"}})));
    cx.http.on(
        Method::Get,
        &format!("{ANTHROPIC}/v1/models"),
        200,
        json!({"data":[{"id":"claude-fixture-0"}],"has_more":false}),
    );
    summary(cx.configure(json!({"kind":"SignIn","connectionId":connection_id,"action":"Inspect"})));
    let before = removal_record(&cx, &connection_id);
    assert_eq!(
        before.removal_preview.unwrap().discovered_model_count.get(),
        1
    );
    let suffix = format!("{}_1", canonical.as_str());
    let revision = cx
        .read(|r| {
            r.configuration().current(
                &ConfigScope::Workspace,
                devworks_core::settings::model::NAMESPACE,
            )
        })
        .map_or(1, |setting| setting.revision);
    summary(cx.configure(json!({"kind":"Tier","tier":"High",
        "expectedRevision":revision.to_string(),"memberIds":[suffix]})));
    let tiers = removal_record(&cx, &connection_id).removal_preview.unwrap();
    assert_eq!(tiers.discovered_model_count.get(), 0);
    assert_eq!(tiers.protected_model_count.get(), 1);

    cx.add(
        "one-decision",
        "SystemOne",
        "http://localhost:8000/v1",
        None,
    );
    summary(cx.configure(json!({"kind":"DecisionModel","model":{
        "id":"decision","revision":"1","displayName":"Decision","connectionId":"one-decision",
        "upstreamModelId":"vllm-sr/jev","questionTypes":["choice"],"acceptsImages":false,
        "acceptsVideos":false,"enabled":false,"extensionQuestionSchemas":[],
        "resultSchema":{"schemaId":"systemone/result","revision":"1","sha256":"a".repeat(64)}
    }})));
    let connection = removal_record(&cx, &id("one-decision"));
    let decision = connection.removal_preview.unwrap();
    assert_eq!(decision.discovered_model_count.get(), 0);
    assert_eq!(decision.protected_model_count.get(), 1);
}

#[test]
fn staged_keys_are_bound_to_their_principal_and_only_publish_to_key_profiles() {
    let cx = Cx::new();
    let key = cx.stage("sk-or-key");
    // Another human cannot publish a key they did not stage.
    let other = cx.ctx("user-b", PrincipalKind::Human);
    let f = refused(cx.configure_as(&other, json!({"kind": "Connection", "connectionId": "or",
        "name": "OpenRouter", "profile": "OpenRouterChat", "endpoint": "https://openrouter.test/api/v1",
        "credentialRef": key.as_str()})));
    assert_eq!(f.code, DomainErrorCode::NotFound);
    // A subscription profile never takes a key: its credential comes only from its sign-in.
    let f = refused(
        cx.configure(json!({"kind": "Connection", "connectionId": "codex",
        "name": "Codex", "profile": "CodexSubscriptionResponses", "endpoint": CODEX_API,
        "credentialRef": key.as_str()})),
    );
    assert_eq!(f.code, DomainErrorCode::InvalidArgument);
    // An agent cannot configure connections at all (human configuration).
    let agent = cx.ctx("agent-a", PrincipalKind::Agent);
    let denied = cx.configure_as(
        &agent,
        json!({"kind": "Connection", "connectionId": "or",
        "name": "OpenRouter", "profile": "OpenRouterChat",
        "endpoint": "https://openrouter.test/api/v1"}),
    );
    assert!(!matches!(denied, CommandReply::Recorded { receipt, .. }
        if matches!(receipt.decision, DomainDecision::Applied { .. })));
    // Plain HTTP only for explicitly configured compatible endpoints.
    let f = refused(cx.configure(json!({"kind": "Connection", "connectionId": "or",
        "name": "OpenRouter", "profile": "OpenRouterChat", "endpoint": "http://openrouter.test/api/v1"})));
    assert_eq!(f.code, DomainErrorCode::InvalidArgument);
    // The owner can.
    cx.add(
        "or",
        "OpenRouterChat",
        "https://openrouter.test/api/v1",
        Some(&key),
    );
    assert!(cx.secret(&key).is_some());
    // Agents may read connections, never a credential value.
    let listed = cx.connections_as(&agent, 2);
    assert_eq!(listed.len(), 1);
    assert!(
        !serde_json::to_string(&listed)
            .unwrap()
            .contains("sk-or-key")
    );
}

#[test]
fn a_claude_subscription_is_disabled_until_the_exact_notice_is_accepted_and_signs_in_with_pkce() {
    let cx = Cx::new();
    cx.add("claude", "ClaudeSubscriptionMessages", ANTHROPIC, None);
    let c = cx.connection("claude");
    assert!(is(lifecycle(&c), "Disabled"));
    assert!(!c.subscription_risk_accepted);
    assert!(codes(&cx.availability("opus")).contains(&"ConnectionDisabled"));
    // No sign-in before acceptance.
    let f = refused(
        cx.configure(json!({"kind": "SignIn", "connectionId": "claude",
        "action": "BeginSignIn"})),
    );
    assert_eq!(f.code, DomainErrorCode::PermissionDenied);
    // Only the exact current notice can be accepted.
    let f = refused(
        cx.configure(json!({"kind": "SubscriptionRisk", "connectionId": "claude",
        "expectedRevision": c.revision.get().to_string(), "noticeSha256": "0".repeat(64),
        "accepted": true})),
    );
    assert_eq!(f.code, DomainErrorCode::SourceChanged);
    assert!(
        summary(
            cx.configure(json!({"kind": "SubscriptionRisk", "connectionId": "claude",
        "expectedRevision": c.revision.get().to_string(), "noticeSha256": risk_notice_sha256(),
        "accepted": true}))
        )
        .2
    );
    let c = cx.connection("claude");
    assert!(c.subscription_risk_accepted);
    assert!(is(lifecycle(&c), "Disconnected"));

    // Browser sign-in: the challenge is shown only to the human who began it.
    assert!(
        summary(
            cx.configure(json!({"kind": "SignIn", "connectionId": "claude",
        "action": "BeginSignIn"}))
        )
        .2
    );
    let c = cx.connection("claude");
    assert!(is(lifecycle(&c), "Authorizing"));
    let challenge = c.sign_in.clone().expect("challenge");
    let url = challenge.authorize_url.expect("authorize URL").0;
    assert!(url.starts_with("https://claude.test/oauth/authorize?code=true&client_id="));
    assert!(url.contains("code_challenge_method=S256"));
    let other = cx.ctx("user-b", PrincipalKind::Human);
    assert!(cx.connections_as(&other, 2)[0].sign_in.is_none());
    let state = url.split("state=").nth(1).unwrap().to_owned();
    let flow = challenge.flow_id.clone();

    // A pasted value with another state is refused before any exchange.
    cx.svc
        .submit_authorization_code(&actor("user-a"), &flow, Secret::new("the-code#forged"))
        .unwrap();
    let f = refused(
        cx.configure(json!({"kind": "SignIn", "connectionId": "claude",
        "action": "CompleteSignIn", "flowId": flow.as_str()})),
    );
    assert_eq!(f.code, DomainErrorCode::InvalidArgument);
    assert!(cx.http.requests(CLAUDE_TOKEN).is_empty());
    // Another principal cannot paste into this sign-in.
    assert!(
        cx.svc
            .submit_authorization_code(&actor("user-b"), &flow, Secret::new("x#y"))
            .is_err()
    );

    cx.http.on(
        Method::Post,
        CLAUDE_TOKEN,
        200,
        json!({"access_token": "at-1",
        "refresh_token": "rt-1", "expires_in": 3600, "account": {"uuid": "account-1"}}),
    );
    cx.svc
        .submit_authorization_code(
            &actor("user-a"),
            &flow,
            Secret::new(format!("the-code#{state}")),
        )
        .unwrap();
    assert!(
        summary(
            cx.configure(json!({"kind": "SignIn", "connectionId": "claude",
        "action": "CompleteSignIn", "flowId": flow.as_str()}))
        )
        .2
    );
    let exchange = &cx.http.requests(CLAUDE_TOKEN)[0];
    let body = body_json(exchange);
    assert_eq!(body["grant_type"], "authorization_code");
    assert_eq!(body["code"], "the-code");
    // The verifier the exchange sends is the one whose S256 challenge the browser saw.
    let verifier = body["code_verifier"].as_str().unwrap();
    use sha2::Digest;
    let challenge = base64url(sha2::Sha256::digest(verifier.as_bytes()).as_slice());
    assert!(url.contains(&format!("code_challenge={challenge}")));
    assert_eq!(header(exchange, "user-agent"), Some("simple-router/1.0"));
    let c = cx.connection("claude");
    assert!(is(lifecycle(&c), "Connected"), "{c:?}");
    assert!(
        c.subscription_risk_accepted,
        "the first account binds the acceptance"
    );
    assert!(c.sign_in.is_none());
    assert!(cx.availability("opus").available);
    let text = cx.database_text();
    assert!(!text.contains("at-1") && !text.contains("rt-1") && !text.contains("the-code"));

    // Token refresh: a token near expiry is refreshed once and the rotation persisted.
    cx.http.on(
        Method::Post,
        CLAUDE_TOKEN,
        200,
        json!({"access_token": "at-2",
        "refresh_token": "rt-2", "expires_in": 3600, "account": {"uuid": "account-1"}}),
    );
    cx.advance(3_600_000);
    let before = cx.row("claude");
    let access = cx.svc.access(&id("claude"), None).unwrap();
    assert!(
        matches!(&access.credential, AccessCredential::Bearer { token, .. } if token.expose() == "at-2")
    );
    let refresh = cx.http.requests(CLAUDE_TOKEN).pop().unwrap();
    assert_eq!(body_json(&refresh)["grant_type"], "refresh_token");
    assert_eq!(body_json(&refresh)["refresh_token"], "rt-1");
    let after = cx.row("claude");
    assert_eq!(after.credential_revision, before.credential_revision + 1);
    assert_eq!(
        cx.secret(before.credential_ref.as_ref().unwrap()),
        None,
        "the rotated handle is deleted"
    );
    // A rejected refresh requires reauthentication of this connection only.
    cx.http.reset(
        Method::Post,
        CLAUDE_TOKEN,
        400,
        json!({"error": "invalid_grant"}),
    );
    cx.advance(3_600_000);
    assert!(matches!(
        cx.svc.access(&id("claude"), None),
        Err(AccessError::ReauthenticationRequired(_))
    ));
    assert!(is(
        lifecycle(&cx.connection("claude")),
        "ReauthenticationRequired"
    ));
    assert!(codes(&cx.availability("opus")).contains(&"CredentialsRequired"));

    // Another account revokes the acceptance.
    let c = cx.connection("claude");
    let _ = c;
    let flow = {
        let reply = cx.configure(json!({"kind": "SignIn", "connectionId": "claude",
            "action": "BeginSignIn"}));
        assert!(summary(reply).2);
        cx.connection("claude").sign_in.unwrap()
    };
    let state = flow
        .authorize_url
        .unwrap()
        .0
        .split("state=")
        .nth(1)
        .unwrap()
        .to_owned();
    cx.http.reset(
        Method::Post,
        CLAUDE_TOKEN,
        200,
        json!({"access_token": "at-3",
        "refresh_token": "rt-3", "expires_in": 3600, "account": {"uuid": "account-2"}}),
    );
    cx.svc
        .submit_authorization_code(
            &actor("user-a"),
            &flow.flow_id,
            Secret::new(format!("c2#{state}")),
        )
        .unwrap();
    assert!(
        summary(
            cx.configure(json!({"kind": "SignIn", "connectionId": "claude",
        "action": "CompleteSignIn", "flowId": flow.flow_id.as_str()}))
        )
        .2
    );
    let c = cx.connection("claude");
    assert!(
        !c.subscription_risk_accepted,
        "a new account needs a new acceptance"
    );
    assert!(is(lifecycle(&c), "Disabled"));
}

#[test]
fn risk_acceptance_is_revoked_by_endpoint_changes_and_restore() {
    let cx = Cx::new();
    cx.add("claude", "ClaudeSubscriptionMessages", ANTHROPIC, None);
    let c = cx.connection("claude");
    summary(
        cx.configure(json!({"kind": "SubscriptionRisk", "connectionId": "claude",
        "expectedRevision": c.revision.get().to_string(), "noticeSha256": risk_notice_sha256(),
        "accepted": true})),
    );
    let c = cx.connection("claude");
    assert!(c.subscription_risk_accepted);
    // Another endpoint is not what was accepted.
    summary(
        cx.configure(json!({"kind": "Connection", "connectionId": "claude",
        "expectedRevision": c.revision.get().to_string(), "name": "Claude",
        "profile": "ClaudeSubscriptionMessages", "endpoint": "https://proxy.example.test"})),
    );
    let c = cx.connection("claude");
    assert!(!c.subscription_risk_accepted);
    assert!(is(lifecycle(&c), "Disabled"));
    // Accept again, then restore the workspace: the acceptance does not survive a restore.
    summary(
        cx.configure(json!({"kind": "SubscriptionRisk", "connectionId": "claude",
        "expectedRevision": c.revision.get().to_string(), "noticeSha256": risk_notice_sha256(),
        "accepted": true})),
    );
    assert!(cx.connection("claude").subscription_risk_accepted);
    // A credential published before the restore is not part of the backup either.
    let key = cx.stage("sk-before-restore");
    cx.add(
        "or",
        "OpenRouterChat",
        "https://openrouter.test/api/v1",
        Some(&key),
    );
    assert!(cx.svc.access(&id("or"), None).is_ok());
    cx.store
        .with_writer_connection(|c| {
            super::super::conn::db(c.execute(
                "UPDATE store_meta SET restore_epoch = restore_epoch + 1",
                [],
            ))
        })
        .unwrap();
    let cx = cx.restart();
    let c = cx.connection("claude");
    assert!(
        !c.subscription_risk_accepted,
        "a restore revokes the acceptance"
    );
    assert!(is(
        lifecycle(&cx.connection("or")),
        "ReauthenticationRequired"
    ));
    assert!(matches!(
        cx.svc.access(&id("or"), None),
        Err(AccessError::ReauthenticationRequired(_))
    ));
    assert!(codes(&cx.availability("openrouter-auto")).contains(&"CredentialsRequired"));
}

#[test]
fn codex_device_sign_in_polls_at_its_interval_and_discovers_the_account_models() {
    let cx = Cx::new();
    cx.add("codex", "CodexSubscriptionResponses", CODEX_API, None);
    cx.http.on(
        Method::Post,
        &format!("{CODEX_ISSUER}/api/accounts/deviceauth/usercode"),
        200,
        json!({"device_auth_id": "dev-1", "user_code": "ABCD-EFGH", "interval": "5"}),
    );
    assert!(
        summary(
            cx.configure(json!({"kind": "SignIn", "connectionId": "codex",
        "action": "BeginSignIn"}))
        )
        .2
    );
    let c = cx.connection("codex");
    assert!(is(lifecycle(&c), "Authorizing"));
    let ch = c.sign_in.unwrap();
    assert_eq!(
        ch.user_code.as_ref().map(|l| l.0.as_str()),
        Some("ABCD-EFGH")
    );
    assert_eq!(
        ch.verification_url.as_ref().map(|u| u.0.as_str()),
        Some(&*format!("{CODEX_ISSUER}/codex/device"))
    );
    let poll = format!("{CODEX_ISSUER}/api/accounts/deviceauth/token");
    // Not polled before its interval.
    cx.svc.tick();
    assert!(cx.http.requests(&poll).is_empty());
    // Pending (403) keeps waiting.
    cx.http.on(Method::Post, &poll, 403, json!({}));
    cx.advance(5_000);
    cx.svc.tick();
    assert_eq!(cx.http.requests(&poll).len(), 1);
    assert!(is(lifecycle(&cx.connection("codex")), "Authorizing"));
    // Approved: exchange, publish and discover.
    let id_token = jwt(json!({"https://api.openai.com/auth": {"chatgpt_account_id": "acct-9"}}));
    cx.http.reset(
        Method::Post,
        &poll,
        200,
        json!({"authorization_code": "auth-1", "code_verifier": "ver-1"}),
    );
    cx.http.on(Method::Post, &format!("{CODEX_ISSUER}/oauth/token"), 200,
        json!({"access_token": "codex-at", "refresh_token": "codex-rt", "id_token": id_token, "expires_in": 3600}));
    cx.http.on(
        Method::Get,
        &format!("{CODEX_API}/models"),
        200,
        json!({"models": [{"slug": "gpt-6-luna"}, {"slug": "gpt-6.1-sol"}]}),
    );
    cx.advance(5_000);
    cx.svc.tick();
    let exchange = &cx.http.requests(&format!("{CODEX_ISSUER}/oauth/token"))[0];
    let form = body_form(exchange);
    assert!(form.contains("grant_type=authorization_code") && form.contains("code_verifier=ver-1"));
    assert!(form.contains("redirect_uri=https%3A%2F%2Fauth.openai.test%2Fdeviceauth%2Fcallback"));
    let list = &cx.http.requests(&format!("{CODEX_API}/models"))[0];
    assert!(list.url.ends_with("/models?client_version=99.0.0"));
    assert_eq!(header(list, "chatgpt-account-id"), Some("acct-9"));
    assert_eq!(header(list, "originator"), Some("codex_cli_rs"));
    assert_eq!(header(list, "authorization"), Some("Bearer codex-at"));
    let c = cx.connection("codex");
    assert!(is(lifecycle(&c), "Connected"), "{c:?}");
    assert_eq!(c.discovered_model_ids.as_ref().map(|i| i.0.len()), Some(2));
    assert!(cx.availability("luna").available);
    // A discovered list that does not name a model makes it ineligible (never silently routed).
    assert!(codes(&cx.availability("astra")).contains(&"NotDiscovered"));
    // History records the sign-in without secrets.
    assert!(!cx.database_text().contains("codex-rt"));
}

#[test]
fn codex_refresh_backfills_discovered_tools_without_overwriting_manual_models() {
    use devworks_core::services::router::connections::discovered_model_id;

    let cx = Cx::new();
    cx.add("codex", "CodexSubscriptionResponses", CODEX_API, None);
    codex_device_approved(&cx);
    let list = format!("{CODEX_API}/models");
    cx.http.reset(
        Method::Get,
        &list,
        200,
        json!({"models":[{"slug":"gpt-6.2-sol"},{"slug":"gpt-6.2-astra"}]}),
    );
    cx.advance(5_000);
    cx.svc.tick();

    let discovered =
        |upstream| discovered_model_id("CodexSubscriptionResponses", &id("codex"), upstream);
    let sol = discovered("gpt-6.2-sol");
    let astra = discovered("gpt-6.2-astra");
    let model = |id: &Id| cx.read(|r| r.router().route_model(id)).unwrap();
    let original = model(&sol);
    assert!(!original.tools);
    let revision = model(&astra).revision.to_string();
    summary(
        cx.configure(json!({"kind":"Model","expectedRevision":revision,"model":{
            "id":astra,"displayName":"Custom Astra","revision":revision,
            "endpointProfile":"CodexSubscriptionResponses","upstreamModelId":"gpt-6.2-astra",
            "connectionId":"codex","enabled":true,"tierMemberships":[],"efforts":[],
            "imageInput":false,"tools":false
        }})),
    );
    let edited = model(&astra);
    let refresh = |models: Value| {
        cx.http
            .reset(Method::Get, &list, 200, json!({"models":models}));
        cx.advance(1);
        summary(cx.configure(json!({"kind":"SignIn","connectionId":"codex","action":"Inspect"})));
        assert_eq!(cx.row("codex").healthy, Some(true));
    };
    refresh(json!([
        {"slug":"gpt-6.2-sol","tool_mode":"code_mode_only"},
        {"slug":"gpt-6.2-astra","tool_mode":"direct"}
    ]));
    let corrected = model(&sol);
    assert!(corrected.tools);
    assert_eq!(corrected.connection_id, original.connection_id);
    assert_eq!(corrected.upstream_model_id, original.upstream_model_id);
    assert_eq!(model(&astra), edited);

    refresh(json!([{"slug":"gpt-6.2-sol"},{"slug":"gpt-6.2-astra"}]));
    assert_eq!(model(&sol), corrected);
    assert_eq!(model(&astra), edited);
}

#[test]
fn a_replayed_sign_in_request_starts_nothing_twice() {
    let cx = Cx::new();
    cx.add("codex", "CodexSubscriptionResponses", CODEX_API, None);
    let start = format!("{CODEX_ISSUER}/api/accounts/deviceauth/usercode");
    cx.http.on(
        Method::Post,
        &start,
        200,
        json!({"device_auth_id": "dev-1", "user_code": "ONE", "interval": 5}),
    );
    let body = json!({"action": {"kind": "SignIn", "connectionId": "codex",
        "action": "BeginSignIn"}});
    let first = cx.command_keyed(
        &cx.user(),
        "router.configure",
        "begin-1",
        body.clone(),
        Some(2),
    );
    assert!(summary(first).2);
    let flow = cx.connection("codex").sign_in.unwrap().flow_id;
    // The same request key replays its receipt: no second device code, the same open flow.
    let again = cx.command_keyed(&cx.user(), "router.configure", "begin-1", body, Some(2));
    assert!(summary(again).2);
    assert_eq!(cx.http.requests(&start).len(), 1);
    assert_eq!(cx.connection("codex").sign_in.unwrap().flow_id, flow);
}

#[test]
fn a_new_endpoint_origin_never_receives_the_old_key() {
    let cx = Cx::new();
    let key = cx.stage("sk-compat");
    cx.add(
        "vllm",
        "CompatibleChat",
        "https://models.example.test/v1",
        Some(&key),
    );
    let c = cx.connection("vllm");
    // Same origin, another path: the key stays.
    summary(
        cx.configure(json!({"kind": "Connection", "connectionId": "vllm",
        "expectedRevision": c.revision.get().to_string(), "name": "vLLM",
        "profile": "CompatibleChat", "endpoint": "https://models.example.test/v2"})),
    );
    let c = cx.connection("vllm");
    assert_eq!(c.credential_ref.as_ref(), Some(&key));
    // Another host: the key is dropped (and deleted) unless the same action supplies one.
    summary(
        cx.configure(json!({"kind": "Connection", "connectionId": "vllm",
        "expectedRevision": c.revision.get().to_string(), "name": "vLLM",
        "profile": "CompatibleChat", "endpoint": "https://elsewhere.example.test/v1"})),
    );
    let c = cx.connection("vllm");
    assert_eq!(c.credential_ref, None);
    assert_eq!(cx.secret(&key), None);
    cx.http.on(
        Method::Get,
        "https://elsewhere.example.test/v1/models",
        200,
        json!({"data": []}),
    );
    summary(cx.configure(json!({"kind": "SignIn", "connectionId": "vllm", "action": "Inspect"})));
    let sent = cx.http.requests("https://elsewhere.example.test");
    assert!(sent.iter().all(|r| header(r, "authorization").is_none()));
}

#[test]
fn a_denied_device_code_ends_the_sign_in_with_its_reason() {
    let cx = Cx::new();
    cx.add("codex", "CodexSubscriptionResponses", CODEX_API, None);
    cx.http.on(
        Method::Post,
        &format!("{CODEX_ISSUER}/api/accounts/deviceauth/usercode"),
        200,
        json!({"device_auth_id": "dev-1", "user_code": "CODE", "interval": 1}),
    );
    summary(
        cx.configure(json!({"kind": "SignIn", "connectionId": "codex", "action": "BeginSignIn"})),
    );
    cx.http.on(
        Method::Post,
        &format!("{CODEX_ISSUER}/api/accounts/deviceauth/token"),
        400,
        json!({}),
    );
    cx.advance(1_000);
    cx.svc.tick();
    let c = cx.connection("codex");
    assert!(is(lifecycle(&c), "Disconnected"));
    assert!(c.state_reason.unwrap().0.contains("denied or expired"));
    assert!(c.sign_in.is_none());
    // An unreachable issuer at the start is an honest external failure, not a sign-in.
    cx.http.reset(
        Method::Post,
        &format!("{CODEX_ISSUER}/api/accounts/deviceauth/usercode"),
        0,
        json!({}),
    );
    let f = refused(
        cx.configure(json!({"kind": "SignIn", "connectionId": "codex", "action": "BeginSignIn"})),
    );
    assert_eq!(f.code, DomainErrorCode::ExternalFailure);
}

#[test]
fn compatible_endpoints_need_no_key_and_bound_models_route_only_to_their_endpoint() {
    let cx = Cx::new();
    cx.add(
        "ollama",
        "CompatibleChat",
        "http://localhost:11434/v1",
        None,
    );
    cx.add(
        "lmstudio",
        "CompatibleChat",
        "http://localhost:1234/v1",
        None,
    );
    assert!(is(lifecycle(&cx.connection("ollama")), "Connected"));
    // A model of LM Studio with a declared context window (schema revision 2).
    let model = json!({"id": "qwen-local", "displayName": "Qwen (LM Studio)",
        "endpointProfile": "CompatibleChat", "upstreamModelId": "qwen3.8-27b",
        "enabled": true, "tierMemberships": [], "efforts": [], "imageInput": false,
        "tools": true, "revision": "1", "contextTokens": "131072", "connectionId": "lmstudio"});
    assert!(summary(cx.configure(json!({"kind": "Model", "model": model}))).2);
    let catalog = match result(cx.query(
        &cx.user(),
        "router.catalog",
        json!({"page": {"limit": 100}, "includeDisabled": true}),
        Some(2),
    )) {
        OperationResult::RouterCatalog { value } => value.items.0,
        other => panic!("{other:?}"),
    };
    let m = catalog
        .iter()
        .find(|m| m.id.as_str() == "qwen-local")
        .unwrap();
    assert_eq!(m.connection_id.as_ref().map(Id::as_str), Some("lmstudio"));
    assert_eq!(
        m.context_tokens.as_ref().map(|c| c.0.as_str()),
        Some("131072")
    );
    // Revision 1 readers never see the revision-2 members.
    let v1 = match result(cx.query(
        &cx.user(),
        "router.catalog",
        json!({"page": {"limit": 100}, "includeDisabled": true}),
        None,
    )) {
        OperationResult::RouterCatalog { value } => value.items.0,
        other => panic!("{other:?}"),
    };
    assert!(
        v1.iter()
            .all(|m| m.context_tokens.is_none() && m.connection_id.is_none())
    );
    let a = cx.availability("qwen-local");
    assert!(a.available);
    // Ollama is not where this model lives: LM Studio unreachable makes it unavailable even
    // though another compatible endpoint is up.
    cx.http.on(
        Method::Get,
        "http://localhost:11434/v1/models",
        200,
        json!({"data": [{"id": "llama3"}]}),
    );
    summary(
        cx.configure(json!({"kind": "SignIn", "connectionId": "lmstudio", "action": "Inspect"})),
    );
    let c = cx.connection("lmstudio");
    assert!(is(lifecycle(&c), "Unavailable"));
    assert_eq!(c.healthy, Some(false));
    let a = cx.availability("qwen-local");
    assert!(!a.available);
    assert!(codes(&a).contains(&"ConnectionUnavailable"));
    // Discovery recovers it.
    cx.http.on(
        Method::Get,
        "http://localhost:1234/v1/models",
        200,
        json!({"data": [{"id": "qwen3.8-27b"}]}),
    );
    summary(
        cx.configure(json!({"kind": "SignIn", "connectionId": "lmstudio", "action": "Inspect"})),
    );
    assert!(is(lifecycle(&cx.connection("lmstudio")), "Connected"));
    assert!(cx.availability("qwen-local").available);
    // A binding to a connection of another profile is refused.
    let wrong = json!({"id": "qwen-2", "displayName": "Qwen", "endpointProfile": "OpenRouterChat",
        "upstreamModelId": "q", "enabled": true, "tierMemberships": [], "efforts": [],
        "imageInput": false, "tools": true, "revision": "1", "connectionId": "lmstudio"});
    assert_eq!(
        refused(cx.configure(json!({"kind": "Model", "model": wrong}))).code,
        DomainErrorCode::InvalidArgument
    );
}

#[test]
fn tiers_and_decision_models_keep_their_own_homes() {
    let cx = Cx::new();
    // A catalog edit cannot change tier membership: the Tier action (routing settings) does.
    let opus = cx.read(|r| r.router().route_model(&id("opus"))).unwrap();
    let edit = json!({"id": "opus", "displayName": "Opus", "endpointProfile": "ClaudeSubscriptionMessages",
        "upstreamModelId": "claude-opus-5-5", "enabled": true, "tierMemberships": ["Max"],
        "efforts": ["Low", "Medium", "High", "XHigh", "Max"], "imageInput": true, "tools": true,
        "revision": "1"});
    assert_eq!(
        refused(cx.configure(json!({"kind": "Model", "model": edit,
        "expectedRevision": opus.revision.to_string()})))
        .code,
        DomainErrorCode::InvalidArgument
    );
    let settings = cx.read(|r| {
        r.configuration().current(
            &ConfigScope::Workspace,
            devworks_core::settings::model::NAMESPACE,
        )
    });
    let rev = settings.map_or(1, |s| s.revision);
    assert!(
        summary(cx.configure(json!({"kind": "Tier", "tier": "Max",
        "expectedRevision": rev.to_string(), "memberIds": ["opus", "astra"]})))
        .2
    );
    let members = cx.read(|r| devworks_core::services::router::tier_members(r.configuration()));
    assert_eq!(
        members["Max"].iter().map(Id::as_str).collect::<Vec<_>>(),
        ["opus", "astra"]
    );

    // SystemOne decision models: their own IDs on a SystemOne connection, never tier members.
    cx.add("systemone", "SystemOne", "http://localhost:8000/v1", None);
    let decision = |model_id: &str, connection: &str| {
        json!({"id": model_id, "revision": "1",
        "displayName": "Jev", "connectionId": connection, "upstreamModelId": "vllm-sr/jev",
        "questionTypes": ["choice", "score"], "acceptsImages": true, "acceptsVideos": false,
        "enabled": true, "extensionQuestionSchemas": [],
        "resultSchema": {"schemaId": "systemone/result", "revision": "1", "sha256": "a".repeat(64)}})
    };
    assert!(
        summary(
            cx.configure(json!({"kind": "DecisionModel", "model": decision("jev", "systemone")}))
        )
        .2
    );
    assert_eq!(
        refused(cx.configure(json!({"kind": "DecisionModel",
        "model": decision("opus", "systemone")})))
        .code,
        DomainErrorCode::Conflict
    );
    cx.add(
        "ollama",
        "CompatibleChat",
        "http://localhost:11434/v1",
        None,
    );
    assert_eq!(
        refused(cx.configure(json!({"kind": "DecisionModel",
        "model": decision("jev-2", "ollama")})))
        .code,
        DomainErrorCode::InvalidArgument
    );
    let rev = cx
        .read(|r| {
            r.configuration().current(
                &ConfigScope::Workspace,
                devworks_core::settings::model::NAMESPACE,
            )
        })
        .unwrap()
        .revision;
    assert_eq!(
        refused(cx.configure(json!({"kind": "Tier", "tier": "Low",
        "expectedRevision": rev.to_string(), "memberIds": ["jev"]})))
        .code,
        DomainErrorCode::NotFound
    );
    let stored = cx.read(|r| r.router().decision_model(&id("jev"))).unwrap();
    assert_eq!(stored.question_types, ["choice", "score"]);
}

#[test]
fn settings_secret_references_resolve_from_the_same_store_and_survive_reconciliation() {
    use devworks_core::ports::secrets::{SecretRef, SecretResolver, SecretUnavailable};
    let cx = Cx::new();
    let reference = cx
        .svc
        .stage_setting_secret(Secret::new("search-key-1"))
        .unwrap();
    assert!(reference.as_str().starts_with("dwsecret-"));
    assert_eq!(cx.svc.resolve(&reference).unwrap().expose(), "search-key-1");
    assert!(matches!(
        recorded(save_settings_credential(
            &cx,
            json!({"secretRef":reference.as_str()})
        )),
        DomainDecision::Applied { .. }
    ));
    cx.advance(2 * 60 * 60 * 1000);
    cx.svc.reconcile().unwrap();
    assert_eq!(cx.svc.resolve(&reference).unwrap().expose(), "search-key-1");
    let missing = SecretRef::mint(7);
    assert_eq!(cx.svc.resolve(&missing), Err(SecretUnavailable::NotFound));
    cx.secrets.set_unavailable(Some("locked"));
    assert_eq!(cx.svc.resolve(&reference), Err(SecretUnavailable::Locked));
}

#[test]
fn unpublished_handles_are_reconciled_without_reading_values() {
    let cx = Cx::new();
    let kept = cx.stage("sk-kept");
    cx.add(
        "or",
        "OpenRouterChat",
        "https://openrouter.test/api/v1",
        Some(&kept),
    );
    let orphan = cx.stage("sk-orphan");
    // A fresh staged key survives a reconcile (its command may still come).
    assert_eq!(cx.svc.reconcile().unwrap(), 0);
    cx.advance(31 * 60 * 1000);
    assert_eq!(cx.svc.reconcile().unwrap(), 1);
    assert_eq!(cx.secret(&orphan), None);
    assert!(cx.secret(&kept).is_some());
    // A handle written by a process that crashed before publishing (no staging record).
    let ns = cx.store.info().store_id.0.as_str().to_owned();
    cx.secrets
        .put(
            &SecretKey::new(ns, id("credential-lost")),
            &Secret::new("x"),
        )
        .unwrap();
    let cx = cx.restart();
    assert_eq!(cx.svc.reconcile().unwrap(), 1);
    assert!(cx.secret(&kept).is_some());
}

#[test]
fn an_unavailable_secret_store_keeps_credentials_unavailable_not_lost() {
    let cx = Cx::new();
    let key = cx.stage("sk-x");
    cx.add(
        "or",
        "OpenRouterChat",
        "https://openrouter.test/api/v1",
        Some(&key),
    );
    assert_eq!(cx.svc.secret_store_unavailable(), None);
    cx.secrets.set_unavailable(Some("locked"));
    // A credential read (a routed request, a test, a refresh) records the facility's state,
    // structured, for Settings to offer the session-only fallback.
    assert!(matches!(
        cx.svc.access(&id("or"), None),
        Err(AccessError::Unavailable(_))
    ));
    assert_eq!(cx.svc.secret_store_unavailable().as_deref(), Some("locked"));
    cx.secrets.set_unavailable(None);
    assert!(cx.svc.access(&id("or"), None).is_ok());
    assert_eq!(
        cx.svc.secret_store_unavailable(),
        None,
        "a success clears it"
    );
    // Staging a key records it too.
    cx.secrets.set_unavailable(Some("locked"));
    assert!(
        cx.svc
            .stage_api_key(&actor("user-a"), Secret::new("sk-y"))
            .is_err()
    );
    assert_eq!(cx.svc.secret_store_unavailable().as_deref(), Some("locked"));
    assert!(matches!(
        cx.svc.access(&id("or"), None),
        Err(AccessError::Unavailable(_))
    ));
    // Nothing durable changed: the store being locked is not a revocation.
    assert!(is(lifecycle(&cx.connection("or")), "Connected"));
    cx.secrets.set_unavailable(None);
    assert!(matches!(
        cx.svc.access(&id("or"), None).unwrap().credential,
        AccessCredential::ApiKey(_)
    ));
}

#[test]
fn concurrent_requests_share_one_token_refresh() {
    let cx = Arc::new(Cx::new());
    cx.add("claude", "ClaudeSubscriptionMessages", ANTHROPIC, None);
    let c = cx.connection("claude");
    summary(
        cx.configure(json!({"kind": "SubscriptionRisk", "connectionId": "claude",
        "expectedRevision": c.revision.get().to_string(), "noticeSha256": risk_notice_sha256(),
        "accepted": true})),
    );
    summary(
        cx.configure(json!({"kind": "SignIn", "connectionId": "claude", "action": "BeginSignIn"})),
    );
    let flow = cx.connection("claude").sign_in.unwrap();
    let state = flow
        .authorize_url
        .unwrap()
        .0
        .split("state=")
        .nth(1)
        .unwrap()
        .to_owned();
    cx.http.on(
        Method::Post,
        CLAUDE_TOKEN,
        200,
        json!({"access_token": "at-1",
        "refresh_token": "rt-1", "expires_in": 60}),
    );
    cx.svc
        .submit_authorization_code(
            &actor("user-a"),
            &flow.flow_id,
            Secret::new(format!("c#{state}")),
        )
        .unwrap();
    summary(
        cx.configure(json!({"kind": "SignIn", "connectionId": "claude",
        "action": "CompleteSignIn", "flowId": flow.flow_id.as_str()})),
    );
    // Inside the refresh skew: every caller needs a refresh, one performs it.
    cx.http.on(
        Method::Post,
        CLAUDE_TOKEN,
        200,
        json!({"access_token": "at-2",
        "refresh_token": "rt-2", "expires_in": 3600}),
    );
    let threads: Vec<_> = (0..4)
        .map(|_| {
            let cx = cx.clone();
            std::thread::spawn(move || cx.svc.access(&id("claude"), None).unwrap())
        })
        .collect();
    for t in threads {
        let a = t.join().unwrap();
        assert!(
            matches!(a.credential, AccessCredential::Bearer { token, .. } if token.expose() == "at-2")
        );
    }
    let refreshes = cx
        .http
        .requests(CLAUDE_TOKEN)
        .iter()
        .filter(|r| body_json(r)["grant_type"] == "refresh_token")
        .count();
    assert_eq!(refreshes, 1);
    let _ = T0;
    let _ = cx.now();
}

#[test]
fn migration_15_is_additive_and_corrects_only_unedited_seed_efforts() {
    let m = MIGRATIONS
        .iter()
        .find(|m| m.version == 15)
        .expect("migration 15");
    assert_eq!(
        m.checksum(),
        MIGRATION_0015_SHA256,
        "an applied migration was edited"
    );
    assert_eq!((m.minimum_reader, m.minimum_writer), (8, 14));
    let cx = Cx::new();
    let opus = cx.read(|r| r.router().route_model(&id("opus"))).unwrap();
    assert_eq!(opus.efforts, ["Low", "Medium", "High", "XHigh", "Max"]);
    let sol = cx.read(|r| r.router().route_model(&id("sol"))).unwrap();
    assert_eq!(sol.efforts, ["Low", "Medium", "High", "XHigh"]);
    assert_eq!(opus.connection_id, None);
    let _: &SqliteStore = &cx.store;
}

/// A catalog model of the OpenRouter profile.
fn open_router_model(cx: &Cx, model: &str, upstream: &str) {
    let m = json!({"id": model, "displayName": model, "endpointProfile": "OpenRouterChat",
        "upstreamModelId": upstream, "enabled": true, "tierMemberships": [],
        "efforts": [], "imageInput": false, "tools": true, "revision": "1"});
    assert!(summary(cx.configure(json!({"kind": "Model", "model": m}))).2);
}

#[test]
fn open_router_auto_beta_discovery_retains_configured_identity_and_dynamic_facts() {
    let cx = Cx::new();
    let key = cx.stage("fixture-openrouter-key");
    cx.add("or", "OpenRouterChat", OPENROUTER, Some(&key));
    open_router_model(&cx, "my-beta", "openrouter/auto-beta");
    open_router_model(&cx, "my-colon-model", "openrouter/auto:beta");
    cx.http.on(
        Method::Get,
        OPENROUTER,
        200,
        json!({"data":[
            {"id":"openrouter/auto-beta", "context_length":1234, "supported_parameters":[],
             "architecture":{"input_modalities":["text"], "output_modalities":["text"]}},
            {"id":"openrouter/auto:beta", "context_length":4096, "supported_parameters":[],
             "architecture":{"input_modalities":["text"], "output_modalities":["text"]}}
        ]}),
    );
    summary(cx.configure(json!({"kind":"SignIn", "connectionId":"or", "action":"Inspect"})));
    let beta = cx.read(|r| r.router().route_model(&id("my-beta"))).unwrap();
    assert_eq!(beta.upstream_model_id, "openrouter/auto-beta");
    assert_eq!(beta.context_tokens, None);
    assert!(
        beta.tools,
        "dynamic route cannot acquire fixed inventory facts"
    );
    let custom = cx
        .read(|r| r.router().route_model(&id("my-colon-model")))
        .unwrap();
    assert_eq!(custom.upstream_model_id, "openrouter/auto:beta");
    assert_eq!(custom.context_tokens, Some(4096));
    assert!(!custom.tools, "a custom prefix uses its own reported facts");

    cx.http.on(Method::Get, OPENROUTER, 200, json!({"data":[]}));
    summary(cx.configure(json!({"kind":"SignIn", "connectionId":"or", "action":"Inspect"})));
    assert!(
        cx.availability("my-beta").available,
        "auto is not an inventory member"
    );
    assert!(!cx.availability("my-colon-model").available);
}
fn edit_connection(
    cx: &Cx,
    connection: &str,
    profile: &str,
    endpoint: &str,
    extra: Value,
) -> DomainCommandReply {
    let c = cx.connection(connection);
    let mut action = json!({"kind": "Connection", "connectionId": connection,
        "expectedRevision": c.revision.get().to_string(), "name": c.name.0,
        "profile": profile, "endpoint": endpoint});
    for (k, v) in extra.as_object().unwrap() {
        action[k] = v.clone();
    }
    cx.configure(action)
}

#[test]
fn open_router_constraints_filter_discovery_and_routing_and_travel_with_each_request() {
    let cx = Cx::new();
    let key = cx.stage("sk-or");
    cx.add("or", "OpenRouterChat", OPENROUTER, Some(&key));
    let c = cx.connection("or");
    assert_eq!(c.enabled, Some(true));
    assert!(c.open_router.is_none());
    open_router_model(&cx, "or-opus", "anthropic/claude-opus-5-5");
    open_router_model(&cx, "or-haiku", "anthropic/claude-haiku-5-5");
    open_router_model(&cx, "or-llama", "meta/llama-5");
    assert!(cx.availability("or-haiku").available);

    let constraints = json!({
        "allowedModels": ["anthropic/*", "openrouter/*"],
        "excludedModels": ["anthropic/claude-haiku*"],
        "costTier": "low",
        "provider": {"order": ["anthropic", "google-vertex"], "allowFallbacks": false,
            "requireParameters": true, "dataCollection": "deny", "zdr": true,
            "enforceDistillableText": false, "only": ["anthropic"], "ignore": ["deepinfra"],
            "quantizations": ["fp8", "bf16"], "sort": {"by": "price", "partition": "model"},
            "preferredMinThroughput": {"p90": 50.0}, "preferredMaxLatency": {"p50": 1.5},
            "maxPrice": {"prompt": "1.5", "completion": "10"}}});
    assert!(
        summary(edit_connection(
            &cx,
            "or",
            "OpenRouterChat",
            OPENROUTER,
            json!({"openRouter": constraints})
        ))
        .2
    );
    let c = cx.connection("or");
    let stored = c
        .open_router
        .as_ref()
        .expect("revision 2 reports the constraints");
    assert_eq!(serde_json::to_value(stored).unwrap(), constraints);
    // An equal resend changes nothing.
    assert!(
        !summary(edit_connection(
            &cx,
            "or",
            "OpenRouterChat",
            OPENROUTER,
            json!({"openRouter": constraints})
        ))
        .2
    );

    // Routing: an excluded or not-allowed model is ineligible, and says why.
    assert!(cx.availability("or-opus").available);
    for blocked in ["or-haiku", "or-llama"] {
        let a = cx.availability(blocked);
        assert!(!a.available);
        assert!(codes(&a).contains(&"NotAllowed"), "{blocked}: {a:?}");
    }

    // Discovery: excluded models are not listed as offered.
    cx.http.on(
        Method::Get,
        &format!("{OPENROUTER}/models"),
        200,
        json!({"data": [
        {"id": "anthropic/claude-opus-5-5"}, {"id": "anthropic/claude-haiku-5-5"},
        {"id": "meta/llama-5"}, {"id": "openrouter/auto"}]}),
    );
    summary(cx.configure(json!({"kind": "SignIn", "connectionId": "or", "action": "Inspect"})));
    let c = cx.connection("or");
    let ids: Vec<&str> = c
        .discovered_model_ids
        .as_ref()
        .unwrap()
        .0
        .iter()
        .map(|t| t.0.as_str())
        .collect();
    assert_eq!(ids, ["anthropic/claude-opus-5-5", "openrouter/auto"]);

    // The transport receives them with every request's credential (one read), as OpenRouter's
    // own wire members.
    let a = cx.svc.access(&id("or"), None).unwrap();
    let o = a
        .open_router
        .expect("the constraints travel with the credential");
    assert_eq!(
        Value::Object(open_router_request_fields(&o, "anthropic/claude-opus-5-5")),
        json!({
        "provider": {"order": ["anthropic", "google-vertex"], "allow_fallbacks": false,
            "require_parameters": true, "data_collection": "deny", "zdr": true,
            "enforce_distillable_text": false, "only": ["anthropic"], "ignore": ["deepinfra"],
            "quantizations": ["fp8", "bf16"], "sort": {"by": "price", "partition": "model"},
            "preferred_min_throughput": {"p90": 50.0}, "preferred_max_latency": {"p50": 1.5},
            "max_price": {"prompt": 1.5, "completion": 10.0}}})
    );
    let auto = open_router_request_fields(&o, "openrouter/auto");
    assert_eq!(
        auto["plugins"],
        json!([{"id": "auto-router", "cost_tier": "low",
        "allowed_models": ["anthropic/*", "openrouter/*"],
        "excluded_models": ["anthropic/claude-haiku*"]}])
    );

    // Only an OpenRouter connection takes them; patterns are checked.
    let anthropic = cx.stage("sk-ant");
    cx.add(
        "anthropic",
        "AnthropicMessages",
        ANTHROPIC,
        Some(&anthropic),
    );
    let f = refused(edit_connection(
        &cx,
        "anthropic",
        "AnthropicMessages",
        ANTHROPIC,
        json!({"openRouter": {"allowedModels": [], "excludedModels": []}}),
    ));
    assert_eq!(f.code, DomainErrorCode::InvalidArgument);
    let f = refused(edit_connection(
        &cx,
        "or",
        "OpenRouterChat",
        OPENROUTER,
        json!({"openRouter": {"allowedModels": ["anthropic /x"], "excludedModels": []}}),
    ));
    assert_eq!(f.code, DomainErrorCode::InvalidArgument);

    // An empty set clears them. The filtered list is dropped with them (it was made under the
    // old constraints), so the excluded model is eligible again until the next discovery.
    assert!(
        summary(edit_connection(
            &cx,
            "or",
            "OpenRouterChat",
            OPENROUTER,
            json!({"openRouter": {"allowedModels": [], "excludedModels": []}})
        ))
        .2
    );
    let c = cx.connection("or");
    assert!(c.open_router.is_none());
    assert!(c.discovered_model_ids.is_none());
    let a = cx.availability("or-haiku");
    assert!(a.available, "{a:?}");
}

#[test]
fn a_turned_off_connection_keeps_its_credential_and_is_never_routed_through() {
    let cx = Cx::new();
    let key = cx.stage("sk-ant-off");
    cx.add("anthropic", "AnthropicMessages", ANTHROPIC, Some(&key));
    let model = json!({"id": "opus-api", "displayName": "Opus (API)",
        "endpointProfile": "AnthropicMessages", "upstreamModelId": "claude-opus-5-5",
        "enabled": true, "tierMemberships": [], "efforts": ["Low", "High"],
        "imageInput": true, "tools": true, "revision": "1"});
    assert!(summary(cx.configure(json!({"kind": "Model", "model": model}))).2);
    assert!(cx.availability("opus-api").available);

    assert!(
        summary(edit_connection(
            &cx,
            "anthropic",
            "AnthropicMessages",
            ANTHROPIC,
            json!({"enabled": false})
        ))
        .2
    );
    let c = cx.connection("anthropic");
    assert_eq!(c.enabled, Some(false));
    assert!(is(lifecycle(&c), "Disabled"));
    assert_eq!(
        c.state_reason.as_ref().map(|r| r.0.as_str()),
        Some("the connection is turned off")
    );
    // The credential is kept.
    assert_eq!(c.credential_ref.as_ref(), Some(&key));
    assert!(cx.secret(&key).is_some());
    // Never routed through, and the router says so.
    let a = cx.availability("opus-api");
    assert!(!a.available);
    assert!(codes(&a).contains(&"ConnectionDisabled"), "{a:?}");
    assert_eq!(
        cx.svc.access(&id("anthropic"), None).err(),
        Some(AccessError::Disabled)
    );
    // An edit that does not name it keeps it off.
    summary(edit_connection(
        &cx,
        "anthropic",
        "AnthropicMessages",
        ANTHROPIC,
        json!({"name": "Anthropic API"}),
    ));
    assert_eq!(cx.connection("anthropic").enabled, Some(false));
    // Turned on again: routable with the same credential.
    assert!(
        summary(edit_connection(
            &cx,
            "anthropic",
            "AnthropicMessages",
            ANTHROPIC,
            json!({"enabled": true})
        ))
        .2
    );
    let c = cx.connection("anthropic");
    assert_eq!(c.enabled, Some(true));
    assert_eq!(c.credential_ref.as_ref(), Some(&key));
    assert!(cx.availability("opus-api").available);
    assert!(cx.svc.access(&id("anthropic"), None).is_ok());
}

#[test]
fn a_staged_subscription_token_is_never_published_as_an_api_key() {
    let cx = Cx::new();
    // Exactly the handle a sign-in exchange stages for its tokens.
    let handle = cx
        .svc
        .stage_tokens_for_test(
            &actor("user-a"),
            Tokens {
                access: Secret::new("at-internal"),
                refresh: Secret::new("rt-internal"),
                expires_at_ms: cx.now() + 3_600_000,
                account: None,
            },
        )
        .unwrap();
    // Staged by the same principal, offered to an API-key profile: still not a key.
    let f = refused(
        cx.configure(json!({"kind": "Connection", "connectionId": "or",
        "name": "OpenRouter", "profile": "OpenRouterChat", "endpoint": OPENROUTER,
        "credentialRef": handle.as_str()})),
    );
    assert_eq!(f.code, DomainErrorCode::NotFound);
    assert!(cx.read(|r| r.router().connection(&id("or"))).is_none());
}

#[test]
fn a_periodic_check_sends_each_credential_only_to_the_endpoint_read_with_it() {
    let cx = Cx::new();
    let a_key = cx.stage("sk-a");
    let b_old = cx.stage("sk-b-old");
    cx.add(
        "a-or",
        "OpenRouterChat",
        "https://a.openrouter.test/api/v1",
        Some(&a_key),
    );
    cx.add(
        "b-or",
        "OpenRouterChat",
        "https://b.openrouter.test/api/v1",
        Some(&b_old),
    );
    for host in ["a", "b", "c"] {
        cx.http.on(
            Method::Get,
            &format!("https://{host}.openrouter.test/api/v1/models"),
            200,
            json!({"data": [{"id": format!("x/{host}")}]}),
        );
    }
    cx.advance(DISCOVERY_INTERVAL_MS + 1);
    let b_new = cx.stage("sk-b-new");
    let a_new = cx.stage("sk-a-new");
    // The tick reads both rows, then checks them one by one. While a-or's request is in flight
    // a-or gets a new key and b-or moves to another origin with a new key (concurrent
    // configures).
    let store = cx.store.clone();
    let moved = b_new.clone();
    cx.http.during("https://a.openrouter.test", move || {
        run_write(&*store, WriteOptions::fixture(), move |tx| {
            let mut a = tx.router().connection(&id("a-or"))?.unwrap();
            let expected = a.revision;
            a.credential_ref = Some(a_new);
            a.credential_revision += 1;
            tx.router().put_connection(&a, Some(expected))?;
            let mut c = tx.router().connection(&id("b-or"))?.unwrap();
            let expected = c.revision;
            c.endpoint = "https://c.openrouter.test/api/v1".into();
            c.credential_ref = Some(moved);
            c.credential_revision += 1;
            tx.router().put_connection(&c, Some(expected))?;
            Ok(())
        })
        .unwrap();
    });
    cx.svc.tick();
    // b-or's check was built from one read: the new key went to the new origin only.
    assert!(
        cx.http.requests("https://b.openrouter.test").is_empty(),
        "nothing is sent to the endpoint the stale row named"
    );
    let sent = cx.http.requests("https://c.openrouter.test");
    assert_eq!(sent.len(), 1);
    assert_eq!(header(&sent[0], "authorization"), Some("Bearer sk-b-new"));
    // And the result is recorded against the credential it was made with.
    let c = cx.connection("b-or");
    assert_eq!(c.credential_revision.as_ref().map(Counter::get), Some(2));
    assert_eq!(c.healthy, Some(true));
    let ids: Vec<&str> = c
        .discovered_model_ids
        .as_ref()
        .unwrap()
        .0
        .iter()
        .map(|t| t.0.as_str())
        .collect();
    assert_eq!(ids, ["x/c"]);
    // a-or's answer was for the key it replaced: not recorded for the new one.
    let a = cx.connection("a-or");
    assert_eq!(a.credential_revision.as_ref().map(Counter::get), Some(2));
    assert!(a.healthy.is_none() && a.checked_at_ms.is_none(), "{a:?}");
}

#[test]
fn a_refresh_records_the_models_listed_with_the_refreshed_token() {
    let cx = Cx::new();
    cx.add("codex", "CodexSubscriptionResponses", CODEX_API, None);
    cx.http.on(
        Method::Post,
        &format!("{CODEX_ISSUER}/api/accounts/deviceauth/usercode"),
        200,
        json!({"device_auth_id": "dev-1", "user_code": "ABCD-EFGH", "interval": "5"}),
    );
    summary(
        cx.configure(json!({"kind": "SignIn", "connectionId": "codex", "action": "BeginSignIn"})),
    );
    let poll = format!("{CODEX_ISSUER}/api/accounts/deviceauth/token");
    cx.http.on(
        Method::Post,
        &poll,
        200,
        json!({"authorization_code": "auth-1", "code_verifier": "ver-1"}),
    );
    let id_token = jwt(json!({"https://api.openai.com/auth": {"chatgpt_account_id": "acct-9"}}));
    let token = format!("{CODEX_ISSUER}/oauth/token");
    cx.http.on(
        Method::Post,
        &token,
        200,
        json!({"access_token": "codex-at",
        "refresh_token": "codex-rt", "id_token": id_token, "expires_in": 3600}),
    );
    cx.http.on(
        Method::Get,
        &format!("{CODEX_API}/models"),
        200,
        json!({"models": [{"slug": "gpt-6-luna"}]}),
    );
    cx.advance(5_000);
    cx.svc.tick();
    let c = cx.connection("codex");
    assert!(is(lifecycle(&c), "Connected"), "{c:?}");
    assert_eq!(c.credential_revision.as_ref().map(Counter::get), Some(1));
    assert_eq!(c.discovered_model_ids.as_ref().map(|i| i.0.len()), Some(1));

    // Refresh: a forced token refresh (a new credential revision), then the list with it.
    cx.http.on(
        Method::Post,
        &token,
        200,
        json!({"access_token": "codex-at-2",
        "refresh_token": "codex-rt-2", "id_token": id_token, "expires_in": 3600}),
    );
    cx.http.reset(
        Method::Get,
        &format!("{CODEX_API}/models"),
        200,
        json!({"models": [{"slug": "gpt-6-luna"}, {"slug": "gpt-6.1-sol"}]}),
    );
    assert!(
        summary(
            cx.configure(json!({"kind": "SignIn", "connectionId": "codex",
        "action": "Refresh"}))
        )
        .2
    );
    let lists = cx.http.requests(&format!("{CODEX_API}/models"));
    assert_eq!(
        header(lists.last().unwrap(), "authorization"),
        Some("Bearer codex-at-2")
    );
    let c = cx.connection("codex");
    assert_eq!(c.credential_revision.as_ref().map(Counter::get), Some(2));
    assert_eq!(
        c.discovered_model_ids.as_ref().map(|i| i.0.len()),
        Some(2),
        "the list made with the refreshed token is recorded for it"
    );
}

#[test]
fn a_replaced_key_forgets_the_model_list_made_with_the_old_one() {
    let cx = Cx::new();
    let first = cx.stage("sk-ant-first");
    cx.add("anthropic", "AnthropicMessages", ANTHROPIC, Some(&first));
    for (m, up) in [
        ("opus-api", "claude-opus-5-5"),
        ("haiku-api", "claude-haiku-5-5"),
    ] {
        let model = json!({"id": m, "displayName": m, "endpointProfile": "AnthropicMessages",
            "upstreamModelId": up, "enabled": true, "tierMemberships": [], "efforts": [],
            "imageInput": false, "tools": true, "revision": "1"});
        assert!(summary(cx.configure(json!({"kind": "Model", "model": model}))).2);
    }
    // The first key's account lists only Opus.
    cx.http.on(
        Method::Get,
        &format!("{ANTHROPIC}/v1/models"),
        200,
        json!({"data": [{"id": "claude-opus-5-5"}], "has_more": false}),
    );
    summary(
        cx.configure(json!({"kind": "SignIn", "connectionId": "anthropic", "action": "Inspect"})),
    );
    assert!(codes(&cx.availability("haiku-api")).contains(&"NotDiscovered"));

    // Another key (perhaps another account): nothing learned with the first one is kept.
    let second = cx.stage("sk-ant-second");
    assert!(
        summary(edit_connection(
            &cx,
            "anthropic",
            "AnthropicMessages",
            ANTHROPIC,
            json!({"credentialRef": second.as_str()})
        ))
        .2
    );
    let c = cx.connection("anthropic");
    assert_eq!(c.credential_revision.as_ref().map(Counter::get), Some(2));
    assert!(c.discovered_model_count.is_none() && c.discovered_at_ms.is_none());
    assert!(c.healthy.is_none() && c.checked_at_ms.is_none());
    let a = cx.availability("haiku-api");
    assert!(a.available, "{a:?}");

    // Removing the key forgets the list made with it too.
    summary(
        cx.configure(json!({"kind": "SignIn", "connectionId": "anthropic", "action": "Inspect"})),
    );
    assert!(cx.connection("anthropic").discovered_model_count.is_some());
    summary(
        cx.configure(
            json!({"kind": "SignIn", "connectionId": "anthropic", "action": "Disconnect"}),
        ),
    );
    let c = cx.connection("anthropic");
    assert!(c.discovered_model_count.is_none() && c.discovered_at_ms.is_none());
}

#[test]
fn a_keyless_endpoint_that_refuses_authorization_is_not_routed_through() {
    let cx = Cx::new();
    let endpoint = "https://models.example.test/v1";
    cx.add("vllm", "CompatibleChat", endpoint, None);
    let model = json!({"id": "qwen-remote", "displayName": "Qwen", "endpointProfile":
        "CompatibleChat", "upstreamModelId": "qwen3.8-27b", "enabled": true,
        "tierMemberships": [], "efforts": [], "imageInput": false, "tools": true,
        "revision": "1", "connectionId": "vllm"});
    assert!(summary(cx.configure(json!({"kind": "Model", "model": model}))).2);
    assert!(cx.availability("qwen-remote").available);

    // The endpoint starts demanding a key: unusable for routing, and it says why.
    cx.http
        .on(Method::Get, &format!("{endpoint}/models"), 401, json!({}));
    summary(cx.configure(json!({"kind": "SignIn", "connectionId": "vllm", "action": "Inspect"})));
    let c = cx.connection("vllm");
    assert!(is(lifecycle(&c), "ReauthenticationRequired"), "{c:?}");
    assert_eq!(c.healthy, Some(false));
    assert!(
        c.state_reason
            .as_ref()
            .is_some_and(|r| r.0.contains("add its API key"))
    );
    assert!(!cx.availability("qwen-remote").available);
    assert!(matches!(
        cx.svc.access(&id("vllm"), None),
        Err(AccessError::ReauthenticationRequired(_))
    ));

    // It accepts requests again: a test brings it back.
    cx.http.reset(
        Method::Get,
        &format!("{endpoint}/models"),
        200,
        json!({"data": [{"id": "qwen3.8-27b"}]}),
    );
    summary(cx.configure(json!({"kind": "SignIn", "connectionId": "vllm", "action": "Inspect"})));
    assert!(is(lifecycle(&cx.connection("vllm")), "Connected"));
    assert!(cx.availability("qwen-remote").available);
    assert!(cx.svc.access(&id("vllm"), None).is_ok());
}

#[test]
fn a_credential_replaced_while_it_is_read_is_read_again_not_reported_lost() {
    let cx = Cx::new();
    let first = cx.stage("sk-first");
    cx.add("or", "OpenRouterChat", OPENROUTER, Some(&first));
    let second = cx.stage("sk-second");
    let ns = cx.store.info().store_id.0.as_str().to_owned();
    // While the first key is read, a replacement publishes the second and retires the first.
    let (store, secrets, ns2) = (cx.store.clone(), cx.secrets.clone(), ns.clone());
    let (old, new) = (first.clone(), second.clone());
    cx.hooked.during_get(&first, move || {
        run_write(&*store, WriteOptions::fixture(), move |tx| {
            let mut c = tx.router().connection(&id("or"))?.unwrap();
            let expected = c.revision;
            c.credential_ref = Some(new);
            c.credential_revision += 1;
            tx.router().put_connection(&c, Some(expected))?;
            Ok(())
        })
        .unwrap();
        secrets.delete(&SecretKey::new(ns2, old)).unwrap();
    });
    let a = cx
        .svc
        .access(&id("or"), None)
        .expect("the replacement is used");
    assert!(matches!(&a.credential, AccessCredential::ApiKey(k) if k.expose() == "sk-second"));
    assert_eq!(a.credential_revision, 2);
    assert!(is(lifecycle(&cx.connection("or")), "Connected"));
    // A missing credential that is still the connection's own is reported as lost.
    cx.secrets.delete(&SecretKey::new(ns, second)).unwrap();
    assert!(matches!(
        cx.svc.access(&id("or"), None),
        Err(AccessError::ReauthenticationRequired(_))
    ));
    assert!(is(
        lifecycle(&cx.connection("or")),
        "ReauthenticationRequired"
    ));
}

/// Begins and completes a Claude subscription sign-in whose token expires in `expires_in` s.
fn claude_sign_in(cx: &Cx, access: &str, expires_in: i64) {
    summary(
        cx.configure(json!({"kind": "SignIn", "connectionId": "claude", "action": "BeginSignIn"})),
    );
    let flow = cx.connection("claude").sign_in.unwrap();
    let state = flow
        .authorize_url
        .unwrap()
        .0
        .split("state=")
        .nth(1)
        .unwrap()
        .to_owned();
    cx.http.reset(
        Method::Post,
        CLAUDE_TOKEN,
        200,
        json!({"access_token": access,
        "refresh_token": format!("rt-{access}"), "expires_in": expires_in}),
    );
    cx.svc
        .submit_authorization_code(
            &actor("user-a"),
            &flow.flow_id,
            Secret::new(format!("c#{state}")),
        )
        .unwrap();
    summary(
        cx.configure(json!({"kind": "SignIn", "connectionId": "claude",
        "action": "CompleteSignIn", "flowId": flow.flow_id.as_str()})),
    );
}

#[test]
fn unknown_refresh_outcomes_are_counted_per_credential() {
    let cx = Cx::new();
    cx.add("claude", "ClaudeSubscriptionMessages", ANTHROPIC, None);
    let c = cx.connection("claude");
    summary(
        cx.configure(json!({"kind": "SubscriptionRisk", "connectionId": "claude",
        "expectedRevision": c.revision.get().to_string(), "noticeSha256": risk_notice_sha256(),
        "accepted": true})),
    );
    // Inside the refresh skew, so every use refreshes; the refresh's outcome is unknown.
    claude_sign_in(&cx, "at-1", 60);
    cx.http.reset(Method::Post, CLAUDE_TOKEN, 0, json!({}));
    assert!(matches!(
        cx.svc.access(&id("claude"), None),
        Err(AccessError::Unavailable(_))
    ));
    // A new sign-in is another credential: its first unknown outcome is its first.
    claude_sign_in(&cx, "at-2", 60);
    cx.http.reset(Method::Post, CLAUDE_TOKEN, 0, json!({}));
    assert!(matches!(
        cx.svc.access(&id("claude"), None),
        Err(AccessError::Unavailable(_))
    ));
    assert!(is(lifecycle(&cx.connection("claude")), "Connected"));
    // Its second requires a new sign-in.
    assert!(matches!(
        cx.svc.access(&id("claude"), None),
        Err(AccessError::ReauthenticationRequired(_))
    ));
    // A test does not retry a refused subscription token (only a new sign-in recovers it).
    let sent = cx.http.requests(CLAUDE_TOKEN).len() + cx.http.requests(ANTHROPIC).len();
    summary(cx.configure(json!({"kind": "SignIn", "connectionId": "claude", "action": "Inspect"})));
    assert_eq!(
        cx.http.requests(CLAUDE_TOKEN).len() + cx.http.requests(ANTHROPIC).len(),
        sent
    );
    assert!(is(
        lifecycle(&cx.connection("claude")),
        "ReauthenticationRequired"
    ));
}

#[test]
fn a_refresh_overtaken_by_a_new_sign_in_uses_the_new_credential() {
    let cx = Cx::new();
    cx.add("claude", "ClaudeSubscriptionMessages", ANTHROPIC, None);
    let c = cx.connection("claude");
    summary(
        cx.configure(json!({"kind": "SubscriptionRisk", "connectionId": "claude",
        "expectedRevision": c.revision.get().to_string(), "noticeSha256": risk_notice_sha256(),
        "accepted": true})),
    );
    claude_sign_in(&cx, "at-old", 60);
    // A sign-in completes while the old token's refresh is in flight.
    let fresh = cx
        .svc
        .stage_tokens_for_test(
            &actor("user-a"),
            Tokens {
                access: Secret::new("at-new"),
                refresh: Secret::new("rt-new"),
                expires_at_ms: cx.now() + 3_600_000,
                account: None,
            },
        )
        .unwrap();
    let store = cx.store.clone();
    cx.http.reset(
        Method::Post,
        CLAUDE_TOKEN,
        200,
        json!({"access_token": "at-rotated",
        "refresh_token": "rt-rotated", "expires_in": 3600}),
    );
    cx.http.during(CLAUDE_TOKEN, move || {
        run_write(&*store, WriteOptions::fixture(), move |tx| {
            let mut c = tx.router().connection(&id("claude"))?.unwrap();
            let expected = c.revision;
            c.credential_ref = Some(fresh);
            c.credential_revision += 1;
            tx.router().put_connection(&c, Some(expected))?;
            Ok(())
        })
        .unwrap();
    });
    let a = cx
        .svc
        .access(&id("claude"), None)
        .expect("the new sign-in's token is used");
    assert!(
        matches!(&a.credential, AccessCredential::Bearer { token, .. } if token.expose() == "at-new")
    );
}

#[test]
fn signing_out_during_a_claude_code_exchange_leaves_the_connection_signed_out() {
    let cx = Arc::new(Cx::new());
    cx.add("claude", "ClaudeSubscriptionMessages", ANTHROPIC, None);
    let c = cx.connection("claude");
    summary(
        cx.configure(json!({"kind": "SubscriptionRisk", "connectionId": "claude",
        "expectedRevision": c.revision.get().to_string(), "noticeSha256": risk_notice_sha256(),
        "accepted": true})),
    );
    summary(
        cx.configure(json!({"kind": "SignIn", "connectionId": "claude", "action": "BeginSignIn"})),
    );
    let flow = cx.connection("claude").sign_in.unwrap();
    let state = flow
        .authorize_url
        .unwrap()
        .0
        .split("state=")
        .nth(1)
        .unwrap()
        .to_owned();
    cx.svc
        .submit_authorization_code(
            &actor("user-a"),
            &flow.flow_id,
            Secret::new(format!("c#{state}")),
        )
        .unwrap();
    cx.http.on(
        Method::Post,
        CLAUDE_TOKEN,
        200,
        json!({"access_token": "at-late",
        "refresh_token": "rt-late", "expires_in": 3600}),
    );
    // The user signs out (no credential stored yet) while the pasted code is exchanged.
    let inner = cx.clone();
    cx.http.during(CLAUDE_TOKEN, move || {
        let (_, _, changed) = summary(inner.configure(json!({"kind": "SignIn",
            "connectionId": "claude", "action": "Disconnect"})));
        assert!(changed, "cancelling a pending sign-in is recorded");
    });
    let f = refused(
        cx.configure(json!({"kind": "SignIn", "connectionId": "claude",
        "action": "CompleteSignIn", "flowId": flow.flow_id.as_str()})),
    );
    assert_eq!(f.code, DomainErrorCode::SourceChanged);
    let c = cx.connection("claude");
    assert_eq!(c.credential_ref, None, "{c:?}");
    assert_eq!(c.credential_revision.as_ref().map(Counter::get), Some(1));
    assert!(c.sign_in.is_none());
    assert_eq!(cx.secrets.len(), 0, "the exchanged tokens are discarded");
}

/// Starts a Codex device sign-in on `codex` whose approval arrives at the next poll.
fn codex_device_approved(cx: &Cx) {
    cx.http.on(
        Method::Post,
        &format!("{CODEX_ISSUER}/api/accounts/deviceauth/usercode"),
        200,
        json!({"device_auth_id": "dev-1", "user_code": "ABCD-EFGH", "interval": "5"}),
    );
    summary(
        cx.configure(json!({"kind": "SignIn", "connectionId": "codex", "action": "BeginSignIn"})),
    );
    cx.http.on(
        Method::Post,
        &format!("{CODEX_ISSUER}/api/accounts/deviceauth/token"),
        200,
        json!({"authorization_code": "auth-1", "code_verifier": "ver-1"}),
    );
    let id_token = jwt(json!({"https://api.openai.com/auth": {"chatgpt_account_id": "acct-9"}}));
    cx.http.on(
        Method::Post,
        &format!("{CODEX_ISSUER}/oauth/token"),
        200,
        json!({
        "access_token": "codex-at", "refresh_token": "codex-rt", "id_token": id_token,
        "expires_in": 3600}),
    );
    cx.http.on(
        Method::Get,
        &format!("{CODEX_API}/models"),
        200,
        json!({"models": []}),
    );
}

#[test]
fn cancelling_a_first_device_sign_in_refuses_its_publication_durably() {
    // Signed out while the approved code is exchanged.
    let cx = Arc::new(Cx::new());
    cx.add("codex", "CodexSubscriptionResponses", CODEX_API, None);
    codex_device_approved(&cx);
    let inner = cx.clone();
    cx.http
        .during(&format!("{CODEX_ISSUER}/oauth/token"), move || {
            assert!(
                summary(
                    inner.configure(json!({"kind": "SignIn", "connectionId": "codex",
            "action": "Disconnect"}))
                )
                .2
            );
        });
    cx.advance(5_000);
    cx.svc.tick();
    let c = cx.connection("codex");
    assert_eq!(c.credential_ref, None, "{c:?}");
    assert_eq!(c.credential_revision.as_ref().map(Counter::get), Some(1));
    assert_eq!(cx.secrets.len(), 0);

    // The endpoint changed and changed back while the code was exchanged.
    let cx = Arc::new(Cx::new());
    cx.add("codex", "CodexSubscriptionResponses", CODEX_API, None);
    codex_device_approved(&cx);
    let inner = cx.clone();
    cx.http
        .during(&format!("{CODEX_ISSUER}/oauth/token"), move || {
            for endpoint in ["https://chatgpt.test/backend-api/other", CODEX_API] {
                assert!(
                    summary(edit_connection(
                        &inner,
                        "codex",
                        "CodexSubscriptionResponses",
                        endpoint,
                        json!({})
                    ))
                    .2
                );
            }
        });
    cx.advance(5_000);
    cx.svc.tick();
    let c = cx.connection("codex");
    assert_eq!(c.credential_ref, None, "{c:?}");
    // Each change advanced it: the cancelled exchange was still finishing.
    assert_eq!(c.credential_revision.as_ref().map(Counter::get), Some(2));

    // Removed and created again under the same ID while the code was exchanged.
    let cx = Arc::new(Cx::new());
    cx.add("codex", "CodexSubscriptionResponses", CODEX_API, None);
    codex_device_approved(&cx);
    let inner = cx.clone();
    cx.http
        .during(&format!("{CODEX_ISSUER}/oauth/token"), move || {
            let c = inner.connection("codex");
            assert!(
                summary(inner.configure(json!({"kind": "RemoveConnection",
            "connectionId": "codex", "expectedRevision": c.revision.get().to_string()})))
                .2
            );
            inner.add("codex", "CodexSubscriptionResponses", CODEX_API, None);
        });
    cx.advance(5_000);
    cx.svc.tick();
    let c = cx.connection("codex");
    assert_eq!(c.credential_ref, None, "{c:?}");
    assert_eq!(c.credential_revision.as_ref().map(Counter::get), Some(1));
}

#[test]
fn a_refused_key_that_becomes_valid_again_recovers_through_an_explicit_test() {
    let cx = Cx::new();
    let key = cx.stage("sk-ant-flaky");
    cx.add("anthropic", "AnthropicMessages", ANTHROPIC, Some(&key));
    let model = json!({"id": "opus-api", "displayName": "Opus (API)",
        "endpointProfile": "AnthropicMessages", "upstreamModelId": "claude-opus-5-5",
        "enabled": true, "tierMemberships": [], "efforts": [], "imageInput": false,
        "tools": true, "revision": "1"});
    assert!(summary(cx.configure(json!({"kind": "Model", "model": model}))).2);
    let list = format!("{ANTHROPIC}/v1/models");
    for (action, n) in [("Inspect", 1), ("Refresh", 3)] {
        // The provider refuses the key: unusable for routing, and never retried by itself.
        cx.http.reset(Method::Get, &list, 401, json!({}));
        summary(cx.configure(
            json!({"kind": "SignIn", "connectionId": "anthropic", "action": "Inspect"}),
        ));
        assert!(is(
            lifecycle(&cx.connection("anthropic")),
            "ReauthenticationRequired"
        ));
        assert!(!cx.availability("opus-api").available);
        assert!(matches!(
            cx.svc.access(&id("anthropic"), None),
            Err(AccessError::ReauthenticationRequired(_))
        ));
        cx.advance(DISCOVERY_INTERVAL_MS + 1);
        cx.svc.tick();
        assert_eq!(
            cx.http.requests(&list).len(),
            n,
            "routing and the timer never retry it"
        );
        // The same key is accepted again: the user's own test (or refresh) recovers it.
        cx.http.reset(
            Method::Get,
            &list,
            200,
            json!({"data": [{"id": "claude-opus-5-5"}], "has_more": false}),
        );
        assert!(
            summary(
                cx.configure(json!({"kind": "SignIn", "connectionId": "anthropic",
            "action": action}))
            )
            .2
        );
        let c = cx.connection("anthropic");
        assert!(is(lifecycle(&c), "Connected"), "{action}: {c:?}");
        assert_eq!(c.healthy, Some(true));
        assert_eq!(c.credential_ref.as_ref(), Some(&key), "the same key");
        assert!(cx.availability("opus-api").available);
        assert!(cx.svc.access(&id("anthropic"), None).is_ok());
    }
}

/// Accepts (or withdraws) the risk notice of `claude` at its current revision.
fn set_risk(cx: &Cx, accepted: bool) {
    let c = cx.connection("claude");
    let (_, _, changed) = summary(cx.configure(json!({"kind": "SubscriptionRisk",
        "connectionId": "claude", "expectedRevision": c.revision.get().to_string(),
        "noticeSha256": risk_notice_sha256(), "accepted": accepted})));
    assert!(changed);
}

/// A Claude subscription signed in with a token inside the refresh skew (every use refreshes),
/// and the rotated tokens its next refresh receives. Returns the signed-in row.
fn claude_due_for_refresh(cx: &Cx) -> StoredConnection {
    cx.add("claude", "ClaudeSubscriptionMessages", ANTHROPIC, None);
    set_risk(cx, true);
    claude_sign_in(cx, "at-old", 60);
    cx.http.reset(
        Method::Post,
        CLAUDE_TOKEN,
        200,
        json!({"access_token": "at-rotated",
        "refresh_token": "rt-rotated", "expires_in": 3600}),
    );
    cx.row("claude")
}

/// The rotation was published (and the replaced handle deleted) although nothing used it.
fn assert_rotation_kept(cx: &Cx, before: &StoredConnection) {
    let after = cx.row("claude");
    assert_eq!(after.credential_revision, before.credential_revision + 1);
    let handle = after.credential_ref.expect("a credential");
    assert_ne!(Some(&handle), before.credential_ref.as_ref());
    let stored = cx.secret(&handle).expect("the rotated tokens are stored");
    assert!(stored.expose().contains("rt-rotated"));
    assert!(cx.secret(before.credential_ref.as_ref().unwrap()).is_none());
}

#[test]
fn withdrawing_the_risk_acceptance_during_a_test_refresh_sends_no_model_list() {
    for action in ["Inspect", "Refresh"] {
        let cx = Arc::new(Cx::new());
        let before = claude_due_for_refresh(&cx);
        let (tokens, lists) = (
            cx.http.requests(CLAUDE_TOKEN).len(),
            cx.http.requests(ANTHROPIC).len(),
        );
        // The user withdraws the acceptance (no sign-in is pending, so the credential revision
        // stays) while the token exchange is in flight.
        let inner = cx.clone();
        cx.http
            .during(CLAUDE_TOKEN, move || set_risk(&inner, false));
        let _ = cx.configure(json!({"kind": "SignIn", "connectionId": "claude",
            "action": action}));
        assert_eq!(cx.http.requests(CLAUDE_TOKEN).len(), tokens + 1, "{action}");
        assert_eq!(
            cx.http.requests(ANTHROPIC).len(),
            lists,
            "{action}: nothing is sent with the refreshed token of a disabled connection"
        );
        assert!(cx.row("claude").risk.is_none());
        assert_rotation_kept(&cx, &before);
        assert_eq!(
            cx.svc.access(&id("claude"), None).err(),
            Some(AccessError::Disabled)
        );
    }
}

#[test]
fn a_connection_turned_off_during_a_routed_refresh_gets_no_credential() {
    let cx = Arc::new(Cx::new());
    let before = claude_due_for_refresh(&cx);
    let tokens = cx.http.requests(CLAUDE_TOKEN).len();
    let inner = cx.clone();
    cx.http.during(CLAUDE_TOKEN, move || {
        assert!(
            summary(edit_connection(
                &inner,
                "claude",
                "ClaudeSubscriptionMessages",
                ANTHROPIC,
                json!({"enabled": false})
            ))
            .2
        );
    });
    assert_eq!(
        cx.svc.access(&id("claude"), None).err(),
        Some(AccessError::Disabled)
    );
    assert_eq!(cx.http.requests(CLAUDE_TOKEN).len(), tokens + 1);
    assert!(!cx.row("claude").enabled);
    assert_rotation_kept(&cx, &before);
}

#[test]
fn risk_withdrawn_while_a_refresh_waits_for_another_sends_no_second_refresh() {
    let cx = Arc::new(Cx::new());
    let before = claude_due_for_refresh(&cx);
    let handle = before.credential_ref.clone().unwrap();
    // The first refresh fails with an availability error (no new sign-in is required).
    cx.http.reset(Method::Post, CLAUDE_TOKEN, 503, json!({}));
    let tokens = cx.http.requests(CLAUDE_TOKEN).len();
    type Waiting = std::thread::JoinHandle<Result<(), AccessError>>;
    let waiting: Arc<Mutex<Option<Waiting>>> = Arc::default();
    let (inner, slot) = (cx.clone(), waiting.clone());
    cx.http.during(CLAUDE_TOKEN, move || {
        // A second request passes the gate and reads the credential while this refresh holds
        // the connection's refresh lock; then the user withdraws the acceptance.
        let (passed, gate) = std::sync::mpsc::channel();
        inner
            .hooked
            .during_get(&handle, move || passed.send(()).unwrap());
        let second = inner.clone();
        let t = std::thread::spawn(move || second.svc.access(&id("claude"), None).map(|_| ()));
        gate.recv().unwrap();
        set_risk(&inner, false);
        *slot.lock().unwrap() = Some(t);
    });
    assert!(matches!(
        cx.svc.access(&id("claude"), None),
        Err(AccessError::Unavailable(_))
    ));
    let second = waiting.lock().unwrap().take().unwrap().join().unwrap();
    assert_eq!(second, Err(AccessError::Disabled));
    assert_eq!(
        cx.http.requests(CLAUDE_TOKEN).len(),
        tokens + 1,
        "the waiting request does not refresh a disabled connection's token"
    );
}

#[test]
fn inventory_refresh_is_hourly_reversible_per_connection_and_keeps_user_choices() {
    assert_eq!(DISCOVERY_INTERVAL_MS, 3_600_000);
    let mut cx = Cx::new();
    for (connection, endpoint) in [("one", "http://one.test/v1"), ("two", "http://two.test/v1")] {
        cx.add(connection, "CompatibleChat", endpoint, None);
        for (suffix, enabled) in [("on", true), ("off", false)] {
            let model = json!({"id": format!("{connection}-{suffix}"), "displayName": suffix,
                "endpointProfile": "CompatibleChat", "upstreamModelId": "custom-model-v1",
                "connectionId": connection, "enabled": enabled, "tierMemberships": [],
                "efforts": ["Low"], "imageInput": true, "tools": true, "revision": "1"});
            summary(cx.configure(json!({"kind": "Model", "model": model})));
        }
        cx.http.on(
            Method::Get,
            &format!("{endpoint}/models"),
            200,
            json!({"data": [{"id": "custom-model-v1"}]}),
        );
        summary(
            cx.configure(
                json!({"kind": "SignIn", "connectionId": connection, "action": "Inspect"}),
            ),
        );
    }
    let configured = cx.read(|r| r.router().route_model(&id("one-on"))).unwrap();
    assert!(cx.availability("one-on").available);
    assert!(!cx.availability("one-off").available);
    cx.http.reset(
        Method::Get,
        "http://one.test/v1/models",
        200,
        json!({"data": []}),
    );
    cx.advance(DISCOVERY_INTERVAL_MS - 1);
    cx.svc.tick();
    assert_eq!(cx.http.requests("http://one.test").len(), 1);
    cx.advance(1);
    cx.svc.tick();
    assert!(!cx.availability("one-on").available);
    assert!(cx.availability("two-on").available);
    assert_eq!(
        cx.read(|r| r.router().route_model(&id("one-on"))).unwrap(),
        configured
    );
    assert!(cx.row("one").enabled);
    assert!(
        !cx.read(|r| r.router().route_model(&id("one-off")))
            .unwrap()
            .enabled
    );

    // Restart does not reset the deadline. An overdue reopen refreshes on its first host tick.
    cx.advance(DISCOVERY_INTERVAL_MS);
    cx = cx.restart();
    cx.http.reset(
        Method::Get,
        "http://one.test/v1/models",
        200,
        json!({"data": [{"id": "custom-model-v1"}]}),
    );
    cx.svc.tick();
    assert!(cx.availability("one-on").available);
    assert!(!cx.availability("one-off").available);
    assert_eq!(
        cx.read(|r| r.router().route_model(&id("one-on"))).unwrap(),
        configured
    );
    assert!(
        cx.http
            .requests("http://one.test")
            .iter()
            .all(|r| r.method == Method::Get && r.url.ends_with("/models"))
    );
}

#[test]
fn failed_malformed_or_partial_refresh_keeps_the_last_complete_inventory() {
    let cx = Cx::new();
    let key = cx.stage("inventory-key");
    cx.add("inventory", "AnthropicMessages", ANTHROPIC, Some(&key));
    cx.http.on(
        Method::Get,
        ANTHROPIC,
        200,
        json!({"data": [{"id": "claude-opus-5-5", "max_input_tokens": 8000}], "has_more": false}),
    );
    summary(
        cx.configure(json!({"kind": "SignIn", "connectionId": "inventory", "action": "Inspect"})),
    );
    let before = cx.row("inventory");
    for (status, body) in [
        (503, json!({})),
        (
            200,
            json!({"data": [{"id": "claude-haiku-5-5"}, {}], "has_more": false}),
        ),
        (200, json!({"data": [{"id": "claude-haiku-5-5"}]})),
        (
            200,
            json!({"data": [{"id": "claude-haiku-5-5"}], "has_more": true, "last_id": "wrong"}),
        ),
    ] {
        cx.advance(1);
        cx.http.reset(Method::Get, ANTHROPIC, status, body);
        let _ = cx
            .configure(json!({"kind": "SignIn", "connectionId": "inventory", "action": "Inspect"}));
        let after = cx.row("inventory");
        assert_eq!(after.discovered, before.discovered);
        assert_eq!(after.discovered_at_ms, before.discovered_at_ms);
        assert_eq!(after.healthy, Some(false));
    }
    // A later page failing is also a failed whole inventory, even after valid first-page rows.
    cx.http.reset(
        Method::Get,
        ANTHROPIC,
        200,
        json!({"data": [{"id": "new-model"}], "has_more": true, "last_id": "new-model"}),
    );
    cx.http.on(Method::Get, ANTHROPIC, 503, json!({}));
    let _ =
        cx.configure(json!({"kind": "SignIn", "connectionId": "inventory", "action": "Inspect"}));
    assert_eq!(cx.row("inventory").discovered, before.discovered);
    assert_eq!(
        cx.row("inventory").discovered_at_ms,
        before.discovered_at_ms
    );
}

#[test]
fn systemone_inventory_refresh_keeps_decision_configuration_out_of_conversational_catalog() {
    let cx = Cx::new();
    cx.add("system", "SystemOne", "http://system.test/v1", None);
    cx.http.on(
        Method::Get,
        "http://system.test/v1/models",
        200,
        json!({"data": [{"id": "jev-2"}]}),
    );
    let before = cx.read(|r| r.router().route_models(None, 500)).len();
    summary(cx.configure(json!({"kind": "SignIn", "connectionId": "system", "action": "Inspect"})));
    assert_eq!(cx.row("system").discovered.unwrap()[0].id, "jev-2");
    assert_eq!(
        cx.read(|r| r.router().route_models(None, 500)).len(),
        before
    );
    assert!(
        cx.read(|r| r.router().decision_models(None, 500))
            .is_empty()
    );
    cx.advance(DISCOVERY_INTERVAL_MS);
    cx.http.reset(
        Method::Get,
        "http://system.test/v1/models",
        200,
        json!({"data": []}),
    );
    cx.svc.tick();
    assert!(cx.row("system").discovered.unwrap().is_empty());
}

#[test]
fn discovered_versions_materialize_exact_connection_rows_without_bypassing_disabled_models() {
    use devworks_core::services::router::connections::discovered_model_id;
    let cx = Cx::new();
    for (connection, endpoint) in [("one", "http://one.test/v1"), ("two", "http://two.test/v1")] {
        cx.add(connection, "CompatibleChat", endpoint, None);
    }
    // An explicit disabled global model must not acquire a fresh enabled identity on discovery.
    let disabled = json!({"id": "disabled-exact", "displayName": "Disabled exact version",
        "endpointProfile": "CompatibleChat", "upstreamModelId": "gpt-5.1-sol",
        "enabled": false, "tierMemberships": [], "efforts": ["High"],
        "imageInput": true, "tools": true, "revision": "1"});
    summary(cx.configure(json!({"kind": "Model", "model": disabled})));
    for (connection, endpoint) in [("one", "http://one.test/v1"), ("two", "http://two.test/v1")] {
        cx.http.on(
            Method::Get,
            &format!("{endpoint}/models"),
            200,
            json!({"data": [
                {"id": "gpt-5.1-sol"}, {"id": "gpt-5.2-sol"}, {"id": "gpt-5.2-sol-20261105"}
            ]}),
        );
        summary(
            cx.configure(
                json!({"kind": "SignIn", "connectionId": connection, "action": "Inspect"}),
            ),
        );
        assert!(
            cx.read(|r| r.router().route_model(&discovered_model_id(
                "CompatibleChat",
                &id(connection),
                "gpt-5.1-sol"
            )))
            .is_none()
        );
        let model_id = discovered_model_id("CompatibleChat", &id(connection), "gpt-5.2-sol");
        let model = cx.read(|r| r.router().route_model(&model_id)).unwrap();
        assert_eq!(model.connection_id, Some(id(connection)));
        assert!(model.enabled);
        assert!(!model.tools && !model.image_input && model.efforts.is_empty());
        assert_eq!(model.context_tokens, None);
        assert_ne!(
            model.id,
            discovered_model_id("CompatibleChat", &id(connection), "gpt-5.2-sol-20261105")
        );
    }
    assert!(
        !cx.read(|r| r.router().route_model(&id("disabled-exact")))
            .unwrap()
            .enabled
    );
    assert_ne!(
        discovered_model_id("CompatibleChat", &id("one"), "gpt-5.2-sol"),
        discovered_model_id("CompatibleChat", &id("two"), "gpt-5.2-sol")
    );
    // User edits on a discovered row survive missing and returning inventory entries.
    let model_id = discovered_model_id("CompatibleChat", &id("one"), "gpt-5.2-sol");
    let chosen = model_id.clone();
    let disabled = cx.write(move |tx| {
        let mut model = tx.router().route_model(&chosen)?.unwrap();
        model.enabled = false;
        model.display_name = "My version".into();
        tx.router().put_route_model(&model, Some(model.revision))
    });
    for data in [json!([]), json!([{"id": "gpt-5.2-sol"}])] {
        cx.http.reset(
            Method::Get,
            "http://one.test/v1/models",
            200,
            json!({"data": data}),
        );
        summary(
            cx.configure(json!({"kind": "SignIn", "connectionId": "one", "action": "Inspect"})),
        );
    }
    assert_eq!(
        cx.read(|r| r.router().route_model(&model_id)).unwrap(),
        disabled
    );
}

#[test]
fn newly_discovered_rows_use_only_their_exact_provider_capability_facts() {
    use devworks_core::services::router::connections::discovered_model_id;
    let cx = Cx::new();
    let key = cx.stage("fixture-openrouter-key");
    cx.add("or", "OpenRouterChat", OPENROUTER, Some(&key));
    cx.http.on(
        Method::Get,
        OPENROUTER,
        200,
        json!({"data": [
            {
                "id": "openai/gpt-5.1-sol",
                "context_length": 128000,
                "supported_parameters": ["tools"],
                "architecture": {"input_modalities": ["text", "image"]},
                "reasoning": {"supported_efforts": ["low", "high"]}
            },
            {"id": "openai/gpt-5.2-sol"}
        ]}),
    );
    summary(cx.configure(json!({"kind": "SignIn", "connectionId": "or", "action": "Inspect"})));
    let known = cx
        .read(|r| {
            r.router().route_model(&discovered_model_id(
                "OpenRouterChat",
                &id("or"),
                "openai/gpt-5.1-sol",
            ))
        })
        .unwrap();
    assert!(known.tools && known.image_input);
    assert_eq!(known.efforts, ["Low", "High"]);
    assert_eq!(known.context_tokens, Some(128000));
    let unknown = cx
        .read(|r| {
            r.router().route_model(&discovered_model_id(
                "OpenRouterChat",
                &id("or"),
                "openai/gpt-5.2-sol",
            ))
        })
        .unwrap();
    assert!(!unknown.tools && !unknown.image_input);
    assert!(unknown.efforts.is_empty());
    assert_eq!(unknown.context_tokens, None);
}

#[test]
fn an_older_inflight_inventory_cannot_overwrite_a_newer_successful_refresh() {
    let cx = Arc::new(Cx::new());
    cx.add("race", "CompatibleChat", "http://race.test/v1", None);
    cx.http.on(
        Method::Get,
        "http://race.test/v1/models",
        200,
        json!({"data": [{"id": "old-version"}]}),
    );
    let inner = cx.clone();
    cx.http.during("http://race.test", move || {
        inner.http.reset(
            Method::Get,
            "http://race.test/v1/models",
            200,
            json!({"data": [{"id": "new-version"}]}),
        );
        summary(
            inner.configure(json!({"kind": "SignIn", "connectionId": "race", "action": "Inspect"})),
        );
        inner.http.reset(
            Method::Get,
            "http://race.test/v1/models",
            200,
            json!({"data": [{"id": "old-version"}]}),
        );
    });
    let _ = cx.configure(json!({"kind": "SignIn", "connectionId": "race", "action": "Inspect"}));
    assert_eq!(
        cx.row("race")
            .discovered
            .unwrap()
            .iter()
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>(),
        ["new-version"]
    );
    use devworks_core::services::router::connections::discovered_model_id;
    assert!(
        cx.read(|r| r.router().route_model(&discovered_model_id(
            "CompatibleChat",
            &id("race"),
            "old-version"
        )))
        .is_none()
    );
}

#[test]
fn a_connection_configuration_change_during_discovery_discards_its_result() {
    let cx = Arc::new(Cx::new());
    cx.add("race", "CompatibleChat", "http://race.test/v1", None);
    cx.http.on(
        Method::Get,
        "http://race.test/v1/models",
        200,
        json!({"data": [{"id": "kept-version"}]}),
    );
    summary(cx.configure(json!({"kind": "SignIn", "connectionId": "race", "action": "Inspect"})));
    let before = cx.row("race");
    cx.http.reset(
        Method::Get,
        "http://race.test/v1/models",
        200,
        json!({"data": [{"id": "stale-version"}]}),
    );
    let inner = cx.clone();
    cx.http.during("http://race.test", move || {
        summary(edit_connection(
            &inner,
            "race",
            "CompatibleChat",
            "http://race.test/v1",
            json!({"enabled": false}),
        ));
    });
    let _ = cx.configure(json!({"kind": "SignIn", "connectionId": "race", "action": "Inspect"}));
    let after = cx.row("race");
    assert!(!after.enabled);
    assert_eq!(after.discovered, before.discovered);
    assert_eq!(after.discovered_at_ms, before.discovered_at_ms);
}

#[test]
fn mixed_inventories_keep_all_types_without_advertising_unknown_or_nontext_models_as_chat() {
    use devworks_core::services::router::connections::discovered_model_id;
    let cx = Cx::new();
    let key = cx.stage("mixed-key");
    cx.add("mixed", "OpenRouterChat", OPENROUTER, Some(&key));
    let rows = json!([
        {"id": "openai/gpt-5.2-sol"},
        {"id": "vendor/custom-chat", "architecture": {"input_modalities": ["text"], "output_modalities": ["text"]}},
        {"id": "vendor/embedding", "architecture": {"input_modalities": ["text"], "output_modalities": ["embedding"]}},
        {"id": "vendor/image", "architecture": {"output_modalities": ["image"]}},
        {"id": "vendor/unknown"}
    ]);
    cx.http
        .on(Method::Get, OPENROUTER, 200, json!({"data": rows}));
    summary(cx.configure(json!({"kind": "SignIn", "connectionId": "mixed", "action": "Inspect"})));
    assert_eq!(cx.row("mixed").discovered.unwrap().len(), 5);
    for (upstream, expected) in [
        ("openai/gpt-5.2-sol", true),
        ("vendor/custom-chat", true),
        ("vendor/embedding", false),
        ("vendor/image", false),
        ("vendor/unknown", false),
    ] {
        assert_eq!(
            cx.read(|r| r.router().route_model(&discovered_model_id(
                "OpenRouterChat",
                &id("mixed"),
                upstream
            )))
            .is_some(),
            expected,
            "{upstream}"
        );
    }
    // Explicit configuration is the user's declaration that an unknown custom model is chat.
    let model = json!({"id": "my-custom-chat", "displayName": "My custom chat",
        "endpointProfile": "OpenRouterChat", "upstreamModelId": "vendor/unknown",
        "connectionId": "mixed", "enabled": true, "tierMemberships": [],
        "efforts": [], "imageInput": false, "tools": false, "revision": "1"});
    summary(cx.configure(json!({"kind": "Model", "model": model})));
    assert!(cx.availability("my-custom-chat").available);
    cx.http
        .reset(Method::Get, OPENROUTER, 200, json!({"data": []}));
    summary(cx.configure(json!({"kind": "SignIn", "connectionId": "mixed", "action": "Inspect"})));
    assert!(!cx.availability("my-custom-chat").available);
    cx.http
        .reset(Method::Get, OPENROUTER, 200, json!({"data": rows}));
    summary(cx.configure(json!({"kind": "SignIn", "connectionId": "mixed", "action": "Inspect"})));
    assert!(cx.availability("my-custom-chat").available);
}

#[test]
fn latest_alias_ids_cannot_be_created_as_mutable_concrete_model_configuration() {
    let cx = Cx::new();
    let fault = refused(cx.configure(json!({"kind":"Model", "model": {
        "id":"sol-latest", "displayName":"Forged alias", "endpointProfile":"CodexSubscriptionResponses",
        "upstreamModelId":"gpt-1-sol", "enabled":true, "tierMemberships":[], "efforts":[],
        "imageInput":false, "tools":false, "revision":"1"
    }})));
    assert_eq!(fault.code, DomainErrorCode::InvalidArgument);
    assert!(
        cx.read(|r| r.router().route_model(&id("sol-latest")))
            .is_none()
    );
}

#[test]
fn catalog_projected_concrete_model_edits_preserve_raw_tiers_before_and_after_promotion() {
    let cx = Cx::new();
    let setting = || {
        cx.read(|r| {
            r.configuration().current(
                &ConfigScope::Workspace,
                devworks_core::settings::model::NAMESPACE,
            )
        })
    };
    let revision = setting().map_or(1, |s| s.revision);
    summary(cx.configure(json!({"kind":"Tier", "tier":"High", "expectedRevision":revision.to_string(), "memberIds":["opus"]})));
    let before = setting().unwrap();
    let model_from_catalog = || {
        let OperationResult::RouterCatalog { value } = result(cx.query(
            &cx.user(),
            "router.catalog",
            json!({"page":{"limit":50},"includeDisabled":true}),
            Some(3),
        )) else {
            panic!("catalog")
        };
        let row = value
            .items
            .0
            .into_iter()
            .find(|m| m.id.as_str() == "opus")
            .unwrap();
        assert!(
            row.tier_memberships.0.is_empty(),
            "the legacy family anchor projects onto opus-latest"
        );
        let mut row = serde_json::to_value(row).unwrap();
        for key in [
            "latestFamily",
            "resolvesToModelIds",
            "available",
            "availabilityReason",
        ] {
            row.as_object_mut().unwrap().remove(key);
        }
        row
    };
    let mut model = model_from_catalog();
    let expected = model["revision"].as_str().unwrap().to_owned();
    model["contextTokens"] = json!("123456");
    assert!(
        summary(cx.configure(json!({"kind":"Model", "model":model, "expectedRevision":expected})))
            .2
    );
    assert_eq!(setting().unwrap(), before);
    // Publish an explicit higher version on a configured connection; the old seed anchor's
    // projection remains editable without rewriting the user's saved raw membership.
    cx.add("claude", "ClaudeSubscriptionMessages", ANTHROPIC, None);
    cx.write(|tx| {
        let mut c = tx.router().connection(&id("claude"))?.unwrap();
        let revision = c.revision;
        c.discovered = Some(vec![DiscoveredModel {
            id: "claude-opus-6-10".into(),
            context_tokens: None,
        }]);
        c.discovered_at_ms = Some(T0);
        tx.router().put_connection(&c, Some(revision))?;
        let mut m = tx.router().route_model(&id("opus"))?.unwrap();
        m.id = id("opus-new");
        m.upstream_model_id = "claude-opus-6-10".into();
        m.connection_id = Some(id("claude"));
        tx.router().put_route_model(&m, None)
    });
    let mut model = model_from_catalog();
    let expected = model["revision"].as_str().unwrap().to_owned();
    model["contextTokens"] = json!("234567");
    assert!(
        summary(cx.configure(
            json!({"kind":"Model", "model":model.clone(), "expectedRevision":expected})
        ))
        .2
    );
    assert_eq!(setting().unwrap(), before);
    model["tierMemberships"] = json!(["Low"]);
    model["revision"] = json!((expected.parse::<i64>().unwrap() + 1).to_string());
    assert_eq!(
        refused(cx.configure(json!({"kind":"Model", "model":model,
        "expectedRevision":(expected.parse::<i64>().unwrap()+1).to_string()})))
        .code,
        DomainErrorCode::InvalidArgument
    );
    assert_eq!(setting().unwrap(), before);
    assert!(
        summary(cx.configure(
            json!({"kind":"Tier", "tier":"High", "expectedRevision":before.revision.to_string(),
        "memberIds":["opus-latest"]})
        ))
        .2
    );
    let members = cx.read(|r| devworks_core::services::router::tier_members(r.configuration()));
    assert_eq!(
        members["High"].iter().map(Id::as_str).collect::<Vec<_>>(),
        ["opus-latest"]
    );
    let before_legacy_edit = setting().unwrap();
    let OperationResult::RouterCatalog { value } = result(cx.query(
        &cx.user(),
        "router.catalog",
        json!({"page":{"limit":50},"includeDisabled":true}),
        Some(2),
    )) else {
        panic!("catalog")
    };
    let row = value
        .items
        .0
        .into_iter()
        .find(|m| m.id.as_str() == "opus-new")
        .unwrap();
    assert!(matches!(
        row.tier_memberships.0.as_slice(),
        [TierName::High]
    ));
    let mut row = serde_json::to_value(row).unwrap();
    let expected = row["revision"].as_str().unwrap().to_owned();
    row["contextTokens"] = json!("345678");
    assert!(
        summary(cx.configure(json!({"kind":"Model", "model":row, "expectedRevision":expected}))).2
    );
    assert_eq!(setting().unwrap(), before_legacy_edit);
}

#[test]
fn inventory_refresh_bounds_multibyte_display_labels_without_losing_upstream_identity() {
    use devworks_core::services::router::connections::discovered_model_id;
    let cx = Cx::new();
    cx.add("long", "CompatibleChat", "http://long.test/v1", None);
    let upstream = "界".repeat(300);
    cx.http.on(
        Method::Get,
        "http://long.test/v1/models",
        200,
        json!({"data": [
            {"id": upstream, "architecture": {"output_modalities": ["text"]}},
            {"id": "gpt-5.2-sol"}
        ]}),
    );
    summary(cx.configure(json!({"kind": "SignIn", "connectionId": "long", "action": "Inspect"})));
    let connection = cx.row("long");
    assert_eq!(connection.healthy, Some(true));
    assert!(connection.discovered_at_ms.is_some());
    let inventory = connection.discovered.unwrap();
    assert_eq!(inventory.len(), 2);
    assert!(inventory.iter().any(|m| m.id == upstream));
    let model_id = discovered_model_id("CompatibleChat", &id("long"), &upstream);
    let model = cx.read(|r| r.router().route_model(&model_id)).unwrap();
    assert_eq!(model.upstream_model_id, upstream);
    assert_eq!(
        model.display_name,
        upstream.chars().take(256).collect::<String>()
    );
    assert_eq!(model.display_name.chars().count(), 256);
    assert!(cx.availability(model.id.as_str()).available);
    assert!(
        cx.availability(discovered_model_id("CompatibleChat", &id("long"), "gpt-5.2-sol").as_str())
            .available
    );
}

#[test]
fn inventory_refresh_retains_edited_discovery_rows_and_allocates_stable_alternate_identity() {
    use devworks_core::services::router::connections::discovered_model_id;
    for (connection, upstream, enabled) in [
        ("b", "gpt-5.2-sol", true),
        ("a", "gpt-5.3-sol", true),
        ("b", "gpt-5.3-sol", true),
        ("b", "gpt-5.3-sol", false),
    ] {
        let cx = Cx::new();
        cx.add("a", "CompatibleChat", "http://a.test/v1", None);
        cx.add("b", "CompatibleChat", "http://b.test/v1", None);
        cx.http.on(
            Method::Get,
            "http://a.test/v1/models",
            200,
            json!({"data": [
                {"id": "gpt-5.1-sol"}, {"id": "gpt-5.2-sol"}
            ]}),
        );
        let inspect =
            || cx.configure(json!({"kind": "SignIn", "connectionId": "a", "action": "Inspect"}));
        summary(inspect());
        let original_id = discovered_model_id("CompatibleChat", &id("a"), "gpt-5.2-sol");
        let before = cx.read(|r| r.router().route_model(&original_id)).unwrap();
        summary(cx.configure(json!({"kind": "Model", "expectedRevision": before.revision.to_string(),
            "model": {"id": original_id.as_str(), "displayName": "My edited model", "endpointProfile": "CompatibleChat",
                "upstreamModelId": upstream, "connectionId": connection, "enabled": enabled,
                "tierMemberships": [], "efforts": ["High"], "imageInput": true, "tools": true,
                "contextTokens": "123456", "revision": before.revision.to_string()}})));
        let edited = cx.read(|r| r.router().route_model(&original_id)).unwrap();
        let mut published_id = None;
        for _ in 0..3 {
            cx.advance(1);
            summary(inspect());
            let refreshed = cx.row("a");
            assert_eq!(refreshed.healthy, Some(true));
            assert_eq!(refreshed.discovered.unwrap().len(), 2);
            assert_eq!(
                cx.read(|r| r.router().route_model(&original_id)).unwrap(),
                edited
            );
            let models = cx.read(|r| r.router().route_models(None, 500));
            let matching: Vec<_> = models
                .iter()
                .filter(|m| {
                    m.endpoint_profile == "CompatibleChat"
                        && m.connection_id.as_ref() == Some(&id("a"))
                        && m.upstream_model_id == "gpt-5.2-sol"
                })
                .collect();
            assert_eq!(matching.len(), 1);
            let restored = matching[0];
            assert_ne!(restored.id, original_id);
            assert_eq!(
                restored.enabled, enabled,
                "a disabled edited identity is never bypassed"
            );
            assert!(!restored.tools && !restored.image_input && restored.efforts.is_empty());
            assert_eq!(restored.context_tokens, None);
            if let Some(previous) = &published_id {
                assert_eq!(&restored.id, previous);
            }
            published_id = Some(restored.id.clone());
            let availability = cx.availability("sol-latest");
            assert_eq!(availability.available, enabled);
            if enabled {
                assert_eq!(
                    availability.eligible_model_ids.0.as_slice(),
                    std::slice::from_ref(&restored.id)
                );
                assert!(cx.availability(restored.id.as_str()).available);
            }
        }
    }
}

#[test]
fn account_identity_generation_is_explicit_cas_guarded_and_survives_reopen() {
    let cx = Cx::new();
    cx.add(
        "native-identity",
        "CompatibleChat",
        "https://example.test/v1",
        None,
    );
    let initial = cx.row("native-identity");
    assert_eq!(initial.account_revision, 1);

    // Rotating a credential does not itself determine whether its account changed.
    let mut refresh = initial.clone();
    refresh.credential_revision += 1;
    refresh.checked_at_ms = Some(T0 + 1);
    let refreshed =
        cx.write(move |tx| tx.router().put_connection(&refresh, Some(initial.revision)));
    assert_eq!(refreshed.account_revision, 1);
    assert_eq!(refreshed.credential_revision, 1);

    // The owning service explicitly publishes the next identity in the same row CAS.
    let mut replacement = refreshed.clone();
    replacement.account_revision = 2;
    replacement.account_digest = Some("a".repeat(64));
    let replaced = cx.write(move |tx| {
        tx.router()
            .put_connection(&replacement, Some(refreshed.revision))
    });
    assert_eq!(replaced.account_revision, 2);
    for account_revision in [i64::MIN, -1, 0, 1, 4, i64::MAX] {
        let mut invalid = replaced.clone();
        invalid.account_revision = account_revision;
        let expected = replaced.revision;
        assert!(matches!(
            run_write(&*cx.store, WriteOptions::fixture(), move |tx| {
                tx.router().put_connection(&invalid, Some(expected))
            }),
            Err(StorageError::InvalidRecord(_))
        ));
        assert_eq!(cx.row("native-identity"), replaced);
    }
    let mut stale = replaced.clone();
    stale.account_revision = 3;
    assert!(matches!(
        run_write(&*cx.store, WriteOptions::fixture(), move |tx| {
            tx.router().put_connection(&stale, Some(1))
        }),
        Err(StorageError::RevisionConflict(_))
    ));
    assert_eq!(cx.row("native-identity"), replaced);
    let cx = cx.restart();
    assert_eq!(cx.row("native-identity"), replaced);
}

#[test]
fn account_identity_migration_initializes_existing_rows_and_fences_older_writers() {
    let m = MIGRATIONS.iter().find(|m| m.version == 29).unwrap();
    assert_eq!(m.checksum(), crate::storage::sqlite::MIGRATION_0029_SHA256);
    assert_eq!((m.minimum_reader, m.minimum_writer), (8, 29));
    assert!(!m.rebuilds_tables);
    let h = Harness::new();
    drop(SqliteStore::open_with(h.config(), &super::through(28)).unwrap());
    h.raw().execute(
        "INSERT INTO router_connections(id,name,profile,endpoint,credential_revision,lifecycle,revision,created_at,updated_at) \
         VALUES('old-native','Existing native','CompatibleChat','https://example.test/v1',7,'Connected',4,?1,?1)",
        [T0],
    ).unwrap();
    let store = SqliteStore::open_with(h.config(), &super::through(29)).unwrap();
    let before = read_snapshot(&store, &ReadOptions::default(), |r| {
        r.router().connection(&id("old-native"))
    })
    .unwrap()
    .unwrap();
    assert_eq!(before.account_revision, 1);
    assert_eq!(before.credential_revision, 7);
    assert_eq!(before.revision, 4);
    assert!(
        h.raw()
            .execute(
                "UPDATE router_connections SET account_revision=0 WHERE id='old-native'",
                []
            )
            .is_err()
    );
    drop(store);
    let older = SqliteStore::open_with(h.config(), &super::through(28)).unwrap();
    assert!(matches!(older.info().access, AccessMode::ReadOnly { .. }));
    drop(older);
    let store = h.store();
    let after = read_snapshot(&store, &ReadOptions::default(), |r| {
        r.router().connection(&id("old-native"))
    })
    .unwrap()
    .unwrap();
    assert_eq!(after, before);
}

#[test]
fn account_identity_removed_generation_is_retained_and_recreation_cannot_revive_it() {
    let cx = Cx::new();
    cx.add(
        "retained-identity",
        "CompatibleChat",
        "https://example.test/v1",
        None,
    );
    let original = cx.row("retained-identity");
    let expected = original.revision;
    cx.write(move |tx| {
        tx.router()
            .delete_connection(&id("retained-identity"), expected)
    });
    assert_eq!(
        cx.read(|r| r.router().connection(&id("retained-identity"))),
        None
    );
    assert_eq!(
        cx.read(|r| r
            .router()
            .connection_account_revision(&id("retained-identity"))),
        Some(1)
    );
    let cx = cx.restart();
    let same_identity = original.clone();
    assert!(matches!(
        run_write(&*cx.store, WriteOptions::fixture(), move |tx| {
            tx.router().put_connection(&same_identity, None)
        }),
        Err(StorageError::InvalidRecord(_))
    ));
    assert_eq!(
        cx.read(|r| r
            .router()
            .connection_account_revision(&id("retained-identity"))),
        Some(1)
    );
    let mut recreated = original;
    recreated.account_revision = 2;
    let fresh = cx.write(move |tx| tx.router().put_connection(&recreated, None));
    assert_eq!(fresh.account_revision, 2);
    assert_eq!(fresh.revision, 1);
    assert_eq!(
        cx.read(|r| r
            .router()
            .connection_account_revision(&id("retained-identity"))),
        Some(2)
    );
    let mut racing_recreation = fresh.clone();
    racing_recreation.account_revision = 3;
    assert!(matches!(
        run_write(&*cx.store, WriteOptions::fixture(), move |tx| {
            tx.router().put_connection(&racing_recreation, None)
        }),
        Err(StorageError::Duplicate { .. })
    ));
    assert_eq!(cx.row("retained-identity"), fresh);

    // The high-water mark cannot wrap into a usable identity after removal.
    let expected = fresh.revision;
    cx.write(move |tx| {
        tx.router()
            .delete_connection(&id("retained-identity"), expected)
    });
    cx.h.raw().execute("UPDATE provider_connection_identities SET account_revision=?1 WHERE id='retained-identity'", [i64::MAX]).unwrap();
    let mut overflow = fresh;
    overflow.account_revision = i64::MAX;
    assert!(matches!(
        run_write(&*cx.store, WriteOptions::fixture(), move |tx| {
            tx.router().put_connection(&overflow, None)
        }),
        Err(StorageError::InvalidRecord(_))
    ));
    assert_eq!(
        cx.read(|r| r.router().connection(&id("retained-identity"))),
        None
    );
    let cx = cx.restart();
    assert_eq!(
        cx.read(|r| r
            .router()
            .connection_account_revision(&id("retained-identity"))),
        Some(i64::MAX)
    );
}

#[test]
fn native_account_identity_service_changes_do_not_alias_rotation_or_removed_connections() {
    use devworks_core::protocol::provider::{EndpointProfile, NativeBinding};
    let cx = Cx::new();
    cx.add(
        "native-identity",
        "CompatibleChat",
        "http://localhost:11434/v1",
        None,
    );
    let before = cx.row("native-identity");
    let old_binding = NativeBinding {
        connection_id: before.id.clone(),
        account_revision: Revision::new(before.account_revision).unwrap(),
        endpoint_profile: EndpointProfile::CompatibleChat,
        model_id: id("native-model"),
        context_epoch: Counter::new(0).unwrap(),
    };
    summary(cx.configure(json!({
        "kind": "Connection",
        "connectionId": "native-identity",
        "expectedRevision": before.revision.to_string(),
        "name": "Renamed",
        "profile": "CompatibleChat",
        "endpoint": "http://localhost:11434/v1"
    })));
    assert_eq!(
        cx.row("native-identity").account_revision,
        before.account_revision
    );
    for endpoint in ["http://localhost:11434/v2", "http://localhost:11434/v1"] {
        let current = cx.row("native-identity");
        summary(cx.configure(json!({
            "kind": "Connection",
            "connectionId": "native-identity",
            "expectedRevision": current.revision.to_string(),
            "name": "Renamed",
            "profile": "CompatibleChat",
            "endpoint": endpoint
        })));
        assert_eq!(
            cx.row("native-identity").account_revision,
            current.account_revision + 1
        );
    }
    let current = cx.row("native-identity");
    let key = cx.stage("native-new-key");
    summary(cx.configure(json!({
        "kind": "Connection",
        "connectionId": "native-identity",
        "expectedRevision": current.revision.to_string(),
        "name": "Renamed",
        "profile": "CompatibleChat",
        "endpoint": "http://localhost:11434/v1",
        "credentialRef": key.as_str()
    })));
    assert_eq!(
        cx.row("native-identity").account_revision,
        current.account_revision + 1
    );
    let current = cx.row("native-identity");
    summary(cx.configure(
        json!({"kind":"SignIn","connectionId":"native-identity","action":"Disconnect"}),
    ));
    assert_eq!(
        cx.row("native-identity").account_revision,
        current.account_revision + 1
    );
    let removed = cx.row("native-identity");
    summary(cx.configure(json!({"kind":"RemoveConnection","connectionId":"native-identity","expectedRevision":removed.revision.to_string()})));
    cx.add(
        "native-identity",
        "CompatibleChat",
        "http://localhost:11434/v1",
        None,
    );
    let current = cx.row("native-identity");
    assert_eq!(current.account_revision, removed.account_revision + 1);
    assert_ne!(current.account_revision, old_binding.account_revision.get());
    let cx = cx.restart();
    assert_eq!(
        cx.row("native-identity").account_revision,
        current.account_revision
    );
}

#[test]
fn native_same_account_oauth_refresh_preserves_continuation_but_new_account_fences_it() {
    let cx = Cx::new();
    let before = claude_due_for_refresh(&cx);
    cx.svc.access(&id("claude"), None).unwrap();
    let rotated = cx.row("claude");
    assert_eq!(rotated.credential_revision, before.credential_revision + 1);
    assert_eq!(
        rotated.account_revision, before.account_revision,
        "ordinary refresh must preserve native replay identity"
    );
    cx.http.reset(
        Method::Post,
        CLAUDE_TOKEN,
        200,
        json!({
            "access_token": "new-account-access",
            "refresh_token": "new-account-refresh",
            "expires_in": 3600,
            "account": {"uuid": "different-account"}
        }),
    );
    assert!(matches!(
        cx.svc.refresh(&id("claude")),
        Err(AccessError::Disabled)
    ));
    let changed = cx.row("claude");
    assert_eq!(changed.account_revision, rotated.account_revision + 1);
    assert!(changed.risk.is_none());
}

fn save_settings_credential(cx: &Cx, credential: Value) -> DomainCommandReply {
    let revision = cx
        .read(|r| {
            r.configuration()
                .current(&ConfigScope::Workspace, "settings")
        })
        .map_or(1, |row| row.revision);
    let key = format!(
        "settings-credential-{}",
        cx.n.fetch_add(1, Ordering::SeqCst)
    );
    let schema = devworks_core::settings::catalog::descriptor("web.searchCredential")
        .unwrap()
        .schema_ref();
    cx.command_keyed(
        &cx.user(),
        "settings.save_revision",
        &key,
        json!({
            "scope": {"kind": "Workspace"},
            "expectedRevision": revision.to_string(),
            "entries": [{
                "key": "web.searchCredential",
                "value": {"schema": schema, "value": credential}
            }]
        }),
        Some(1),
    )
}

#[test]
fn settings_secret_unsaved_stage_expires_across_restart_and_cannot_be_saved_after_collection() {
    use devworks_core::ports::secrets::{SecretResolver, SecretUnavailable, reference_handle};
    let cx = Cx::new();
    let reference = cx
        .svc
        .stage_setting_secret(Secret::new("fixture-unsaved-settings-value"))
        .unwrap();
    let handle = reference_handle(&reference).unwrap();
    cx.advance(29 * 60 * 1000);
    assert_eq!(cx.svc.reconcile().unwrap(), 0);
    assert!(cx.secret(&handle).is_some());
    let cx = cx.restart();
    cx.advance(60 * 1000);
    assert_eq!(cx.svc.reconcile().unwrap(), 1);
    assert!(cx.secret(&handle).is_none());
    assert_eq!(cx.svc.resolve(&reference), Err(SecretUnavailable::NotFound));
    assert_eq!(
        cx.read(|r| r.configuration().settings_secret(&handle))
            .unwrap()
            .state,
        SettingsSecretState::Deleted
    );
    refused(save_settings_credential(
        &cx,
        json!({"secretRef":reference.as_str()}),
    ));
    assert!(
        cx.read(|r| r
            .configuration()
            .current(&ConfigScope::Workspace, "settings"))
            .is_none()
    );
    assert!(
        !cx.database_text()
            .contains("fixture-unsaved-settings-value")
    );
}

#[test]
fn settings_secret_replacement_keeps_every_retained_rollback_target_beyond_one_history_page() {
    use devworks_core::ports::secrets::{SecretResolver, reference_handle};
    let cx = Cx::new();
    let first = cx
        .svc
        .stage_setting_secret(Secret::new("fixture-old-settings-value"))
        .unwrap();
    let second = cx
        .svc
        .stage_setting_secret(Secret::new("fixture-new-settings-value"))
        .unwrap();
    assert!(matches!(
        recorded(save_settings_credential(
            &cx,
            json!({"secretRef":first.as_str()})
        )),
        DomainDecision::Applied { .. }
    ));
    assert!(matches!(
        recorded(save_settings_credential(
            &cx,
            json!({"secretRef":second.as_str()})
        )),
        DomainDecision::Applied { .. }
    ));
    cx.write(|tx| {
        let scope = ConfigScope::Workspace;
        let current = tx.configuration().current(&scope, "settings")?.unwrap();
        for expected in current.revision..current.revision + 501 {
            tx.configuration().append_revision(
                &scope,
                "settings",
                expected,
                current.schema_version,
                current.body.clone(),
            )?;
        }
        Ok(())
    });
    cx.advance(2 * 60 * 60 * 1000);
    assert_eq!(cx.svc.reconcile().unwrap(), 0);
    let user = cx.user();
    let expected_reference = first.as_str().to_owned();
    cx.write(move |tx| {
        let current = tx
            .configuration()
            .current(&ConfigScope::Workspace, "settings")?
            .unwrap();
        let rolled = devworks_core::services::settings::rollback(
            tx,
            &user,
            &ConfigScope::Workspace,
            current.revision,
            2,
        )
        .map_err(|e| StorageError::InvalidRecord(format!("{e:?}")))?
        .unwrap();
        assert_eq!(
            rolled.body["values"]["web.searchCredential"]["value"]["secretRef"],
            expected_reference
        );
        Ok(())
    });
    assert_eq!(
        cx.svc.resolve(&first).unwrap().expose(),
        "fixture-old-settings-value"
    );
    assert!(cx.secret(&reference_handle(&second).unwrap()).is_some());
    assert!(!cx.database_text().contains("fixture-old-settings-value"));
    assert!(!cx.database_text().contains("fixture-new-settings-value"));
}

#[test]
fn settings_secret_delete_fence_refuses_concurrent_save_and_retries_failed_external_delete() {
    use devworks_core::ports::secrets::{SecretResolver, SecretUnavailable, reference_handle};
    let cx = Arc::new(Cx::new());
    let reference = cx
        .svc
        .stage_setting_secret(Secret::new("fixture-delete-retry-settings-value"))
        .unwrap();
    let handle = reference_handle(&reference).unwrap();
    let concurrent = cx.clone();
    let saved_ref = reference.as_str().to_owned();
    *cx.hooked.during_delete.lock().unwrap() = Some(Box::new(move |_| {
        refused(save_settings_credential(
            &concurrent,
            json!({"secretRef":saved_ref}),
        ));
        concurrent.secrets.set_unavailable(Some("fixture locked"));
    }));
    cx.advance(30 * 60 * 1000);
    assert!(cx.svc.reconcile().is_err());
    cx.secrets.set_unavailable(None);
    assert!(
        cx.secret(&handle).is_some(),
        "failed physical deletion leaves a retryable value"
    );
    assert_eq!(
        cx.read(|r| r.configuration().settings_secret(&handle))
            .unwrap()
            .state,
        SettingsSecretState::Deleting
    );
    assert_eq!(cx.svc.resolve(&reference), Err(SecretUnavailable::NotFound));
    assert_eq!(cx.svc.reconcile().unwrap(), 1);
    assert!(cx.secret(&handle).is_none());
    assert!(
        cx.read(|r| r
            .configuration()
            .current(&ConfigScope::Workspace, "settings"))
            .is_none()
    );
}

#[test]
fn settings_secret_late_put_after_expiry_never_returns_a_live_handle_or_leaks_the_value() {
    let cx = Arc::new(Cx::new());
    let interleaved = cx.clone();
    *cx.hooked.during_put.lock().unwrap() = Some(Box::new(move |_| {
        interleaved.advance(30 * 60 * 1000);
        assert_eq!(interleaved.svc.reconcile().unwrap(), 1);
    }));
    assert!(
        cx.svc
            .stage_setting_secret(Secret::new("fixture-late-put-settings-value"))
            .is_err()
    );
    let ns = cx.store.info().store_id.0.as_str().to_owned();
    assert!(
        cx.secrets.list(&ns).unwrap().is_empty(),
        "late external completion is cleaned after its publication fence fails"
    );
    assert!(
        !cx.database_text()
            .contains("fixture-late-put-settings-value")
    );
}

#[test]
fn settings_secret_pending_and_decided_proposals_hold_values_but_reconciled_away_reference_is_collected()
 {
    use devworks_core::ports::secrets::{SecretResolver, SecretUnavailable, reference_handle};
    use devworks_core::protocol::records::SettingAssignment;
    let cx = Cx::new();
    let first = cx
        .svc
        .stage_setting_secret(Secret::new("fixture-proposal-old-value"))
        .unwrap();
    let assignment = |reference: &str| -> SettingAssignment {
        serde_json::from_value(json!({
            "key": "web.searchCredential",
            "value": {
                "schema": devworks_core::settings::catalog::descriptor("web.searchCredential")
                    .unwrap()
                    .schema_ref(),
                "value": {"secretRef": reference}
            }
        }))
        .unwrap()
    };
    let first_entry = assignment(first.as_str());
    let user = cx.user();
    let role_store = cx.store.clone();
    let proposal = cx.write(move |tx| {
        devworks_core::services::settings::stage_proposal(
            tx,
            &user,
            &devworks_core::authority::HostRoles { store: role_store },
            &ConfigScope::Workspace,
            1,
            &[first_entry],
        )
        .map_err(|e| StorageError::InvalidRecord(format!("{e:?}")))
    });
    cx.advance(2 * 60 * 60 * 1000);
    assert_eq!(
        cx.svc.reconcile().unwrap(),
        0,
        "a pending proposal retains its credential"
    );
    assert_eq!(
        cx.svc.resolve(&first).unwrap().expose(),
        "fixture-proposal-old-value"
    );
    let second = cx
        .svc
        .stage_setting_secret(Secret::new("fixture-proposal-new-value"))
        .unwrap();
    let second_entry = assignment(second.as_str());
    let proposal_id = proposal.id.clone();
    let user = cx.user();
    cx.write(move |tx| {
        devworks_core::services::settings::reconcile_proposal(
            tx,
            &user,
            &proposal_id,
            1,
            Some(vec![second_entry]),
        )
        .map_err(|e| StorageError::InvalidRecord(format!("{e:?}")))
    });
    assert_eq!(
        cx.svc.reconcile().unwrap(),
        1,
        "only the no-longer-retained reference is removed"
    );
    assert!(cx.secret(&reference_handle(&first).unwrap()).is_none());
    assert_eq!(cx.svc.resolve(&first), Err(SecretUnavailable::NotFound));
    assert!(cx.secret(&reference_handle(&second).unwrap()).is_some());
    let proposal_id = proposal.id;
    let user = cx.user();
    cx.write(move |tx| {
        devworks_core::services::settings::reject_proposal(tx, &user, &proposal_id, 2)
            .map_err(|e| StorageError::InvalidRecord(format!("{e:?}")))
    });
    cx.advance(2 * 60 * 60 * 1000);
    assert_eq!(
        cx.svc.reconcile().unwrap(),
        0,
        "a retained decided proposal still protects its full body"
    );
    assert_eq!(
        cx.svc.resolve(&second).unwrap().expose(),
        "fixture-proposal-new-value"
    );
}

#[test]
fn settings_secret_custody_migration_checksum_is_recorded() {
    use crate::storage::sqlite::{MIGRATION_0035_SHA256, MIGRATIONS};
    let migration = MIGRATIONS.iter().find(|m| m.version == 35).unwrap();
    assert_eq!(
        devworks_core::fingerprint::sha256_hex(migration.sql.as_bytes()),
        MIGRATION_0035_SHA256
    );
    assert_eq!(migration.minimum_writer, 35);
}

#[test]
fn settings_secret_legacy_orphan_receives_grace_and_collection_preserves_other_store_and_published_provider()
 {
    use devworks_core::ports::secrets::{SecretRef, SecretResolver, reference_handle};
    let cx = Cx::new();
    let orphan = SecretRef::mint(42);
    let handle = reference_handle(&orphan).unwrap();
    let ns = cx.store.info().store_id.0.as_str().to_owned();
    cx.secrets
        .put(
            &SecretKey::new(ns, handle.clone()),
            &Secret::new("fixture-legacy-orphan"),
        )
        .unwrap();
    cx.secrets
        .put(
            &SecretKey::new("other-store", handle.clone()),
            &Secret::new("fixture-other-store"),
        )
        .unwrap();
    let provider = cx.stage("fixture-published-provider");
    let original_provider_value = cx.secret(&provider).unwrap().expose().to_owned();
    cx.add(
        "kept-provider",
        "OpenRouterChat",
        OPENROUTER,
        Some(&provider),
    );
    assert_eq!(cx.svc.reconcile().unwrap(), 0);
    assert_eq!(
        cx.svc.resolve(&orphan).unwrap().expose(),
        "fixture-legacy-orphan"
    );
    cx.advance(30 * 60 * 1000);
    assert_eq!(cx.svc.reconcile().unwrap(), 1);
    assert!(cx.secret(&handle).is_none());
    assert_eq!(
        cx.secret(&provider).unwrap().expose(),
        original_provider_value
    );
    assert_eq!(
        cx.secrets
            .get(&SecretKey::new("other-store", handle))
            .unwrap()
            .unwrap()
            .expose(),
        "fixture-other-store"
    );
}

#[test]
fn settings_secret_failed_intake_preserves_fallback_after_successful_cleanup() {
    let cx = Cx::new();
    let secrets = cx.secrets.clone();
    *cx.hooked.during_put.lock().unwrap() = Some(Box::new(move |_| {
        secrets.set_unavailable(Some("fixture put unavailable"))
    }));
    let secrets = cx.secrets.clone();
    *cx.hooked.during_delete.lock().unwrap() =
        Some(Box::new(move |_| secrets.set_unavailable(None)));
    let error = cx
        .svc
        .stage_setting_secret(Secret::new("fixture-failed-settings-value"))
        .unwrap_err();
    assert!(matches!(
        error,
        devworks_core::ports::secrets::SecretError::Unavailable(_)
    ));
    assert_eq!(
        cx.svc.secret_store_unavailable().as_deref(),
        Some("fixture put unavailable")
    );
    assert!(
        cx.secrets
            .list(cx.store.info().store_id.0.as_str())
            .unwrap()
            .is_empty()
    );
    assert!(!cx.database_text().contains("fixture-failed-settings-value"));
}

#[test]
fn a_settings_secret_resolved_through_the_resolver_never_reaches_a_diagnostic_export() {
    use devworks_core::ports::secrets::SecretResolver;
    use devworks_core::protocol::records::Severity;
    use devworks_core::services::diagnostics::{DiagnosticService, LogEntry, LogQuery};
    // No recognisable shape and no sensitive name beside it: only registration catches it.
    const VALUE: &str = "plain words qx7 orchard lantern";
    let cx = Cx::new();
    let reference = cx.svc.stage_setting_secret(Secret::new(VALUE)).unwrap();
    assert!(matches!(
        recorded(save_settings_credential(
            &cx,
            json!({"secretRef":reference.as_str()})
        )),
        DomainDecision::Applied { .. }
    ));
    // A diagnostics service composed on its own: nothing registers the value on it directly.
    let diagnostics =
        DiagnosticService::new(cx.store.clone(), cx.h.ids.clone(), cx.h.clock.clone(), None);
    assert_eq!(cx.svc.resolve(&reference).unwrap().expose(), VALUE);
    diagnostics
        .log(LogEntry {
            output: Some(format!("the search provider echoed {VALUE}")),
            ..LogEntry::new(
                "client",
                "echo",
                Severity::Error,
                format!("refused: {VALUE}"),
            )
        })
        .expect("logged");
    let export = diagnostics
        .render_export(&cx.user(), &LogQuery::default())
        .unwrap();
    assert_eq!(export.records, 1);
    let text = String::from_utf8(export.bytes).unwrap();
    assert!(!text.contains(VALUE), "{text}");
    assert!(
        text.contains("the search provider echoed [REDACTED]"),
        "{text}"
    );
}

#[test]
fn eval_rollback_reopens_the_router_owner_and_preserves_independent_tier_memberships() {
    use devworks_core::services::evals::monitor::{Adoption, RollbackProposal, rollback_proposal};

    let cx = Cx::new();
    let apply = |operation: &str, args: Value, key: &str| {
        let revision = devworks_core::registry::find(operation)
            .unwrap()
            .revisions
            .iter()
            .max()
            .unwrap()
            .0;
        summary(cx.command_keyed(&cx.user(), operation, key, args, Some(revision)));
    };

    cx.add(
        "retained-route",
        "CompatibleChat",
        "http://localhost:11435/v1",
        None,
    );
    let model = json!({
        "id":"monitored-model","displayName":"Prior name","endpointProfile":"CompatibleChat",
        "upstreamModelId":"provider-model","enabled":true,"tierMemberships":[],"efforts":[],
        "imageInput":false,"tools":true,"revision":"1"
    });
    summary(cx.configure(json!({"kind":"Model","model":model})));
    let mut adopted = model.clone();
    adopted["displayName"] = json!("Adopted name");
    summary(cx.configure(json!({"kind":"Model","model":adopted,"expectedRevision":"1"})));
    let prior_change = cx
        .read(|read| {
            read.evals()
                .current_eval_adoption(&id("monitored-model"), &ConfigScope::Workspace)
        })
        .unwrap();
    let revision = cx
        .read(|read| {
            devworks_core::settings::model::current_layer(
                read.configuration(),
                &ConfigScope::Workspace,
            )
        })
        .revision;
    summary(cx.configure(json!({"kind":"Tier","tier":"High","expectedRevision":revision.to_string(),"memberIds":["monitored-model"]})));
    let tier_id = id(&devworks_core::fingerprint::canonical_digest(&json!([
        "workspace",
        "routing.tierHigh.members"
    ]))
    .unwrap());
    let first_tier = cx
        .read(|r| {
            r.evals()
                .current_eval_adoption(&tier_id, &ConfigScope::Workspace)
        })
        .unwrap();
    let expected = devworks_core::services::evals::production::route_digest(
        &id("monitored-model"),
        &id("retained-route"),
        1,
        "CompatibleChat",
        "provider-model",
    )
    .unwrap();
    let captured = first_tier.payload["evidence"]["derivedRoutes"]["candidate"]
        .as_array()
        .unwrap();
    assert!(
        captured.iter().any(|r| r["model"] == "monitored-model"
            && r["connection"] == "retained-route"
            && r["digest"] == json!(expected)),
        "captured {captured:?}, expected {expected:?}"
    );
    let change = Adoption::from_event(prior_change).unwrap().unwrap();
    let original_change = change.clone();
    let proposal = cx.write(move |tx| rollback_proposal(tx, &change));
    let RollbackProposal::Review {
        operation,
        arguments,
    } = proposal
    else {
        panic!("{proposal:?}")
    };
    assert_eq!(operation, "router.configure");
    assert_eq!(
        arguments["action"]["model"]["tierMemberships"],
        json!(["High"])
    );
    assert_eq!(
        cx.read(|r| r.router().route_model(&id("monitored-model")))
            .unwrap()
            .display_name,
        "Adopted name"
    );
    apply(&operation, arguments, "reviewed-model-rollback");
    assert_eq!(
        cx.read(|r| r.router().route_model(&id("monitored-model")))
            .unwrap()
            .display_name,
        "Prior name"
    );
    assert_eq!(
        cx.read(|r| devworks_core::services::router::tier_members(r.configuration()))["High"],
        vec![id("monitored-model")]
    );
    assert!(matches!(
        cx.write(move |tx| rollback_proposal(tx, &original_change)),
        RollbackProposal::Conflict { .. }
    ));

    let endpoint = "http://localhost:11434/v1";
    cx.add("monitored-connection", "CompatibleChat", endpoint, None);
    summary(edit_connection(
        &cx,
        "monitored-connection",
        "CompatibleChat",
        endpoint,
        json!({"enabled":false}),
    ));
    let proposal = cx.write(|tx| {
        let event = tx
            .evals()
            .current_eval_adoption(&id("monitored-connection"), &ConfigScope::Workspace)?
            .unwrap();
        rollback_proposal(tx, &Adoption::from_event(event)?.unwrap())
    });
    let RollbackProposal::Review {
        operation,
        arguments,
    } = proposal
    else {
        panic!("{proposal:?}")
    };
    assert_eq!(operation, "router.configure");
    assert!(!cx.row("monitored-connection").enabled);
    apply(&operation, arguments, "reviewed-connection-rollback");
    assert!(cx.row("monitored-connection").enabled);
}

#[test]
#[ignore = "requires the opt-in frozen W03/W09 loopback fixture from tools/validation"]
fn frozen_workload_reaches_the_native_compatible_chat_catalog() {
    use devworks_core::services::router::connections::discovered_model_id;

    let endpoint = std::env::var("DEVWORKS_WORKLOAD_STREAM_ENDPOINT").unwrap();
    let port: u16 = endpoint
        .strip_prefix("http://127.0.0.1:")
        .and_then(|value| value.strip_suffix("/v1"))
        .expect("loopback fixture endpoint")
        .parse()
        .unwrap();
    assert_ne!(port, 0);
    let connection = id("workload-loopback");
    let cx = Cx::with_transport(Some(Arc::new(crate::http::NativeHttp::direct())));
    cx.add(connection.as_str(), "CompatibleChat", &endpoint, None);
    summary(cx.configure(json!({
        "kind": "SignIn", "connectionId": connection.as_str(), "action": "Inspect"
    })));

    let OperationResult::RouterCatalog { value } = result(cx.query(
        &cx.user(),
        "router.catalog",
        json!({"page":{"limit":100}, "includeDisabled":false}),
        Some(3),
    )) else {
        panic!("catalog")
    };
    for index in 0..20 {
        let upstream = format!("scripted-stream-{index}");
        let model = discovered_model_id("CompatibleChat", &connection, &upstream);
        let row = value.items.0.iter().find(|row| row.id == model).unwrap();
        assert_eq!(row.available, Some(true), "{upstream}");
        assert!(cx.availability(model.as_str()).available, "{upstream}");
    }
}
