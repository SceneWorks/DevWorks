//! One reader demultiplexes responses, live updates, and requests. The actor
//! serializes permission decisions with stop/revocation and owns the process.
use super::monitor::Monitor;
use super::session::*;
use super::wire::{Wire, nonce, response};
use super::{RuntimeFault, TurnResult};
use devworks_core::protocol::Id;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;

type Reply<T> = oneshot::Sender<Result<T, RuntimeFault>>;

async fn closing_requested(shutdown: &mut watch::Receiver<bool>) {
    let _ = shutdown.wait_for(|stopping| *stopping).await;
}

pub(super) enum Command {
    Prompt(Vec<Value>, bool, Reply<TurnResult>),
    Configure(String, Value, Reply<()>),
    Mode(String, Reply<()>),
    Cancel(Reply<()>),
    Decide(String, Option<(Id, HumanAnswer)>, bool, Reply<()>),
}

enum Pending {
    Prompt(Reply<TurnResult>),
    Steer(Reply<TurnResult>),
    Configure(Reply<()>, Instant),
    Mode(String, Reply<()>, Instant),
}

struct Decision {
    rpc_id: Value,
    request: DecisionRequest,
}

pub(super) struct Driver<R, W> {
    wire: Wire<R, W>,
    info: watch::Sender<SessionInfo>,
    events: mpsc::Sender<SessionEvent>,
    authority: Arc<dyn SessionAuthority>,
    generation: String,
    worktree: Option<PathBuf>,
    calls: HashMap<String, Pending>,
    decisions: HashMap<String, Decision>,
    turn: Option<String>,
    cancelling: Option<Instant>,
    cancel_waiters: Vec<Reply<()>>,
}
impl<R: AsyncRead + Unpin, W: AsyncWrite + Unpin> Driver<R, W> {
    pub(super) fn new(
        wire: Wire<R, W>,
        info: watch::Sender<SessionInfo>,
        events: mpsc::Sender<SessionEvent>,
        authority: Arc<dyn SessionAuthority>,
        generation: String,
        worktree: Option<PathBuf>,
    ) -> Self {
        Self {
            wire,
            info,
            events,
            authority,
            generation,
            worktree,
            calls: HashMap::new(),
            decisions: HashMap::new(),
            turn: None,
            cancelling: None,
            cancel_waiters: Vec::new(),
        }
    }

    fn current(&self) -> bool {
        self.authority.current_generation().as_deref() == Some(&self.generation)
    }
    fn session_id(&self) -> String {
        self.info.borrow().id.clone()
    }

    pub(super) async fn run(
        mut self,
        mut monitor: Monitor,
        mut commands: mpsc::Receiver<Command>,
        mut shutdown: watch::Receiver<bool>,
        replay: Vec<Value>,
    ) -> Result<(), RuntimeFault> {
        let mut tick = tokio::time::interval(Duration::from_millis(200));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut close_acknowledged = false;
        let operation = async {
            let mut closing = tokio::select! {
                biased;
                () = monitor.exited() => return Err(RuntimeFault::Disconnected),
                () = closing_requested(&mut shutdown) => true,
                result = tokio::time::timeout(Duration::from_secs(5), self.replay(replay)) => {
                    result.map_err(|_| RuntimeFault::EventDeliveryFailed)??;
                    false
                }
            };
            loop {
                if !self.current() {
                    return Err(RuntimeFault::StaleScope);
                }
                if closing && self.turn.is_none() && self.calls.is_empty() {
                    close_acknowledged = monitor
                        .while_running(self.close_wire(), RuntimeFault::SessionClosureUnresolved)
                        .await?;
                    return Ok(());
                }
                tokio::select! {
                    () = monitor.exited() => return Err(RuntimeFault::Disconnected),
                    () = closing_requested(&mut shutdown), if !closing => {
                        closing = true;
                        if self.turn.is_some() {
                            self.cancel_turn().await?;
                        }
                    }
                    _ = tick.tick() => self.check_deadlines().await?,
                    command = commands.recv(), if !closing => match command {
                        None => {
                            closing = true;
                            if self.turn.is_some() {
                                self.cancel_turn().await?;
                            }
                        }
                        Some(command) => {
                            // An approval can arrive after the root died while a descendant
                            // still owns its pipes. Recheck before passing any host command.
                            monitor.while_running(async { Ok(()) }, RuntimeFault::Disconnected).await?;
                            self.command(command).await?;
                        }
                    },
                    incoming = self.wire.read() => {
                        // A buffered frame may outlive its root process or activation.
                        let frame = monitor.while_running(async { incoming }, RuntimeFault::Disconnected).await?;
                        if !self.current() {
                            return Err(RuntimeFault::StaleScope);
                        }
                        self.frame(frame).await?;
                    }
                }
            }
        }.await;
        // Fail pending futures with an explicit effect outcome before dropping
        // their senders. No prompt or decision is automatically replayed.
        let mut cause = operation.err();
        if self.turn.is_some() {
            cause = Some(match cause {
                None | Some(RuntimeFault::TurnUnresolved) => RuntimeFault::TurnUnresolved,
                Some(fault) => RuntimeFault::TurnInterrupted {
                    cause: Box::new(fault),
                },
            });
        }
        let cleanup = monitor.finish_close(cause, close_acknowledged);
        drop(self.wire);
        let result = cleanup.await;
        let fault = result
            .as_ref()
            .err()
            .cloned()
            .unwrap_or(RuntimeFault::Disconnected);
        for (_, call) in self.calls {
            match call {
                Pending::Prompt(reply) | Pending::Steer(reply) => {
                    let _ = reply.send(Err(fault.clone()));
                }
                Pending::Configure(reply, _) | Pending::Mode(_, reply, _) => {
                    let _ = reply.send(Err(fault.clone()));
                }
            }
        }
        for reply in self.cancel_waiters {
            let _ = reply.send(Err(fault.clone()));
        }
        for (ticket, _) in self.decisions {
            let _ = self
                .events
                .try_send(SessionEvent::DecisionCancelled(ticket));
        }
        result
    }

    async fn replay(&mut self, updates: Vec<Value>) -> Result<(), RuntimeFault> {
        for update in updates {
            let permit = self
                .events
                .reserve()
                .await
                .map_err(|_| RuntimeFault::EventDeliveryFailed)?;
            if !self.current() {
                return Err(RuntimeFault::StaleScope);
            }
            if self.info.borrow().personal_access == PersonalAccess::VerifiedPersonalCache
                && !self.authority.has_verified_personal_cache(&self.generation)
            {
                return Err(RuntimeFault::PersonalAccountUnverified);
            }
            permit.send(SessionEvent::Update(update));
        }
        Ok(())
    }

    fn prompt_abandoned(&self) -> bool {
        self.calls.values().any(|call| {
            matches!(call, Pending::Prompt(reply) | Pending::Steer(reply) if reply.is_closed())
        })
    }

    async fn check_deadlines(&mut self) -> Result<(), RuntimeFault> {
        if self.cancelling.is_none() && self.prompt_abandoned() {
            self.cancel_turn().await?;
        }
        let now = Instant::now();
        let expired_request = self.calls.values().any(|call| {
            matches!(call,
            Pending::Configure(_,deadline) | Pending::Mode(_,_,deadline) if *deadline <= now)
        });
        if self.cancelling.is_some_and(|deadline| deadline <= now) || expired_request {
            Err(RuntimeFault::Deadline)
        } else {
            Ok(())
        }
    }

    async fn close_wire(&mut self) -> Result<bool, RuntimeFault> {
        if self.info.borrow().capabilities["sessionCapabilities"]["close"].is_object() {
            let params = json!({"sessionId":self.session_id()});
            let id = self.wire.request("session/close", params).await?;
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let frame = self.wire.read().await?;
                    if frame["id"].as_str() == Some(&id) && frame.get("method").is_none() {
                        return response(frame, &id).and_then(|v| {
                            if v.is_object() {
                                Ok(())
                            } else {
                                Err(RuntimeFault::InvalidFrame)
                            }
                        });
                    }
                    if frame.get("method").is_some() && frame.get("id").is_some() {
                        match frame["method"].as_str() {
                            Some(
                                method @ ("session/request_permission" | "elicitation/create"),
                            ) => {
                                self.wire.answer(&frame["id"], cancelled(method)).await?;
                            }
                            _ => self.wire.reject(&frame["id"], -32601).await?,
                        }
                    }
                }
            })
            .await
            .map_err(|_| RuntimeFault::SessionClosureUnresolved)?
            .map_err(|_| RuntimeFault::SessionClosureUnresolved)?;
            return Ok(true);
        }
        Ok(false)
    }

    async fn command(&mut self, command: Command) -> Result<(), RuntimeFault> {
        if !self.current() {
            return Err(RuntimeFault::StaleScope);
        }
        match command {
            Command::Prompt(content, steer, reply) => {
                if reply.is_closed() {
                    return Ok(());
                }
                let access = self.info.borrow().personal_access;
                if access == PersonalAccess::UnreportedCache
                    || (access == PersonalAccess::VerifiedPersonalCache
                        && !self.authority.has_verified_personal_cache(&self.generation))
                {
                    let _ = reply.send(Err(RuntimeFault::PersonalAccountUnverified));
                    return Ok(());
                }
                let awaiting_steer = self.calls.values().any(|c| matches!(c, Pending::Steer(_)));
                let ok = self.cancelling.is_none()
                    && !awaiting_steer
                    && self.turn.is_some() == steer
                    && self.calls.len() < 16
                    && valid_prompt(&content, &self.info.borrow().capabilities);
                if !ok {
                    let _ = reply.send(Err(RuntimeFault::InvalidInput));
                    return Ok(());
                }
                if steer && !self.decisions.is_empty() {
                    let _ = reply.send(Err(RuntimeFault::SteeringNeedsDecision));
                    return Ok(());
                }
                let advertised =
                    {
                        use devworks_core::services::sessions::hosted::chat_slash_command;
                        let text = content
                            .iter()
                            .find(|block| block["type"] == "text")
                            .and_then(|block| block["text"].as_str())
                            .unwrap_or_default();
                        match chat_slash_command(text) {
                            Ok(None) => true,
                            Ok(Some(command)) => {
                                self.info.borrow().hosted_commands.as_ref().is_some_and(
                                    |commands| commands.iter().any(|offered| offered == command),
                                )
                            }
                            Err(_) => false,
                        }
                    };
                if !advertised {
                    let _ = reply.send(Err(RuntimeFault::CommandUnavailable));
                    return Ok(());
                }
                let session_id = self.session_id();
                let funding_fault = match self
                    .authority
                    .subscription_access(&self.generation, &session_id)
                {
                    SubscriptionAccess::QuotaLimited => Some(RuntimeFault::QuotaLimited),
                    SubscriptionAccess::Unverified => Some(RuntimeFault::SubscriptionUnverified),
                    SubscriptionAccess::VerifiedPaidPlan
                        if !self.info.borrow().reports_models() =>
                    {
                        Some(RuntimeFault::ModelsUnavailable)
                    }
                    SubscriptionAccess::VerifiedPaidPlan => None,
                };
                if let Some(fault) = funding_fault {
                    let _ = reply.send(Err(fault));
                    return Ok(());
                }
                if let Some(worktree) = self.worktree.clone() {
                    let safe = tokio::task::spawn_blocking(move || {
                        crate::process::antigravity::workspace_allows_hosted_launch(&worktree)
                    })
                    .await
                    .unwrap_or(false);
                    if !safe {
                        let _ = reply.send(Err(RuntimeFault::WorkspaceCustomization));
                        return Err(RuntimeFault::WorkspaceCustomization);
                    }
                }
                let authority = self.authority.clone();
                let generation = self.generation.clone();
                if !tokio::task::spawn_blocking(move || authority.authorize_prompt(&generation))
                    .await
                    .unwrap_or(false)
                {
                    let _ = reply.send(Err(RuntimeFault::StaleScope));
                    return Err(RuntimeFault::StaleScope);
                }
                let params = json!({"sessionId":session_id,"prompt":content});
                if reply.is_closed() {
                    return Ok(());
                }
                if !self.current() {
                    let _ = reply.send(Err(RuntimeFault::StaleScope));
                    return Err(RuntimeFault::StaleScope);
                }
                let id = match self.wire.request("session/prompt", params).await {
                    Ok(id) => id,
                    Err(RuntimeFault::InvalidInput) => {
                        let _ = reply.send(Err(RuntimeFault::InvalidInput));
                        return Ok(());
                    }
                    Err(_) => {
                        let _ = reply.send(Err(RuntimeFault::TurnUnresolved));
                        return Err(RuntimeFault::TurnUnresolved);
                    }
                };
                if steer {
                    self.calls.insert(id, Pending::Steer(reply));
                } else {
                    self.turn = Some(id.clone());
                    self.calls.insert(id, Pending::Prompt(reply));
                }
            }
            Command::Configure(config, value, reply) => {
                if !self.info.borrow().allows_option(&config, &value) || self.calls.len() >= 16 {
                    let _ = reply.send(Err(RuntimeFault::InvalidInput));
                    return Ok(());
                }
                let mut params =
                    json!({"sessionId":self.session_id(),"configId":config,"value":value});
                if value.is_boolean() {
                    params["type"] = json!("boolean");
                }
                let id = self
                    .wire
                    .request("session/set_config_option", params)
                    .await?;
                self.calls.insert(
                    id,
                    Pending::Configure(reply, Instant::now() + Duration::from_secs(20)),
                );
            }
            Command::Mode(mode, reply) => {
                let valid = hosted_mode(&mode)
                    && self
                        .info
                        .borrow()
                        .modes
                        .as_ref()
                        .and_then(|m| m["availableModes"].as_array())
                        .is_some_and(|modes| modes.iter().any(|m| m["id"] == mode));
                if !valid || self.calls.len() >= 16 {
                    let _ = reply.send(Err(RuntimeFault::InvalidInput));
                    return Ok(());
                }
                let id = self
                    .wire
                    .request(
                        "session/set_mode",
                        json!({"sessionId":self.session_id(),"modeId":mode}),
                    )
                    .await?;
                self.calls.insert(
                    id,
                    Pending::Mode(mode, reply, Instant::now() + Duration::from_secs(20)),
                );
            }
            Command::Cancel(reply) => {
                if self.turn.is_none() {
                    let _ = reply.send(Ok(()));
                    return Ok(());
                }
                if self.cancel_waiters.len() >= 16 {
                    let _ = reply.send(Err(RuntimeFault::Busy));
                    return Ok(());
                }
                self.cancel_waiters.push(reply);
                self.cancel_turn().await?;
            }
            Command::Decide(ticket, answer, reject, reply) => {
                if self.prompt_abandoned() {
                    let _ = reply.send(Err(RuntimeFault::StaleScope));
                    return self.cancel_turn().await;
                }
                let Some(decision) = self.decisions.get(&ticket) else {
                    let _ = reply.send(Err(RuntimeFault::DecisionWithdrawn));
                    return Ok(());
                };
                let result = match &answer {
                    Some((receipt, answer)) => {
                        let Some(value) = decision_result(&decision.request, answer) else {
                            let _ = reply.send(Err(RuntimeFault::InvalidInput));
                            return Ok(());
                        };
                        if self.cancelling.is_some() {
                            let _ = reply.send(Err(RuntimeFault::StaleScope));
                            return Ok(());
                        }
                        let authority = self.authority.clone();
                        let request = decision.request.clone();
                        let receipt = receipt.clone();
                        let answer = answer.clone();
                        if !tokio::task::spawn_blocking(move || {
                            authority.consume_human_decision(&receipt, &request, &answer)
                        })
                        .await
                        .unwrap_or(false)
                        {
                            let _ = reply.send(Err(RuntimeFault::StaleScope));
                            return Ok(());
                        }
                        value
                    }
                    None if reject && decision.request.method == "session/request_permission" => {
                        rejected_permission(&decision.request.params)
                    }
                    None => cancelled(&decision.request.method),
                };
                if !self.current() {
                    return Err(RuntimeFault::StaleScope);
                }
                // The human receipt check may have raced abandonment on another executor.
                if self.prompt_abandoned() {
                    let _ = reply.send(Err(RuntimeFault::StaleScope));
                    return self.cancel_turn().await;
                }
                let decision = self.decisions.remove(&ticket).expect("pending decision");
                self.wire.answer(&decision.rpc_id, result).await?;
                let _ = reply.send(Ok(()));
            }
        }
        Ok(())
    }

    async fn cancel_turn(&mut self) -> Result<(), RuntimeFault> {
        if self.cancelling.is_none() {
            self.cancelling = Some(Instant::now() + Duration::from_secs(5));
            self.send_cancel().await?;
        }
        self.cancel_decisions().await
    }

    async fn send_cancel(&mut self) -> Result<(), RuntimeFault> {
        self.wire
            .send(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":self.session_id()}}))
            .await
    }

    async fn cancel_decisions(&mut self) -> Result<(), RuntimeFault> {
        let mut delivered = Ok(());
        for (ticket, decision) in std::mem::take(&mut self.decisions) {
            self.wire
                .answer(&decision.rpc_id, cancelled(&decision.request.method))
                .await?;
            if self
                .events
                .try_send(SessionEvent::DecisionCancelled(ticket))
                .is_err()
            {
                delivered = Err(RuntimeFault::EventDeliveryFailed);
            }
        }
        delivered
    }

    async fn frame(&mut self, frame: Value) -> Result<(), RuntimeFault> {
        if let Some(method) = frame.get("method") {
            if frame.get("result").is_some() || frame.get("error").is_some() {
                return Err(RuntimeFault::InvalidFrame);
            }
            let method = method.as_str().ok_or(RuntimeFault::InvalidFrame)?;
            let params = &frame["params"];
            if let Some(id) = frame.get("id") {
                if !matches!(id, Value::String(s) if identifier(s)) && id.as_i64().is_none() {
                    return Err(RuntimeFault::InvalidFrame);
                }
                let known = matches!(method, "session/request_permission" | "elicitation/create");
                if !known {
                    return self.wire.reject(id, -32601).await;
                }
                if self.turn.is_none()
                    || self.cancelling.is_some()
                    || params["sessionId"].as_str() != Some(&self.session_id())
                {
                    return self.wire.answer(id, cancelled(method)).await;
                }
                if self.decisions.values().any(|d| d.rpc_id == *id) {
                    return Err(RuntimeFault::InvalidFrame);
                }
                if self.decisions.len() >= 32 || !valid_decision(method, params) {
                    return self.wire.reject(id, -32602).await;
                }
                if method == "session/request_permission" && !sandboxed_tool(&params["toolCall"]) {
                    // The personal CLI can request an unsandboxed retry even
                    // with a deny rule in its profile. Never present it as an
                    // approvable operation in a DevWorks-hosted turn.
                    return self.wire.answer(id, rejected_permission(params)).await;
                }
                let ticket = nonce()?;
                let request = DecisionRequest {
                    ticket: ticket.clone(),
                    generation: self.generation.clone(),
                    session_id: self.session_id(),
                    turn_id: self.turn.clone().expect("active turn"),
                    method: method.to_owned(),
                    params: params.clone(),
                };
                self.events
                    .send_timeout(
                        SessionEvent::Decision(request.clone()),
                        Duration::from_secs(5),
                    )
                    .await
                    .map_err(|_| RuntimeFault::EventDeliveryFailed)?;
                self.decisions.insert(
                    ticket,
                    Decision {
                        rpc_id: id.clone(),
                        request,
                    },
                );
            } else if method == "session/update"
                && params["sessionId"].as_str() == Some(&self.session_id())
            {
                let update = &params["update"];
                let kind = update["sessionUpdate"]
                    .as_str()
                    .ok_or(RuntimeFault::InvalidFrame)?;
                if matches!(
                    kind,
                    "config_option_update" | "current_mode_update" | "available_commands_update"
                ) {
                    let mut info = self.info.borrow().clone();
                    info.apply_update(update)?;
                    self.info.send_replace(info);
                } else if self.turn.is_none()
                    && !matches!(
                        kind,
                        "available_commands_update" | "session_info_update" | "usage_update"
                    )
                {
                    // A late content or tool update belongs to the settled turn.
                    return Ok(());
                }
                self.events
                    .send_timeout(SessionEvent::Update(update.clone()), Duration::from_secs(5))
                    .await
                    .map_err(|_| RuntimeFault::EventDeliveryFailed)?;
            }
            return Ok(());
        }
        let id = frame["id"]
            .as_str()
            .ok_or(RuntimeFault::InvalidFrame)?
            .to_owned();
        let call = self.calls.remove(&id).ok_or(RuntimeFault::InvalidFrame)?;
        // A decision can become pending on the provider before its callback reaches us.
        // Recognize only the qualified Antigravity refusal for this supplemental RPC.
        let steering_needs_decision = matches!(&call, Pending::Steer(_))
            && frame["error"]["message"].as_str().is_some_and(|message| {
                message
                    .strip_prefix("Can't add this prompt to session ")
                    .and_then(|rest| rest.strip_prefix(self.info.borrow().id.as_str()))
                    .is_some_and(|reason| {
                        reason.starts_with(
                            ": the running prompt is waiting for a permission or question answer;",
                        )
                    })
            });
        let result = match response(frame, &id) {
            Err(RuntimeFault::ProviderError(-32603)) if steering_needs_decision => {
                Err(RuntimeFault::SteeringNeedsDecision)
            }
            other => other,
        };
        match call {
            Pending::Configure(reply, _) => {
                let changed = result.and_then(|r| {
                    r["configOptions"]
                        .as_array()
                        .cloned()
                        .ok_or(RuntimeFault::InvalidFrame)
                });
                let _ = reply.send(changed.map(|options| {
                    self.info
                        .send_modify(|info| info.update_config_options(options))
                }));
            }
            Pending::Mode(mode, reply, _) => {
                let _ = reply.send(result.map(|_| {
                    self.info.send_modify(|info| {
                        if let Some(m) = &mut info.modes {
                            m["currentModeId"] = json!(mode);
                        }
                    })
                }));
            }
            Pending::Prompt(reply) | Pending::Steer(reply) => {
                let outcome = result.and_then(|v| {
                    Ok(TurnResult {
                        stop: TurnStop::parse(&v)?,
                        usage: v.get("usage").cloned(),
                    })
                });
                if matches!(
                    outcome,
                    Err(RuntimeFault::TurnUnresolved | RuntimeFault::InvalidFrame)
                ) {
                    let _ = reply.send(Err(RuntimeFault::TurnUnresolved));
                    return Err(RuntimeFault::TurnUnresolved);
                }
                let cancelled = outcome
                    .as_ref()
                    .is_ok_and(|r| r.stop == TurnStop::Cancelled);
                // A supplemental prompt can be a new turn in the same session
                // if it reached Antigravity after the original completed.
                let active = self.turn.as_deref() == Some(&id);
                if active {
                    self.cancel_decisions().await?;
                    self.turn = self.calls.iter().find_map(|(id, call)| {
                        matches!(call, Pending::Steer(_)).then(|| id.clone())
                    });
                    if self.turn.is_some() && self.cancelling.is_some() {
                        // Cover a follow-up that became active after the first cancel.
                        // Keep the original cancellation deadline.
                        self.send_cancel().await?;
                    }
                }
                let _ = reply.send(outcome);
                if active && self.turn.is_none() {
                    self.cancelling = None;
                    for waiter in self.cancel_waiters.drain(..) {
                        let _ = waiter.send(if cancelled {
                            Ok(())
                        } else {
                            Err(RuntimeFault::CancellationUnconfirmed)
                        });
                    }
                }
            }
        }
        Ok(())
    }
}

fn cancelled(method: &str) -> Value {
    if method == "session/request_permission" {
        json!({"outcome":{"outcome":"cancelled"}})
    } else {
        json!({"action":"cancel"})
    }
}
fn sandboxed_tool(tool: &Value) -> bool {
    let bypass = |input: &Value| {
        input
            .get("BypassSandbox")
            .is_some_and(|value| value != &Value::Bool(false))
    };
    let args = &tool["args"];
    let raw = &tool["rawInput"];
    if bypass(args) || bypass(raw) {
        return false;
    }
    if tool["kind"] == "execute" || tool["name"] == "run_command" {
        return tool["name"] == "run_command"
            && tool["kind"] == "execute"
            && args == raw
            && args["CommandLine"]
                .as_str()
                .is_some_and(|line| !line.trim().is_empty());
    }
    true
}

fn rejected_permission(params: &Value) -> Value {
    let reject = params["options"].as_array().and_then(|choices| {
        choices
            .iter()
            .find(|option| option["kind"] == "reject_once")
    });
    match reject {
        Some(option) => json!({"outcome":{"outcome":"selected","optionId":option["optionId"]}}),
        None => cancelled("session/request_permission"),
    }
}

fn valid_decision(method: &str, p: &Value) -> bool {
    if method == "session/request_permission" {
        let Some(options) = p["options"].as_array() else {
            return false;
        };
        let mut ids = std::collections::HashSet::new();
        return p["toolCall"]["toolCallId"].as_str().is_some_and(identifier)
            && !options.is_empty()
            && options.len() <= 32
            && options.iter().all(|v| {
                v["optionId"]
                    .as_str()
                    .is_some_and(|id| identifier(id) && ids.insert(id))
                    && v["name"].is_string()
                    && matches!(
                        v["kind"].as_str(),
                        Some("allow_once" | "reject_once" | "allow_always" | "reject_always")
                    )
            });
    }
    p["mode"] == "form" && p["message"].is_string() && safe_form(&p["requestedSchema"])
}
fn safe_form(s: &Value) -> bool {
    let Some(props) = s["properties"].as_object() else {
        return false;
    };
    if s["type"] != "object" || props.len() > 64 {
        return false;
    }
    // ACP forms are flat. Never pass a remote $ref, embedded schema, or an
    // arbitrary expression to a validator on the protocol thread.
    fn property(value: &Value, depth: u8) -> bool {
        if depth > 3 {
            return false;
        }
        value.as_object().is_some_and(|obj| {
            obj.iter().all(|(key, value)| match key.as_str() {
                "items" => property(value, depth + 1),
                "anyOf" | "oneOf" => value.as_array().is_some_and(|choices| {
                    !choices.is_empty()
                        && choices.len() <= 128
                        && choices.iter().all(|c| property(c, depth + 1))
                }),
                "enum" | "enumNames" => value.as_array().is_some_and(|choices| {
                    choices.len() <= 128 && choices.iter().all(|c| !c.is_array() && !c.is_object())
                }),
                "default" => {
                    !value.is_object()
                        && value
                            .as_array()
                            .is_none_or(|v| v.iter().all(Value::is_string))
                }
                "type" => matches!(
                    value.as_str(),
                    Some("string" | "boolean" | "number" | "integer" | "array")
                ),
                "format" => matches!(value.as_str(), Some("date" | "date-time" | "email" | "uri")),
                "title" | "description" => value.is_string(),
                "const" => !value.is_object() && !value.is_array(),
                "uniqueItems" => value.is_boolean(),
                "minimum" | "maximum" | "minLength" | "maxLength" | "minItems" | "maxItems" => {
                    value.is_number()
                }
                _ => false,
            })
        })
    }
    s.as_object().is_some_and(|obj| {
        obj.keys().all(|k| {
            matches!(
                k.as_str(),
                "type"
                    | "properties"
                    | "required"
                    | "title"
                    | "description"
                    | "additionalProperties"
            )
        })
    }) && s.get("additionalProperties").is_none_or(|v| v.is_boolean())
        && props.values().all(|field| property(field, 0))
        && s.get("required").is_none_or(|v| {
            v.as_array().is_some_and(|a| {
                a.iter()
                    .all(|k| k.as_str().is_some_and(|k| props.contains_key(k)))
            })
        })
}
fn decision_result(request: &DecisionRequest, answer: &HumanAnswer) -> Option<Value> {
    if request.method == "session/request_permission" {
        let HumanAnswer::Permission { option_id } = answer else {
            return matches!(answer, HumanAnswer::Decline).then(|| cancelled(&request.method));
        };
        request.params["options"].as_array()?.iter().find(|v| {
            v["optionId"] == *option_id
                && matches!(v["kind"].as_str(), Some("allow_once" | "reject_once"))
        })?;
        return Some(json!({"outcome":{"outcome":"selected","optionId":option_id}}));
    }
    match answer {
        HumanAnswer::Decline => Some(json!({"action":"decline"})),
        HumanAnswer::Form { values } => {
            let schema = &request.params["requestedSchema"];
            let fields = schema["properties"].as_object()?;
            let values_map = values.as_object()?;
            if values_map.keys().any(|k| !fields.contains_key(k))
                || !jsonschema::validator_for(schema).ok()?.is_valid(values)
            {
                return None;
            }
            Some(json!({"action":"accept","content":values}))
        }
        _ => None,
    }
}

fn valid_prompt(blocks: &[Value], caps: &Value) -> bool {
    !blocks.is_empty()
        && blocks.len() <= 128
        && blocks.iter().all(|b| match b["type"].as_str() {
            Some("text") => b["text"].is_string(),
            Some("image") => {
                caps["promptCapabilities"]["image"] == true
                    && b["data"].is_string()
                    && b["mimeType"].is_string()
            }
            Some("audio") => {
                caps["promptCapabilities"]["audio"] == true
                    && b["data"].is_string()
                    && b["mimeType"].is_string()
            }
            Some("resource") => {
                caps["promptCapabilities"]["embeddedContext"] == true
                    && b["resource"]["uri"].is_string()
                    && (b["resource"]["text"].is_string() || b["resource"]["blob"].is_string())
            }
            Some("resource_link") => b["uri"].is_string() && b["name"].is_string(),
            _ => false,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, BufReader};

    struct Authority;
    impl SessionAuthority for Authority {
        fn current_generation(&self) -> Option<String> {
            Some("generation".into())
        }
        fn resume_binding(&self) -> Option<String> {
            None
        }
        fn subscription_access(&self, generation: &str, session_id: &str) -> SubscriptionAccess {
            if generation == "generation" && session_id == "s" {
                SubscriptionAccess::VerifiedPaidPlan
            } else {
                SubscriptionAccess::Unverified
            }
        }
        fn consume_human_decision(
            &self,
            receipt: &Id,
            request: &DecisionRequest,
            _: &HumanAnswer,
        ) -> bool {
            receipt.as_str() == "human"
                && request.generation == "generation"
                && request.session_id == "s"
                && request.params["toolCall"]["toolCallId"] == "edit-1"
        }
    }

    fn personal_session() -> SessionInfo {
        let mut info = SessionInfo::new(
            "s".into(),
            "1".into(),
            json!({}),
            &json!({"models":{"availableModels":[{"modelId":"gemini-fixture"}]}}),
        )
        .unwrap();
        info.personal_access = PersonalAccess::ExplicitPersonalSignIn;
        info
    }

    #[tokio::test]
    async fn unsandboxed_or_ambiguous_terminal_attempts_are_denied_before_human_review() {
        let (client, server) = tokio::io::duplex(8192);
        let (cr, cw) = tokio::io::split(client);
        let (sr, _sw) = tokio::io::split(server);
        let mut lines = BufReader::new(sr).lines();
        let (events, mut feed) = mpsc::channel(8);
        let (info, _) = watch::channel(personal_session());
        let mut driver = Driver::new(
            Wire::new(cr, cw),
            info,
            events,
            Arc::new(Authority),
            "generation".into(),
            None,
        );
        let (reply, _outcome) = oneshot::channel();
        driver
            .command(Command::Prompt(
                vec![json!({"type":"text", "text":"fixture"})],
                false,
                reply,
            ))
            .await
            .unwrap();
        lines.next_line().await.unwrap().unwrap();
        let request = |id, args: Value, raw: Value| {
            json!({
                "jsonrpc":"2.0", "id":id, "method":"session/request_permission", "params":{
                    "sessionId":"s", "toolCall":{"toolCallId":id,"name":"run_command","kind":"execute","args":args,"rawInput":raw},
                    "options":[{"kind":"allow_once","optionId":"a","name":"Allow"},{"kind":"reject_once","optionId":"r","name":"Deny"}]
                }
            })
        };
        let expected = json!({"CommandLine":"/bin/pwd", "BypassSandbox":false});
        let bypass = json!({"CommandLine":"/bin/pwd", "BypassSandbox":true});
        let malformed = json!({"CommandLine":"/bin/pwd", "BypassSandbox":"false"});
        for (id, args, raw) in [
            ("bypass", bypass.clone(), bypass),
            (
                "mismatch",
                expected.clone(),
                json!({"CommandLine":"/bin/echo"}),
            ),
            ("malformed", malformed.clone(), malformed),
        ] {
            driver.frame(request(id, args, raw)).await.unwrap();
            let reply: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(reply["id"], id);
            assert_eq!(reply["result"]["outcome"]["optionId"], "r");
            assert!(feed.try_recv().is_err());
        }
        driver
            .frame(request("sandbox", expected.clone(), expected))
            .await
            .unwrap();
        let Some(SessionEvent::Decision(decision)) = feed.recv().await else {
            panic!("missing permission")
        };
        assert_eq!(decision.params["toolCall"]["toolCallId"], "sandbox");
    }

    #[tokio::test]
    async fn stream_tool_approval_must_match_ticket_choice_and_current_human_receipt() {
        let (client, server) = tokio::io::duplex(8192);
        let (cr, cw) = tokio::io::split(client);
        let (sr, _sw) = tokio::io::split(server);
        let mut lines = BufReader::new(sr).lines();
        let (events, mut feed) = mpsc::channel(8);
        let (info, _) = watch::channel(personal_session());
        let mut d = Driver::new(
            Wire::new(cr, cw),
            info,
            events,
            Arc::new(Authority),
            "generation".into(),
            None,
        );
        let (reply, outcome) = oneshot::channel();
        d.command(Command::Prompt(
            vec![json!({"type":"text","text":"fixture"})],
            false,
            reply,
        ))
        .await
        .unwrap();
        let sent = tokio::time::timeout(Duration::from_secs(1), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let sent: Value = serde_json::from_str(&sent).unwrap();
        d.frame(json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"reply"}}}})).await.unwrap();
        assert!(
            matches!(feed.recv().await,Some(SessionEvent::Update(v)) if v["content"]["text"]=="reply")
        );
        d.frame(json!({"jsonrpc":"2.0","id":"p","method":"session/request_permission","params":{
            "sessionId":"s","toolCall":{"toolCallId":"edit-1"},"options":[{"kind":"allow_once","optionId":"a","name":"Allow"},
            {"kind":"allow_always","optionId":"always","name":"Always"}]}})).await.unwrap();
        let Some(SessionEvent::Decision(p)) = feed.recv().await else {
            panic!("missing permission")
        };
        for (ticket, receipt, option, expected) in [
            (
                "expired",
                "human",
                "a",
                Err(RuntimeFault::DecisionWithdrawn),
            ),
            (&p.ticket, "unknown", "a", Err(RuntimeFault::StaleScope)),
            (
                &p.ticket,
                "human",
                "always",
                Err(RuntimeFault::InvalidInput),
            ),
            (&p.ticket, "human", "a", Ok(())),
            (
                &p.ticket,
                "human",
                "a",
                Err(RuntimeFault::DecisionWithdrawn),
            ),
        ] {
            let (tx, rx) = oneshot::channel();
            d.command(Command::Decide(
                ticket.into(),
                Some((
                    Id::new(receipt).unwrap(),
                    HumanAnswer::Permission {
                        option_id: option.into(),
                    },
                )),
                false,
                tx,
            ))
            .await
            .unwrap();
            assert_eq!(rx.await.unwrap(), expected);
        }
        let accepted: Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(
            accepted,
            json!({"jsonrpc":"2.0","id":"p","result":{"outcome":{"outcome":"selected","optionId":"a"}}})
        );
        d.frame(json!({"jsonrpc":"2.0","id":sent["id"],"result":{"stopReason":"end_turn"}}))
            .await
            .unwrap();
        assert_eq!(
            outcome.await.unwrap().unwrap(),
            TurnResult {
                stop: TurnStop::EndTurn,
                usage: None
            }
        );
        d.frame(json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"late"}}}})).await.unwrap();
        assert!(feed.try_recv().is_err());

        let (reply, abandoned) = oneshot::channel();
        d.command(Command::Prompt(
            vec![json!({"type":"text","text":"abandon"})],
            false,
            reply,
        ))
        .await
        .unwrap();
        let _sent = lines.next_line().await.unwrap().unwrap();
        d.frame(json!({"jsonrpc":"2.0","id":"abandoned","method":"session/request_permission","params":{
            "sessionId":"s","toolCall":{"toolCallId":"edit-1"},"options":[{"kind":"allow_once","optionId":"a","name":"Allow"}]}})).await.unwrap();
        let Some(SessionEvent::Decision(pending)) = feed.recv().await else {
            panic!("missing second permission")
        };
        drop(abandoned);
        // Deliberately do not run the deadline tick between abandonment and decision.
        let (reply, answer) = oneshot::channel();
        d.command(Command::Decide(
            pending.ticket,
            Some((
                Id::new("human").unwrap(),
                HumanAnswer::Permission {
                    option_id: "a".into(),
                },
            )),
            false,
            reply,
        ))
        .await
        .unwrap();
        assert_eq!(answer.await.unwrap(), Err(RuntimeFault::StaleScope));
        let cancel: Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        let permission: Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(cancel["method"], "session/cancel");
        assert_eq!(permission["result"]["outcome"]["outcome"], "cancelled");
    }

    #[tokio::test]
    async fn steering_preserves_stream_and_assigns_permissions_to_the_remaining_prompt() {
        tokio::time::timeout(Duration::from_secs(3), async {
            for original_first in [false, true] {
                let (client, server) = tokio::io::duplex(8192);
                let (cr, cw) = tokio::io::split(client);
                let (sr, _sw) = tokio::io::split(server);
                let mut lines = BufReader::new(sr).lines();
                let (events, mut feed) = mpsc::channel(8);
                let (info, _) = watch::channel(personal_session());
                let mut d = Driver::new(
                    Wire::new(cr, cw),
                    info,
                    events,
                    Arc::new(Authority),
                    "generation".into(),
                    None,
                );
                let (prompt_tx, prompt_rx) = oneshot::channel();
                d.command(Command::Prompt(
                    vec![json!({"type":"text","text":"original"})],
                    false,
                    prompt_tx,
                ))
                .await
                .unwrap();
                let prompt: Value =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                let permission_frame = |id| {
                    json!({"jsonrpc":"2.0","id":id,"method":"session/request_permission","params":{
                        "sessionId":"s","toolCall":{"toolCallId":"edit-1"},
                        "options":[{"kind":"allow_once","optionId":"a","name":"Allow"}]
                    }})
                };
                let (steer_tx, steer_rx) = oneshot::channel();
                d.command(Command::Prompt(
                    vec![json!({"type":"text","text":"steer"})],
                    true,
                    steer_tx,
                ))
                .await
                .unwrap();
                let steer: Value =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                assert_eq!(steer["params"]["sessionId"], prompt["params"]["sessionId"]);
                d.frame(permission_frame("first-permission")).await.unwrap();
                let Some(SessionEvent::Decision(first_permission)) = feed.recv().await else {
                    panic!("missing original permission");
                };
                assert_eq!(first_permission.turn_id, prompt["id"]);
                let (duplicate, mut duplicate_result) = oneshot::channel();
                d.command(Command::Prompt(
                    vec![json!({"type":"text","text":"another steering request"})],
                    true,
                    duplicate,
                ))
                .await
                .unwrap();
                assert_eq!(duplicate_result.try_recv().unwrap(), Err(RuntimeFault::InvalidInput));

                let (first, second) = if original_first {
                    (&prompt, &steer)
                } else {
                    (&steer, &prompt)
                };
                let end = |req: &Value| json!({"jsonrpc":"2.0","id":req["id"],"result":{"stopReason":"end_turn"}});
                d.frame(end(first)).await.unwrap();
                assert_eq!(d.turn.as_deref(), second["id"].as_str());
                if original_first {
                    let denied: Value = serde_json::from_str(
                        &lines.next_line().await.unwrap().unwrap(),
                    )
                    .unwrap();
                    assert_eq!(denied["id"], "first-permission");
                    assert_eq!(denied["result"]["outcome"]["outcome"], "cancelled");
                    assert!(matches!(feed.recv().await, Some(SessionEvent::DecisionCancelled(ticket))
                        if ticket == first_permission.ticket));
                    let (grant_tx, grant_rx) = oneshot::channel();
                    d.command(Command::Decide(
                        first_permission.ticket,
                        Some((Id::new("human").unwrap(), HumanAnswer::Permission { option_id: "a".into() })),
                        false,
                        grant_tx,
                    ))
                    .await
                    .unwrap();
                    assert_eq!(grant_rx.await.unwrap(), Err(RuntimeFault::DecisionWithdrawn));
                } else {
                    assert_eq!(d.decisions.len(), 1, "original permission stays live");
                }
                d.frame(json!({"jsonrpc":"2.0","method":"session/update","params":{
                    "sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"remaining text"}}
                }})).await.unwrap();
                assert!(matches!(feed.recv().await, Some(SessionEvent::Update(v)) if v["content"]["text"] == "remaining text"));
                d.frame(permission_frame("second-permission")).await.unwrap();
                let Some(SessionEvent::Decision(second_permission)) = feed.recv().await else {
                    panic!("missing remaining permission");
                };
                assert_eq!(second_permission.turn_id, second["id"]);
                d.frame(end(second)).await.unwrap();
                assert!(d.turn.is_none());
                assert!(d.decisions.is_empty());
                assert_eq!(prompt_rx.await.unwrap().unwrap().stop, TurnStop::EndTurn);
                assert_eq!(steer_rx.await.unwrap().unwrap().stop, TurnStop::EndTurn);
            }
        })
        .await
        .expect("both response orders must settle");
    }

    #[tokio::test]
    async fn steering_refuses_pending_decisions_without_ending_the_original_prompt() {
        tokio::time::timeout(Duration::from_secs(3), async {
            let (client, server) = tokio::io::duplex(8192);
            let (cr, cw) = tokio::io::split(client);
            let (sr, _sw) = tokio::io::split(server);
            let mut lines = BufReader::new(sr).lines();
            let (events, mut feed) = mpsc::channel(8);
            let (info, _) = watch::channel(personal_session());
            let mut d = Driver::new(
                Wire::new(cr, cw),
                info,
                events,
                Arc::new(Authority),
                "generation".into(),
                None,
            );
            let (prompt_tx, mut prompt_rx) = oneshot::channel();
            d.command(Command::Prompt(
                vec![json!({"type":"text","text":"original"})],
                false,
                prompt_tx,
            ))
            .await
            .unwrap();
            let original: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            let reason = "the running prompt is waiting for a permission or question answer; private diagnostic";
            let matching = format!("Can't add this prompt to session s: {reason}");
            for (code, message, reported_decision) in [
                (-32603, format!("Error: {matching}"), false),
                (-32603, format!("Can't add this prompt to session s-other: {reason}"), false),
                (-32001, matching.clone(), false),
                (-32603, matching, true),
            ] {
                let (steer_tx, steer_rx) = oneshot::channel();
                d.command(Command::Prompt(
                    vec![json!({"type":"text","text":"steer"})],
                    true,
                    steer_tx,
                ))
                .await
                .unwrap();
                let steer: Value =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                if reported_decision {
                    d.frame(json!({"jsonrpc":"2.0","id":"review","method":"session/request_permission","params":{
                        "sessionId":"s","toolCall":{"toolCallId":"edit-1"},
                        "options":[{"kind":"reject_once","optionId":"r","name":"Deny"}]
                    }})).await.unwrap();
                }
                d.frame(json!({"jsonrpc":"2.0","id":steer["id"],"error":{"code":code,"message":message}}))
                    .await
                    .unwrap();
                let fault = if reported_decision {
                    RuntimeFault::SteeringNeedsDecision
                } else {
                    RuntimeFault::ProviderError(code)
                };
                assert_eq!(steer_rx.await.unwrap(), Err(fault));
                assert!(prompt_rx.try_recv().is_err());
                assert_eq!(d.turn.as_deref(), original["id"].as_str());
            }
            let Some(SessionEvent::Decision(review)) = feed.recv().await else {
                panic!("missing pending permission");
            };
            let (steer_tx, steer_rx) = oneshot::channel();
            d.command(Command::Prompt(
                vec![json!({"type":"text","text":"must not go on the wire"})],
                true,
                steer_tx,
            ))
            .await
            .unwrap();
            assert_eq!(steer_rx.await.unwrap(), Err(RuntimeFault::SteeringNeedsDecision));
            let (reject_tx, reject_rx) = oneshot::channel();
            d.command(Command::Decide(review.ticket, None, true, reject_tx))
                .await
                .unwrap();
            assert_eq!(reject_rx.await.unwrap(), Ok(()));
            let next: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(next["id"], "review", "the denied steering request never went on the wire");
            assert_eq!(next["result"]["outcome"]["optionId"], "r");
            d.frame(json!({"jsonrpc":"2.0","id":original["id"],"result":{"stopReason":"end_turn"}}))
                .await
                .unwrap();
            assert_eq!(prompt_rx.await.unwrap().unwrap().stop, TurnStop::EndTurn);
        })
        .await
        .expect("the original request must remain usable after steering refusals");
    }

    #[tokio::test]
    async fn cancellation_settles_unanswered_forms_and_requires_prompt_acknowledgement() {
        let (client, server) = tokio::io::duplex(8192);
        let (cr, cw) = tokio::io::split(client);
        let (sr, _) = tokio::io::split(server);
        let mut lines = BufReader::new(sr).lines();
        let (events, mut feed) = mpsc::channel(8);
        let (info, _) = watch::channel(personal_session());
        let mut d = Driver::new(
            Wire::new(cr, cw),
            info,
            events,
            Arc::new(Authority),
            "generation".into(),
            None,
        );
        let (tx, turn) = oneshot::channel();
        d.command(Command::Prompt(
            vec![json!({"type":"text","text":"fixture"})],
            false,
            tx,
        ))
        .await
        .unwrap();
        let sent = tokio::time::timeout(Duration::from_secs(1), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let sent: Value = serde_json::from_str(&sent).unwrap();
        let (steer_tx, steer_rx) = oneshot::channel();
        d.command(Command::Prompt(
            vec![json!({"type":"text","text":"steer"})],
            true,
            steer_tx,
        ))
        .await
        .unwrap();
        let steer: Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        d.frame(json!({"jsonrpc":"2.0","id":75,"method":"elicitation/create","params":{"sessionId":"s","mode":"form","message":"Choose a name","requestedSchema":{"type":"object","properties":{"name":{"type":"string"}},"required":["name"]}}})).await.unwrap();
        let Some(SessionEvent::Decision(p)) = feed.recv().await else {
            panic!("missing form")
        };
        assert!(
            decision_result(
                &p,
                &HumanAnswer::Form {
                    values: json!({"name":7})
                }
            )
            .is_none()
        );
        let (cancel, mut ack) = oneshot::channel();
        d.command(Command::Cancel(cancel)).await.unwrap();
        assert!(ack.try_recv().is_err());
        let notification: Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        let cancelled: Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(notification["method"], "session/cancel");
        assert_eq!(cancelled["result"], json!({"action":"cancel"}));
        assert!(
            matches!(feed.recv().await,Some(SessionEvent::DecisionCancelled(t)) if t==p.ticket)
        );
        d.frame(json!({"jsonrpc":"2.0","id":sent["id"],"result":{"stopReason":"cancelled"}}))
            .await
            .unwrap();
        assert_eq!(d.turn.as_deref(), steer["id"].as_str());
        assert!(ack.try_recv().is_err(), "one response cannot confirm Stop");
        let notification: Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(notification["method"], "session/cancel");
        d.frame(json!({"jsonrpc":"2.0","id":"late","method":"session/request_permission","params":{
            "sessionId":"s","toolCall":{"toolCallId":"edit-1"},"options":[{"kind":"allow_once","optionId":"a","name":"Allow"}]
        }})).await.unwrap();
        let late: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(late["id"], "late");
        assert_eq!(late["result"]["outcome"]["outcome"], "cancelled");
        assert!(feed.try_recv().is_err());
        d.frame(json!({"jsonrpc":"2.0","id":steer["id"],"result":{"stopReason":"cancelled"}}))
            .await
            .unwrap();
        assert_eq!(ack.await.unwrap(), Ok(()));
        assert!(d.turn.is_none());
        assert!(d.decisions.is_empty());
        assert_eq!(steer_rx.await.unwrap().unwrap().stop, TurnStop::Cancelled);
        assert_eq!(turn.await.unwrap().unwrap().stop, TurnStop::Cancelled);
    }
}
