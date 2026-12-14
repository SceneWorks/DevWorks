//! The shared conversation components (UI-01..04, UI-08/09, UI-11..13): `ConversationView` and
//! `ChatComposer` are the same code on the Home screen and in the app-level coordinator sidebar,
//! parameterized by the selected session, so both surfaces show one conversation with one draft,
//! one set of pending attachments and one transcript.
//!
//! Bound services: `sessions.list` / `.start` / `.transcript` / `.append_message` and
//! `artifacts.save` (workspace scope, conversation-tagged), and `router.catalog`, `.availability`
//! and `.pin` for the route and effort selectors ([`crate::routing`]). Current also shows
//! an app-wide summary of approvals, active work and agents, and verified completions.
use crate::memory::{
    DraftMemory, FailedAttachment, PendingUpload, SidebarTab, StoredAttachment,
    UnconfirmedAttachment,
};
use crate::ops::Failure;
use crate::paged;
use crate::routing::{self, Routing, Selection};
use crate::theme;
use crate::virtual_list::{self, Blocks, Scrolls};
use crate::widgets::{self, Tone, ViewState, chip};
use devworks_core::ports::storage::SessionPosition;
use devworks_core::protocol::helpers::{ControlEpoch, WATCHER_NOTICE_MEDIA_TYPE};
use devworks_core::protocol::provider::{
    ArtifactRef, TranscriptBody, TranscriptEntry, TranscriptPage, UserContent,
};
use devworks_core::protocol::records::{HostedAgentSelection, RouteIntent, SessionRecord};
use devworks_core::protocol::{Id, ProjectId};
use devworks_engine::hosted_agent::{ChatState, ChatStop};
use devworks_engine::providers::preview_trace::{self, Details, Event};
use eframe::egui::{self, Align, Key, Layout, Modifiers, RichText, TextureHandle, Ui};
use egui_commonmark::{CommonMarkCache, CommonMarkViewer};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

pub(crate) mod current;

/// The requests the conversation waits for. The names are persisted (see
/// [`crate::backend::Slot`]).
#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum ChatSlot {
    SessionsList,
    CurrentSummary(u64),
    SessionStart,
    Transcript(String),
    WorkspaceReplyStatus(String),
    HostedModels(u64),
    HostedWorktrees(u64),
    HostedProbe(u64),
    HostedHistory(u64),
    HostedState(String),
    HostedStop(String),
    HostedSteer(String),
    TextPreview(String, u64),
    Append(String),
    /// An attachment being stored for a draft (`draft`, local attachment ID).
    Attach(String, u64),
    /// A decoded preview for a pending attachment.
    Preview(String, u64),
    /// Deleting an attachment removed from its draft (artifact ID).
    DeleteAttachment(String),
    /// A page of the router catalog for the composer's selectors (its load generation).
    RouterCatalog(u64),
    /// The authorized record for a linked conversation or a restored draft (session ID).
    RouteSession(String),
    /// The availability (and pin) of a conversation's selection (conversation key).
    RouteStatus(String),
    /// An explicit route/effort change of a pinned conversation (session ID).
    RoutePin(String),
    /// The first routed request of a conversation (session ID): its selection becomes its pin.
    RouteFirst(String),
    /// The screen-context notice of a coordinator conversation (session ID).
    ScreenContext(String),
    /// The text of a host notice shown in a transcript (artifact version ID).
    NoticeText(String),
    /// A pasted image being staged for a draft (draft key, its paste number).
    PastedImage(String, u64),
}
crate::backend::screen_slot!(ChatSlot, Chat);

/// A removed attachment whose save may have committed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Removed {
    /// A file the shell created for it (a pasted image), removed once it is resolved.
    pub path: Option<PathBuf>,
    /// Its save's frame (`None` while it is still being prepared: nothing is admitted).
    pub frame: Option<Vec<u8>>,
    /// That frame is admitted and its outcome not back yet.
    pub in_flight: bool,
}

/// Draft key of the conversation not started yet.
pub const NEW_DRAFT: &str = "new";
/// Widest text column of an attachment chip.
pub const ATTACHMENT_CHIP_WIDTH: f32 = 180.0;
/// Accessible name and tooltip of the plus-only attachment control (UI-08).
pub const ATTACH_LABEL: &str = "Attach images or files";
pub const COMPOSER_LABEL: &str = "Message the workspace coordinator";
pub const HOSTED_COMPOSER_LABEL: &str = "Message project agent";
pub const SEND_LABEL: &str = "Send message";

#[derive(Clone, Debug)]
pub enum AttachState {
    /// A pasted image being written to a file (it has no path yet): the draft cannot be sent.
    Pasting,
    /// Waiting for the conversation to exist (its ID is the attachment's provenance tag).
    WaitingForConversation,
    /// Its save is being prepared (hashing, upload ticket); nothing is admitted yet.
    Storing,
    /// Its exact `artifacts.save` frame is admitted (or about to be): kept here first, so a
    /// close at any point confirms this same request at the next launch.
    Saving(Vec<u8>),
    Stored(ArtifactRef),
    /// The save's outcome is not known yet; confirmed by resubmitting this exact frame.
    Unconfirmed(Vec<u8>),
    Failed(String),
}

pub struct Attachment {
    pub local: u64,
    pub name: String,
    pub media_type: String,
    /// The picked or materialized file (absent once restored from memory).
    pub path: Option<PathBuf>,
    /// The shell created `path` (a pasted image). Only such a file is ever removed, and its
    /// ownership is recorded here when it is created, never inferred from where it is.
    pub owned: bool,
    pub state: AttachState,
    pub preview: Option<TextureHandle>,
    pub preview_note: Option<String>,
}
impl Attachment {}

#[derive(Default)]
pub struct Draft {
    pub text: String,
    pub structured_reply: bool,
    pub thinking_off_model: Option<Id>,
    pub attachments: Vec<Attachment>,
}

/// What one `sessions.append_message` submitted from a draft: its text and the local IDs of
/// the stored attachments it carried. The composer stays editable while it is in flight.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Submitted {
    pub text: String,
    pub locals: Vec<u64>,
}

/// Kept only while the original Send waits for its first Home session. No disk state can
/// restore this witness, and edits while the session starts require another Send.
pub(crate) struct NativeSend {
    pub received: ControlEpoch,
    text: String,
    attachments: Vec<u64>,
    structured_reply: bool,
    thinking_off_model: Option<Id>,
    selection: Selection,
}

impl NativeSend {
    pub fn capture(received: ControlEpoch, draft: &Draft, selection: Selection) -> Self {
        Self {
            received,
            text: draft.text.clone(),
            attachments: draft
                .attachments
                .iter()
                .map(|attachment| attachment.local)
                .collect(),
            structured_reply: draft.structured_reply,
            thinking_off_model: draft.thinking_off_model.clone(),
            selection,
        }
    }

    pub fn matches(&self, draft: &Draft, selection: &Selection) -> bool {
        self.text == draft.text
            && self
                .attachments
                .iter()
                .copied()
                .eq(draft.attachments.iter().map(|attachment| attachment.local))
            && self.structured_reply == draft.structured_reply
            && self.thinking_off_model == draft.thinking_off_model
            && &self.selection == selection
    }
}

pub(crate) enum DeferredSend {
    Plain,
    Native(NativeSend),
}

impl Draft {
    pub(crate) fn has_reply_options(&self) -> bool {
        self.structured_reply || self.thinking_off_model.is_some()
    }

    /// What sending the draft now would submit.
    pub fn submission(&self) -> Submitted {
        Submitted {
            text: self.text.clone(),
            locals: self
                .attachments
                .iter()
                .filter(|a| matches!(a.state, AttachState::Stored(_)))
                .map(|a| a.local)
                .collect(),
        }
    }
    /// Removes what `sent` saved, keeping every edit made while it was in flight: attachments
    /// added since stay, and text typed after the submitted text stays. Text that no longer
    /// starts with the submitted text was rewritten by the user and is kept whole.
    pub fn settle_sent(&mut self, sent: &Submitted) {
        self.structured_reply = false;
        self.thinking_off_model = None;
        self.attachments.retain(|a| !sent.locals.contains(&a.local));
        if let Some(rest) = self.text.strip_prefix(sent.text.as_str()) {
            self.text = rest.trim_start().to_owned();
        }
    }
    pub fn stored(&self) -> Vec<ArtifactRef> {
        self.attachments
            .iter()
            .filter_map(|a| match &a.state {
                AttachState::Stored(r) => Some(r.clone()),
                _ => None,
            })
            .collect()
    }
    pub fn busy(&self) -> bool {
        self.attachments.iter().any(|a| {
            matches!(
                a.state,
                AttachState::Pasting
                    | AttachState::Storing
                    | AttachState::Saving(_)
                    | AttachState::WaitingForConversation
                    | AttachState::Unconfirmed(_)
            )
        })
    }
    /// Whether a pasted image is still being written to its file.
    pub fn pasting(&self) -> bool {
        self.attachments
            .iter()
            .any(|a| matches!(a.state, AttachState::Pasting))
    }
    pub fn is_empty(&self) -> bool {
        self.text.trim().is_empty() && self.attachments.is_empty()
    }
    pub fn memory(&self) -> DraftMemory {
        DraftMemory {
            text: self.text.clone(),
            structured_reply: self.structured_reply,
            thinking_off_model: self.thinking_off_model.clone(),
            attachments: self
                .attachments
                .iter()
                .filter_map(|a| match &a.state {
                    AttachState::Stored(r) => Some(StoredAttachment {
                        name: a.name.clone(),
                        media_type: a.media_type.clone(),
                        artifact: serde_json::to_value(r).ok()?,
                    }),
                    _ => None,
                })
                .collect(),
            unconfirmed: self
                .attachments
                .iter()
                .filter_map(|a| match &a.state {
                    // Admitted or about to be: confirmed with this frame at the next launch.
                    AttachState::Saving(frame) | AttachState::Unconfirmed(frame) => {
                        Some(UnconfirmedAttachment {
                            name: a.name.clone(),
                            media_type: a.media_type.clone(),
                            path: a.path.clone(),
                            owned: a.owned,
                            frame: frame.clone(),
                        })
                    }
                    _ => None,
                })
                .collect(),
            uploads: self
                .attachments
                .iter()
                // Never admitted: stored afresh at the next launch.
                .filter(|a| {
                    matches!(
                        a.state,
                        AttachState::WaitingForConversation | AttachState::Storing
                    )
                })
                .filter_map(|a| {
                    Some(PendingUpload {
                        name: a.name.clone(),
                        media_type: a.media_type.clone(),
                        path: a.path.clone()?,
                        owned: a.owned,
                    })
                })
                .collect(),
            failed: self
                .attachments
                .iter()
                .filter_map(|a| match &a.state {
                    AttachState::Failed(error) => Some(FailedAttachment {
                        name: a.name.clone(),
                        media_type: a.media_type.clone(),
                        path: a.path.clone(),
                        owned: a.owned,
                        error: error.clone(),
                    }),
                    _ => None,
                })
                .collect(),
        }
    }
}

/// An incrementally projected transcript: pages are appended after the tail cursor, so a
/// refresh fetches only new entries.
#[derive(Default)]
pub struct Transcript {
    pub entries: Vec<TranscriptEntry>,
    pub cursor: Option<String>,
    pub loading: bool,
    pub error: Option<String>,
    pub loaded: bool,
    pub blocks: Blocks,
}
impl Transcript {
    /// Applies one page; returns whether more pages follow at once.
    pub fn apply(&mut self, page: TranscriptPage) -> bool {
        let last = self.entries.last().map_or(0, |e| e.sequence.get());
        self.entries
            .extend(page.entries.into_iter().filter(|e| e.sequence.get() > last));
        self.cursor = Some(page.next_cursor);
        self.loading = false;
        self.loaded = true;
        self.error = None;
        page.has_more
    }
}

/// Why a session is being started.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum StartReason {
    NewChat,
    HostedChat,
    /// Started so a pending send or attachment has a conversation.
    ForDraft,
}

#[derive(Default)]
pub(crate) struct HostedChatMenu {
    pub project: Option<ProjectId>,
    pub generation: u64,
    pub history_loaded: bool,
    pub history_error: bool,
    pub models_loaded: bool,
    pub worktrees: Option<Result<Vec<crate::backend::HostedChatWorktree>, String>>,
    pub probing: bool,
    pub probe_error: Option<String>,
    pub models: Vec<HostedAgentSelection>,
    pub sessions: Vec<SessionRecord>,
    pub next: Option<SessionPosition>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PreviewRetry {
    None,
    Available,
    Pending,
}

pub struct Chat {
    /// Verified visible text of host notices, keyed by exact artifact version.
    pub notice_texts: HashMap<String, String>,
    markdown: CommonMarkCache,
    pub sessions: crate::paged::Paged<SessionRecord>,
    /// Authorized records opened by ID, separate from the workspace conversation list.
    pub(crate) linked_sessions: HashMap<String, SessionRecord>,
    /// Refused session lookups retry on a refresh or explicit navigation.
    pub(crate) unavailable_sessions: std::collections::HashSet<String>,
    pub selected: Option<String>,
    /// Linked navigation cannot be replaced by a late workspace list result.
    pub(crate) linked_selected: bool,
    /// The project of the selected hosted conversation, independently of its current turn.
    pub(crate) selected_hosted_project: Option<ProjectId>,
    /// The workspace chat to restore when switching from a linked conversation to the sidebar.
    pub(crate) workspace_selection: Option<String>,
    pub tab: SidebarTab,
    pub(crate) current_summary: Option<Result<Box<current::Summary>, String>>,
    pub(crate) current_epoch: u64,
    pub(crate) current_refresh_due: bool,
    pub history_query: String,
    pub drafts: BTreeMap<String, Draft>,
    pub transcripts: HashMap<String, Transcript>,
    /// Volatile text, never persisted as part of the transcript or draft.
    pub text_preview: Option<devworks_engine::providers::live::LiveTurn>,
    pub starting: Option<StartReason>,
    /// Send once the started session exists.
    pub(crate) send_after_start: Option<DeferredSend>,
    pub sending: Option<String>,
    /// What the in-flight append submitted (cleared from the draft only on success).
    pub submitted: Option<Submitted>,
    /// Submitted attachments the user removed while the append was in flight: deleted only if
    /// the append did not commit (a committed message references them).
    pub removed_while_sending: Vec<ArtifactRef>,
    /// Attachments removed while their save was running or its outcome was unknown, by local
    /// ID: confirmed (by "Confirm outcomes"), then deleted, so a save that committed never
    /// leaves an artifact behind.
    pub removed: BTreeMap<u64, Removed>,
    /// The bounded composer height each surface measured last frame (Home, sidebar).
    pub composer_heights: [f32; 2],
    /// The composer's height besides its scrolling draft and attachment areas (controls,
    /// metadata line, margins), measured last frame: the draft area gets the rest of the bound.
    pub composer_overheads: [f32; 2],
    /// The height each surface's conversation (transcript and composer) had last frame.
    pub conversation_heights: [f32; 2],
    pub notice: Option<(Tone, String)>,
    pub reply_status: HashMap<String, devworks_engine::WorkspaceReplyStatus>,
    pub(crate) hosted_menu: HostedChatMenu,
    pub(crate) hosted_states: HashMap<String, Result<Option<ChatState>, String>>,
    /// The overlay sidebar is shown on narrow Home layouts.
    pub narrow_sidebar_open: bool,
    pub scrolls: Scrolls,
    /// The composer's route and effort selection, catalog and status (shared by both surfaces).
    pub routing: Routing,
    /// The app-level coordinator sidebar is open (never on Home, which shows the conversation).
    pub coordinator_open: bool,
    /// Last screen context attempted for one selected conversation while the sidebar is open.
    pub(crate) last_coordinator_notice: Option<(String, String)>,
    pub(crate) preview_revisions: [u64; 2],
    pub(crate) preview_retry: PreviewRetry,
    pub(crate) preview_target: Option<String>,
    pub(crate) preview_generation: u64,
    /// The conversation selected at the last close, chosen once the list arrives.
    pub(crate) restored_selection: Option<String>,
    /// Applied session mutations (start, message). A list query started before the latest
    /// mutation may miss it: its reply is dropped and the list re-queried, so it never
    /// overwrites newer records.
    pub session_mutations: u64,
    pub(crate) sessions_list_at: u64,
    /// What the last close kept for unconfirmed commands, until they are restored.
    pub(crate) restoring: Option<crate::memory::ChatPendingMemory>,
    next_local: u64,
}

impl Chat {
    pub fn new() -> Self {
        Self {
            sessions: crate::paged::Paged::default(),
            linked_sessions: HashMap::new(),
            unavailable_sessions: Default::default(),
            selected: None,
            linked_selected: false,
            selected_hosted_project: None,
            workspace_selection: None,
            tab: SidebarTab::Current,
            current_summary: None,
            current_epoch: 0,
            current_refresh_due: false,
            history_query: String::new(),
            drafts: BTreeMap::new(),
            transcripts: HashMap::new(),
            notice_texts: HashMap::new(),
            markdown: CommonMarkCache::default(),
            text_preview: None,
            starting: None,
            send_after_start: None,
            sending: None,
            submitted: None,
            removed_while_sending: Vec::new(),
            removed: BTreeMap::new(),
            composer_heights: [150.0, 170.0],
            composer_overheads: [110.0, 110.0],
            conversation_heights: [0.0, 0.0],
            notice: None,
            reply_status: HashMap::new(),
            hosted_menu: HostedChatMenu::default(),
            hosted_states: HashMap::new(),
            narrow_sidebar_open: false,
            scrolls: Scrolls::default(),
            routing: Routing::default(),
            coordinator_open: false,
            last_coordinator_notice: None,
            preview_revisions: [0; 2],
            preview_retry: PreviewRetry::None,
            preview_target: None,
            preview_generation: 0,
            restored_selection: None,
            session_mutations: 0,
            sessions_list_at: 0,
            restoring: None,
            next_local: 0,
        }
    }
    /// A finalized preview remains visible until the canonical transcript catches up.
    pub fn reconcile_text_preview(&mut self) {
        let Some(turn) = &self.text_preview else {
            return;
        };
        let t = self.transcripts.get(turn.session_id.as_str());
        let epoch = self
            .session(turn.session_id.as_str())
            .map_or(turn.context_epoch, |s| s.context_epoch.get());
        let changed_epoch = t.is_some_and(|t| {
            t.entries.iter().any(|e| match &e.body {
                TranscriptBody::ContextEpochChanged { next_epoch, .. } => {
                    next_epoch.get() > turn.context_epoch
                }
                TranscriptBody::NativeItem { binding, .. } => {
                    binding.context_epoch.get() > turn.context_epoch
                }
                _ => false,
            })
        });
        let caught_up = turn.finalized_through.is_some_and(|through| {
            t.and_then(|t| t.entries.last())
                .is_some_and(|e| e.sequence.get() >= through)
        });
        let hosted_stop = turn.finalized_through.is_none()
            && self
                .hosted_state(turn.session_id.as_str())
                .is_some_and(|state| {
                    use devworks_engine::WorkspaceReplyStatus::{Cancelled, NeedsReconciliation};
                    state.stop_requested
                        || matches!(state.status, Some(Cancelled | NeedsReconciliation))
                });
        if self.selected.as_deref() != Some(turn.session_id.as_str())
            || epoch > turn.context_epoch
            || changed_epoch
            || caught_up
            || hosted_stop
        {
            // Shared conversation state can reconcile independently of either view.
            preview_trace::attempt(
                turn.attempt_id.0.as_str(),
                Event::SharedPreviewReconciled,
                Details::turn(turn),
            );
            self.text_preview = None;
        }
    }
    pub fn apply_text_preview(
        &mut self,
        incoming: Option<devworks_engine::providers::live::LiveTurn>,
    ) {
        match incoming {
            Some(turn) if self.selected.as_deref() == Some(turn.session_id.as_str()) => {
                let older = self.text_preview.as_ref().is_some_and(|old| {
                    old.session_id == turn.session_id
                        && (turn.context_epoch < old.context_epoch
                            || (turn.attempt_id == old.attempt_id && turn.revision < old.revision))
                });
                if !older {
                    self.text_preview = Some(turn);
                }
            }
            None if self
                .text_preview
                .as_ref()
                .is_some_and(|t| t.finalized_through.is_none()) =>
            {
                self.text_preview = None;
            }
            _ => {}
        }
        self.reconcile_text_preview();
    }
    pub fn next_local(&mut self) -> u64 {
        self.next_local += 1;
        self.next_local
    }
    /// The draft key of the active conversation.
    pub fn draft_key(&self) -> String {
        self.selected
            .clone()
            .unwrap_or_else(|| NEW_DRAFT.to_owned())
    }
    pub fn draft(&self) -> Option<&Draft> {
        self.drafts.get(&self.draft_key())
    }
    pub fn draft_mut(&mut self) -> &mut Draft {
        let key = self.draft_key();
        self.drafts.entry(key).or_default()
    }
    /// The pending attachment with this local ID, in whichever draft holds it.
    pub fn attachment_mut(&mut self, local: u64) -> Option<&mut Attachment> {
        self.drafts
            .values_mut()
            .flat_map(|d| d.attachments.iter_mut())
            .find(|a| a.local == local)
    }
    pub fn session(&self, id: &str) -> Option<&SessionRecord> {
        let listed = self.sessions.items.iter().find(|s| s.id.as_str() == id);
        self.linked_sessions
            .get(id)
            .filter(|linked| listed.is_none_or(|row| linked.revision.get() >= row.revision.get()))
            .or(listed)
    }

    pub(crate) fn select_workspace(&mut self, id: Option<String>) {
        if id.is_some() {
            self.restored_selection = None;
        }
        self.selected = id;
        self.linked_selected = false;
        self.selected_hosted_project = None;
        self.workspace_selection = None;
    }

    pub(crate) fn select_linked(&mut self, id: String) {
        if self.sessions.items.iter().any(|s| s.id.as_str() == id) {
            self.select_workspace(Some(id));
            return;
        }
        if self.selected.as_deref() != Some(id.as_str()) {
            self.selected_hosted_project = None;
        }
        if !self.linked_selected {
            self.workspace_selection = self
                .selected
                .take()
                .or_else(|| self.restored_selection.take());
        }
        self.selected = Some(id);
        self.linked_selected = true;
    }

    pub(crate) fn select_hosted(&mut self, id: String, project: ProjectId) {
        self.select_linked(id);
        self.selected_hosted_project = Some(project);
    }

    pub(crate) fn managed(&self) -> bool {
        self.selected_session()
            .is_some_and(|s| s.project_id.is_some())
    }

    fn may_be_hosted(&self, id: &str) -> bool {
        self.session(id)
            .is_some_and(|s| s.project_id.is_some() && s.root_id.is_none())
    }

    pub(crate) fn native_routing_for(&self, id: &str) -> bool {
        !(self.selected.as_deref() == Some(id) && self.selected_hosted_project.is_some())
            && (!self.may_be_hosted(id) || matches!(self.hosted_states.get(id), Some(Ok(None))))
    }

    pub(crate) fn attachment_allowed(&self, media_type: &str) -> bool {
        self.native_routing()
            || self
                .selected
                .as_deref()
                .and_then(|id| self.hosted_state(id))
                .is_some_and(|state| {
                    state.available && state.attachment_capabilities.supports(media_type)
                })
    }

    pub(crate) fn attachments_allowed(&self) -> bool {
        self.native_routing()
            || self
                .selected
                .as_deref()
                .and_then(|id| self.hosted_state(id))
                .is_some_and(|state| {
                    state.available
                        && (state.attachment_capabilities.image
                            || state.attachment_capabilities.embedded_context)
                })
    }

    pub(crate) fn native_routing(&self) -> bool {
        self.selected
            .as_deref()
            .is_none_or(|id| self.native_routing_for(id))
    }

    pub(crate) fn hosted_state(&self, id: &str) -> Option<&ChatState> {
        self.hosted_states.get(id)?.as_ref().ok()?.as_ref()
    }

    pub(crate) fn input_block(&self) -> Option<&'static str> {
        if self.selected.is_none() {
            return self
                .restored_selection
                .as_ref()
                .map(|_| "Restoring the selected conversation.");
        }
        match self.selected_session() {
            None if self
                .selected
                .as_ref()
                .is_some_and(|id| self.unavailable_sessions.contains(id)) =>
            {
                Some("The conversation is unavailable.")
            }
            None => Some("Waiting for access to this conversation."),
            Some(s) if s.closed || s.accepts_input == Some(false) => {
                Some("This conversation is available as history.")
            }
            Some(s) if self.may_be_hosted(s.id.as_str()) => {
                match self.hosted_states.get(s.id.as_str()) {
                    None => Some("Checking this project conversation."),
                    Some(Err(_)) => Some("This project conversation is unavailable."),
                    Some(Ok(None)) if self.selected_hosted_project.is_none() => None,
                    Some(Ok(None)) => Some("This project conversation is unavailable."),
                    Some(Ok(Some(state))) => {
                        use devworks_engine::WorkspaceReplyStatus::*;
                        match state.status {
                            Some(NeedsReconciliation) => {
                                Some("The previous reply needs reconciliation.")
                            }
                            _ if state.stop_requested => Some("Waiting for the reply to stop."),
                            Some(Queued | Running) => Some("Wait for the current reply."),
                            _ if state.stop.is_some() => Some("Wait for the current reply."),
                            _ if state.fresh_session_required => Some(
                                "Start a new Antigravity chat. The saved account binding could not be verified.",
                            ),
                            _ if !state.available => {
                                Some("This project agent model is unavailable.")
                            }
                            _ => None,
                        }
                    }
                }
            }
            Some(_) => None,
        }
    }

    /// An explicit managed selection must agree with the latest observed router pin.
    pub(crate) fn managed_route_ready(&self) -> bool {
        if !self.native_routing() {
            return true;
        }
        let key = self.draft_key();
        if self.route_replacement_guidance(&key).is_some() {
            return false;
        }
        if !self.managed() {
            return true;
        }
        if self.route_selection_locked(&key) {
            return false;
        }
        let Some(choice) = self.routing.selections.get(&key) else {
            // Without a user selection, native execution resolves its configured default.
            return true;
        };
        self.routing
            .status
            .get(&key)
            .and_then(|status| status.availability.as_ref())
            .and_then(|availability| availability.pin.as_ref())
            .is_some_and(|pin| {
                choice
                    == &Selection {
                        intent: pin.intent.clone(),
                        effort: pin.requested_effort.clone(),
                    }
            })
    }
    pub(crate) fn route_replacement_guidance(&self, key: &str) -> Option<&'static str> {
        self.routing
            .status
            .get(key)
            .and_then(routing::Status::replacement_guidance)
    }

    pub fn coordinator_reply_notice(&self) -> Option<(Tone, &str)> {
        use devworks_engine::WorkspaceReplyStatus::*;
        let id = self.selected.as_ref()?;
        let status = self.reply_status.get(id);
        if let Some(state) = self.hosted_state(id) {
            return match state.status {
                Some(NeedsReconciliation) => Some((
                    Tone::Attention,
                    state.outcome_detail.as_deref().unwrap_or("The project agent reply needs reconciliation before this conversation can continue."),
                )),
                _ if state.stop_requested => {
                    Some((Tone::Neutral, "Stopping the project agent reply."))
                }
                Some(Queued) => Some((Tone::Neutral, "Project agent reply queued.")),
                Some(Running) => Some((Tone::Neutral, "Project agent reply in progress.")),
                Some(Cancelled) => Some((Tone::Neutral, "Project agent reply cancelled.")),
                Some(Unavailable | ProviderRejected | BillingLimit) => Some((
                    Tone::Attention,
                    state
                        .outcome_detail
                        .as_deref()
                        .unwrap_or("The project agent could not finish the reply."),
                )),
                _ if state.fresh_session_required => Some((
                    Tone::Attention,
                    "Start a new Antigravity chat to continue working.",
                )),
                _ if !state.available && self.selected_session().is_some_and(|s| !s.closed) => {
                    Some((Tone::Attention, "This project agent model is unavailable."))
                }
                _ => None,
            };
        }
        match status? {
            Queued => Some((Tone::Neutral, "Coordinator reply queued.")),
            Running => Some((Tone::Neutral, "Coordinator reply in progress.")),
            NeedsReconciliation => Some((
                Tone::Attention,
                "The coordinator is checking the previous reply before it can continue.",
            )),
            Unavailable => Some((
                Tone::Attention,
                self.route_replacement_guidance(id).unwrap_or(
                    "The coordinator could not finish the reply. Check model availability below before sending again.",
                ),
            )),
            ProviderRejected => Some((
                Tone::Attention,
                "The selected provider rejected the request (HTTP 400). Try a different model.",
            )),
            BillingLimit => Some((
                Tone::Attention,
                "The selected provider reported a billing or spending limit. Check its balance or select another model.",
            )),
            Cancelled => Some((Tone::Neutral, "Coordinator reply cancelled.")),
        }
    }

    pub fn selected_session(&self) -> Option<&SessionRecord> {
        self.selected.as_deref().and_then(|s| self.session(s))
    }
    /// Sessions matching the Chat History search (title words, case-insensitive).
    /// Sessions matching the Chat History search, most recently active first.
    pub fn filtered(&self) -> Vec<&SessionRecord> {
        let terms: Vec<String> = self
            .history_query
            .split_whitespace()
            .map(str::to_lowercase)
            .collect();
        let mut out: Vec<&SessionRecord> = self
            .sessions
            .items
            .iter()
            .filter(|s| {
                let t = s.title.0.to_lowercase();
                terms.iter().all(|w| t.contains(w))
            })
            .collect();
        // Stable: sessions without a time keep their listed (newest-started-first) order.
        out.sort_by_key(|s| std::cmp::Reverse(last_activity(s)));
        out
    }
    /// The active conversation's route and effort selection.
    pub fn selection(&self) -> Selection {
        self.routing
            .selections
            .get(&self.draft_key())
            .cloned()
            .unwrap_or_default()
    }
    fn thinking_off_model(&self) -> Option<Id> {
        use devworks_adapters::local_inference::catalog::{Backend, official_snapshots};
        let RouteIntent::Model { model_id } = self.selection().intent else {
            return None;
        };
        let route = self
            .routing
            .catalog
            .items
            .iter()
            .find(|route| route.id == model_id)?;
        if !route.enabled
            || devworks_core::protocol::wire_name(&route.endpoint_profile) != "EmbeddedLocal"
        {
            return None;
        }
        official_snapshots(Backend::for_current_target()?)
            .ok()?
            .iter()
            .any(|snapshot| {
                snapshot.identity.as_str() == model_id.as_str()
                    && snapshot.capabilities.thinking_can_be_disabled
            })
            .then_some(model_id)
    }

    pub(crate) fn thinking_off_matches_selection(&self) -> bool {
        self.draft()
            .and_then(|draft| draft.thinking_off_model.as_ref())
            .is_none_or(|expected| self.thinking_off_model().as_ref() == Some(expected))
    }

    /// A saved reply carries the exact route selected when its message was submitted.
    pub(crate) fn route_selection_locked(&self, key: &str) -> bool {
        self.sending.as_deref() == Some(key) || self.routing.selection_locked(key)
    }

    /// Moves the not-yet-started draft onto a started session.
    pub fn adopt_new_draft(&mut self, session: &str) {
        // The new chat's route and effort selection becomes the session's.
        if let Some(sel) = self.routing.selections.remove(NEW_DRAFT) {
            self.routing
                .selections
                .entry(session.to_owned())
                .or_insert(sel);
        }
        self.routing.status.remove(NEW_DRAFT);
        if let Some(d) = self.drafts.remove(NEW_DRAFT) {
            let target = self.drafts.entry(session.to_owned()).or_default();
            // Both texts are kept: neither the session's draft nor the new one is dropped.
            if target.text.trim().is_empty() {
                target.text = d.text;
            } else if !d.text.trim().is_empty() {
                target.text = format!("{}\n\n{}", target.text, d.text);
            }
            target.structured_reply |= d.structured_reply;
            if target.thinking_off_model.is_none() {
                target.thinking_off_model = d.thinking_off_model;
            }
            target.attachments.extend(d.attachments);
        }
    }
    /// The key of the draft holding the attachment with this local ID.
    pub fn owner(&self, local: u64) -> Option<String> {
        self.drafts
            .iter()
            .find(|(_, d)| d.attachments.iter().any(|a| a.local == local))
            .map(|(k, _)| k.clone())
    }
    /// Takes the attachment with this local ID out of whichever draft holds it.
    /// The key of the draft holding the pending attachment with this local ID.
    pub fn attachment_draft(&self, local: u64) -> Option<String> {
        self.drafts
            .iter()
            .find(|(_, d)| d.attachments.iter().any(|a| a.local == local))
            .map(|(key, _)| key.clone())
    }
    pub fn take_attachment(&mut self, local: u64) -> Option<Attachment> {
        self.drafts.values_mut().find_map(|d| {
            let i = d.attachments.iter().position(|a| a.local == local)?;
            Some(d.attachments.remove(i))
        })
    }
    pub fn upsert(&mut self, mut record: SessionRecord) {
        if let Some(saved) = self.linked_sessions.get_mut(record.id.as_str()) {
            if record.revision.get() >= saved.revision.get() {
                // Message receipts use the older wire revision; the exact session read owns
                // the scope and whether its assignment can still take input.
                record.project_id = saved.project_id.clone();
                record.accepts_input = saved.accepts_input;
                *saved = record;
            }
            return;
        }
        match self.sessions.items.iter_mut().find(|s| s.id == record.id) {
            Some(s) => *s = record,
            None => self.sessions.items.push(record),
        }
    }

    pub(crate) fn update_linked(&mut self, record: SessionRecord) {
        let id = record.id.as_str().to_owned();
        if self
            .linked_sessions
            .get(&id)
            .is_none_or(|old| record.revision.get() >= old.revision.get())
        {
            self.linked_sessions.insert(id, record);
        }
    }
}

impl Default for Chat {
    fn default() -> Self {
        Self::new()
    }
}

/// A session's last activity (start, newest message or end), when the record carries it.
pub fn last_activity(s: &SessionRecord) -> Option<i64> {
    s.last_activity_ms
        .as_ref()
        .or(s.created_at_ms.as_ref())
        .map(|c| c.get())
}

/// A Chat History date group, by the user's local calendar day of a session's last activity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DateGroup {
    Today,
    Yesterday,
    /// Two to seven days ago.
    Previous7Days,
    /// Eight to thirty days ago.
    Previous30Days,
    /// Older, by calendar month.
    Month {
        year: i16,
        month: i8,
    },
    /// The record carries no time.
    Undated,
}
impl DateGroup {
    pub fn label(&self) -> String {
        const MONTHS: [&str; 12] = [
            "January",
            "February",
            "March",
            "April",
            "May",
            "June",
            "July",
            "August",
            "September",
            "October",
            "November",
            "December",
        ];
        match self {
            Self::Today => "Today".into(),
            Self::Yesterday => "Yesterday".into(),
            Self::Previous7Days => "Previous 7 days".into(),
            Self::Previous30Days => "Previous 30 days".into(),
            Self::Month { year, month } => {
                format!("{} {year}", MONTHS[(*month as usize).clamp(1, 12) - 1])
            }
            Self::Undated => "Undated".into(),
        }
    }
}

/// The group of a time (`at_ms`, UTC milliseconds) seen from `now` in its time zone. A time
/// later than now (another machine's clock) counts as today.
pub fn date_group(now: &jiff::Zoned, at_ms: Option<i64>) -> DateGroup {
    let Some(at) = at_ms.and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok()) else {
        return DateGroup::Undated;
    };
    let at = at.to_zoned(now.time_zone().clone());
    let days = at
        .date()
        .until(now.date())
        .map(|span| span.get_days())
        .unwrap_or(0);
    match days {
        ..=0 => DateGroup::Today,
        1 => DateGroup::Yesterday,
        2..=7 => DateGroup::Previous7Days,
        8..=30 => DateGroup::Previous30Days,
        _ => DateGroup::Month {
            year: at.year(),
            month: at.month(),
        },
    }
}

/// What the user asked the conversation surfaces to do; the shell turns each into requests.
#[derive(Clone, Debug, PartialEq)]
pub enum ChatAction {
    NewChat,
    StartHosted {
        project: ProjectId,
        generation: u64,
        offer: usize,
    },
    OpenHosted {
        project: ProjectId,
        session: Id,
    },
    MoreHosted(ProjectId),
    ProbeHosted {
        project: ProjectId,
        worktree: Id,
    },
    RefreshHostedWorktrees(ProjectId),
    OpenHostedProviderConnections,
    StopHosted(ChatStop),
    SteerHosted(ChatStop),
    InsertHostedCommand(String),
    Select(String),
    Send,
    AttachDialog,
    Attach(Vec<PathBuf>),
    Remove(u64),
    OpenInstructions,
    RetrySessions,
    ReloadCurrent,
    OpenCurrentApproval(String),
    OpenCurrentWork(String),
    OpenCurrentAgent {
        project: String,
        assignment: String,
    },
    /// Read the next page of older conversations.
    MoreSessions,
    RetryTranscript,
    CloseSidebar,
    /// Resubmit an attachment's unconfirmed save frame.
    ConfirmAttachment(u64),
    RetryAttachment(u64),
    /// A new route (tier, named model or Open Router Auto) or effort for the active
    /// conversation.
    SetSelection(Selection),
}

/// Which surface renders the conversation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Surface {
    Home,
    Sidebar,
}
impl Surface {
    fn salt(self) -> &'static str {
        match self {
            Self::Home => "home",
            Self::Sidebar => "sidebar",
        }
    }
    pub(super) fn preview_trace_surface(self) -> preview_trace::Surface {
        match self {
            Self::Home => preview_trace::Surface::Home,
            Self::Sidebar => preview_trace::Surface::Sidebar,
        }
    }

    fn index(self) -> usize {
        match self {
            Self::Home => 0,
            Self::Sidebar => 1,
        }
    }
}

/// The conversation transcript and its composer.
pub fn conversation(
    ui: &mut Ui,
    chat: &mut Chat,
    surface: Surface,
    online: Result<(), &str>,
    actions: &mut Vec<ChatAction>,
) {
    // The composer is bounded (its draft and attachment rows scroll) and the transcript gets the
    // rest, sized from the composer's measured height so the action row is always on screen.
    let available = ui.available_height();
    chat.conversation_heights[surface.index()] = available;
    let bound = composer_bound(available);
    let measured = chat.composer_heights[surface.index()];
    let transcript_height = (available - measured).max(0.0);
    // Exactly that rect, clipped: taller content (an empty or error state) scrolls inside it
    // and never pushes the composer down.
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), transcript_height),
        egui::Sense::hover(),
    );
    let mut transcript = ui.new_child(egui::UiBuilder::new().max_rect(rect));
    transcript.set_clip_rect(rect.intersect(ui.clip_rect()));
    transcript_view(&mut transcript, chat, surface, online, actions);
    composer(ui, chat, surface, online, actions, bound);
}

/// The most height a composer may take of `available`: at most two thirds, so the
/// conversation stays visible, and never less than its fixed controls need.
pub fn composer_bound(available: f32) -> f32 {
    (available * 0.66).max(110.0)
}

fn transcript_view(
    ui: &mut Ui,
    chat: &mut Chat,
    surface: Surface,
    online: Result<(), &str>,
    actions: &mut Vec<ChatAction>,
) {
    let showing_entries = online.is_ok()
        && chat
            .selected
            .as_ref()
            .and_then(|id| chat.transcripts.get(id))
            .is_some_and(|t| t.loaded && !t.entries.is_empty());
    if showing_entries {
        transcript_state(ui, chat, surface, online, actions);
    } else {
        // A state block scrolls within the transcript's height (the entries scroll themselves).
        egui::ScrollArea::vertical()
            .id_salt(("transcript-state", surface.salt()))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                transcript_state(ui, chat, surface, online, actions)
            });
    }
}

#[derive(Clone)]
struct PendingPreviewRow {
    session: Id,
    attempt: devworks_core::protocol::AttemptId,
    surface: preview_trace::Surface,
    event: Event,
    details: Details,
}

fn preview_rows_id() -> egui::Id {
    static ID: std::sync::OnceLock<egui::Id> = std::sync::OnceLock::new();
    *ID.get_or_init(|| egui::Id::unique("dw611_preview_rows"))
}

/// Measure whether egui kept the pass after all the view's widgets ran. Clip intersection
/// and a retained pass are prerequisites for the separate operating system AX observation.
#[doc(hidden)]
pub fn install_preview_trace(ctx: &egui::Context) {
    if !preview_trace::enabled() {
        return;
    }
    ctx.on_end_pass(
        "dw611_preview",
        std::sync::Arc::new(|ui| {
            let ctx = ui.ctx();
            let pass = preview_trace::EguiPass {
                frame: ctx.cumulative_frame_nr(),
                pass: ctx.cumulative_pass_nr(),
                will_discard: ctx.will_discard(),
            };
            ctx.data_mut(|data| {
                let rows =
                    data.get_temp_mut_or_default::<Vec<PendingPreviewRow>>(preview_rows_id());
                for row in rows.drain(..) {
                    let details = Details {
                        egui_pass: Some(pass),
                        ..row.details
                    };
                    let trace = |event| {
                        preview_trace::view(
                            row.session.as_str(),
                            Some(row.attempt.0.as_str()),
                            row.surface,
                            event,
                            details,
                        )
                    };
                    trace(row.event);
                    if let Some([answer_clip, reasoning_clip]) = details.clip_intersections {
                        if answer_clip {
                            trace(Event::AnswerCaptionClipIntersection);
                        }
                        if reasoning_clip {
                            trace(Event::ReasoningHeaderClipIntersection);
                        }
                    }
                }
            });
        }),
    );
}

fn transcript_state(
    ui: &mut Ui,
    chat: &mut Chat,
    surface: Surface,
    online: Result<(), &str>,
    actions: &mut Vec<ChatAction>,
) {
    if let Err(reason) = online {
        widgets::state_block(
            ui,
            &ViewState::Offline {
                reason: reason.to_owned(),
            },
        );
        return;
    }
    let Some(id) = chat.selected.clone() else {
        empty_invitation(ui, surface);
        return;
    };
    let preview = chat
        .text_preview
        .as_ref()
        .filter(|p| p.session_id.as_str() == id);
    let trace_enabled = preview_trace::enabled();
    let note_row = |ctx: &egui::Context, event, clip_intersections| {
        if trace_enabled && let Some(turn) = preview {
            let retained = ctx.data_mut(|data| {
                let rows =
                    data.get_temp_mut_or_default::<Vec<PendingPreviewRow>>(preview_rows_id());
                if rows.len() >= 8 {
                    return false;
                }
                rows.push(PendingPreviewRow {
                    session: turn.session_id.clone(),
                    attempt: turn.attempt_id.clone(),
                    surface: surface.preview_trace_surface(),
                    event,
                    details: Details {
                        clip_intersections,
                        ..Details::turn(turn)
                    },
                });
                true
            });
            if !retained {
                preview_trace::drop_pass_row();
            }
        }
    };
    let Some(t) = chat.transcripts.get_mut(&id) else {
        note_row(ui.ctx(), Event::RowNotReady, None);
        widgets::state_block(
            ui,
            &ViewState::Loading {
                what: "the conversation".into(),
            },
        );
        return;
    };
    if let Some(e) = &t.error {
        let state = if t.loaded {
            ViewState::Stale {
                what: "messages".into(),
            }
        } else {
            ViewState::Failed {
                what: "the conversation".into(),
                error: e.clone(),
            }
        };
        if widgets::state_block(ui, &state) == widgets::StateAction::Retry {
            actions.push(ChatAction::RetryTranscript);
        }
        if !t.loaded {
            note_row(ui.ctx(), Event::RowNotReady, None);
            return;
        }
    }
    if !t.loaded && preview.is_none() {
        widgets::state_block(
            ui,
            &ViewState::Loading {
                what: "the conversation".into(),
            },
        );
        return;
    }
    if t.entries.is_empty() && preview.is_none() {
        empty_invitation(ui, surface);
        return;
    }
    // The atomic transcript commit can precede the registry's final sequence marker.
    // Keep one copy of this attempt's text throughout that handover.
    // Every watcher notice is shown; of the other host notices (screen context), the latest.
    let latest_notice = t
        .entries
        .iter()
        .rposition(|entry| other_notice(&entry.body));
    let entries: Vec<_> = t.entries.iter().enumerate().filter_map(|(index, entry)| {
        if other_notice(&entry.body) && Some(index) != latest_notice {
            return None;
        }
        if matches!(
            &entry.body,
            TranscriptBody::AssistantAttempt { visible_text, interrupted: false, .. }
                if visible_text.trim().is_empty()
        ) {
            return None;
        }
        if matches!(
            (&entry.body, preview),
            (TranscriptBody::AssistantAttempt { attempt_id, .. }, Some(p)) if *attempt_id == p.attempt_id
        ) {
            return None;
        }
        Some(entry)
    }).collect();
    let rows: Vec<_> = entries
        .chunk_by(|left, right| is_activity(&left.body) && is_activity(&right.body))
        .collect();
    let notice_texts = &chat.notice_texts;
    let markdown = &mut chat.markdown;
    let width = ui.available_width();
    let mut preview_laid_out = false;
    t.blocks.show(
        ui,
        &mut chat.scrolls,
        &format!("transcript-{}-{id}", surface.salt()),
        rows.len() + usize::from(preview.is_some()),
        true,
        |ui, i| {
            ui.set_width((width - 8.0).max(0.0));
            if let Some(row) = rows.get(i) {
                let first = row[0];
                ui.push_id((surface.salt(), &id, first.sequence.get()), |ui| {
                    if is_activity(&first.body) {
                        activity_block(ui, row);
                    } else {
                        entry_block(ui, first, notice_texts, markdown);
                    }
                });
            } else if let Some(preview) = preview {
                preview_laid_out = true;
                egui::Frame::new()
                    .fill(theme::PANEL)
                    .inner_margin(12.0)
                    .show(ui, |ui| {
                        let mut intersections = [false; 2];
                        if !preview.reasoning.is_empty() {
                            let response = egui::CollapsingHeader::new(
                                RichText::new("Reasoning").color(theme::MUTED),
                            )
                            .id_salt((surface.salt(), &id, preview.attempt_id.0.as_str()))
                            .show(ui, |ui| {
                                ui.add(egui::Label::new(&preview.reasoning).selectable(true));
                            });
                            if trace_enabled {
                                intersections[1] =
                                    ui.clip_rect().intersects(response.header_response.rect);
                            }
                        }
                        if !preview.text.is_empty() {
                            let response = widgets::caption_response(ui, "Streaming response");
                            if trace_enabled {
                                intersections[0] = ui.clip_rect().intersects(response.rect);
                            }
                            assistant_markdown(ui, markdown, &preview.text);
                        }
                        note_row(ui.ctx(), Event::RowLaidOut, Some(intersections));
                    });
            }
        },
    );
    if !preview_laid_out {
        note_row(ui.ctx(), Event::RowCulled, None);
    }
}

fn empty_invitation(ui: &mut Ui, surface: Surface) {
    ui.add_space(if surface == Surface::Home { 48.0 } else { 16.0 });
    ui.vertical(|ui| {
        ui.label(
            RichText::new("What would you like to work on?")
                .size(if surface == Surface::Home { 24.0 } else { 17.0 })
                .strong(),
        );
        ui.label(
            RichText::new(
                "Plan a feature, check a pull request, or steer your agents. One conversation \
                 across all your projects.",
            )
            .color(theme::MUTED),
        );
    });
}

/// A host notice a watcher delivered (an event or a reminder).
pub fn watcher_notice(body: &TranscriptBody) -> bool {
    matches!(body, TranscriptBody::HostNotice { artifact, .. }
        if artifact.media_type == WATCHER_NOTICE_MEDIA_TYPE)
}
/// A host notice other than a watcher's (coordinator screen context).
fn other_notice(body: &TranscriptBody) -> bool {
    matches!(body, TranscriptBody::HostNotice { .. }) && !watcher_notice(body)
}

/// Lines of a watcher notice the transcript shows (its output tail can be long).
const NOTICE_LINES: usize = 40;

fn is_activity(body: &TranscriptBody) -> bool {
    !matches!(
        body,
        TranscriptBody::UserMessage { .. }
            | TranscriptBody::AssistantAttempt { .. }
            | TranscriptBody::HostNotice { .. }
    )
}

fn activity_block(ui: &mut Ui, entries: &[&TranscriptEntry]) {
    let count = entries.len();
    let title = if count == 1 {
        "Activity · 1 event".to_owned()
    } else {
        format!("Activity · {count} events")
    };
    egui::CollapsingHeader::new(RichText::new(title).color(theme::MUTED))
        .id_salt("activity")
        .default_open(false)
        .show(ui, |ui| {
            for entry in entries {
                let text: Cow<'_, str> = match &entry.body {
                    TranscriptBody::ToolCallRecorded { .. } => "Tool call recorded".into(),
                    TranscriptBody::ToolDispatchStarted { .. } => "Tool dispatch started".into(),
                    TranscriptBody::ToolResponseRecorded { .. } => "Tool result recorded".into(),
                    TranscriptBody::NativeItem { .. } => "Provider continuation material".into(),
                    TranscriptBody::ContextEpochChanged { reason, .. } => {
                        format!("Context changed: {reason:?}").into()
                    }
                    TranscriptBody::OperationUpdate { operation_id, .. } => {
                        format!("Operation {} updated", operation_id.0.as_str()).into()
                    }
                    _ => continue,
                };
                ui.label(
                    RichText::new(format!("#{}  {text}", entry.sequence.get())).color(theme::MUTED),
                );
            }
        });
}

fn assistant_markdown(ui: &mut Ui, cache: &mut CommonMarkCache, text: &str) {
    let first = ui.ctx().output(|output| output.commands.len());
    CommonMarkViewer::new().show(ui, cache, text);
    // Generated content can contain arbitrary URI schemes. Only open web URLs on click.
    ui.ctx().output_mut(|output| {
        let mut index = 0;
        output.commands.retain(|command| {
            let from_message = index >= first;
            index += 1;
            if from_message && let egui::OutputCommand::OpenUrl(link) = command {
                return link.url.starts_with("https://") || link.url.starts_with("http://");
            }
            true
        });
    });
    // Preserve owner/repository links for GitHub URLs mentioned in plain prose.
    if !text.contains("https://github.com/") {
        return;
    }
    use pulldown_cmark::{Event, Parser, Tag, TagEnd};
    let mut in_link = false;
    let mut in_code_block = false;
    for event in Parser::new(text) {
        match event {
            Event::Start(Tag::Link { .. }) => in_link = true,
            Event::End(TagEnd::Link) => in_link = false,
            Event::Start(Tag::CodeBlock(_)) => in_code_block = true,
            Event::End(TagEnd::CodeBlock) => in_code_block = false,
            Event::Text(text) if !in_link && !in_code_block => {
                for (label, url) in widgets::extract_github_links(&text) {
                    ui.hyperlink_to(label, url);
                }
            }
            _ => {}
        }
    }
}

fn entry_block(
    ui: &mut Ui,
    entry: &TranscriptEntry,
    notice_texts: &HashMap<String, String>,
    markdown: &mut CommonMarkCache,
) {
    let (who, fill) = match &entry.body {
        TranscriptBody::UserMessage { .. } => ("You", theme::RAISED),
        TranscriptBody::AssistantAttempt { .. } => ("Coordinator", theme::PANEL),
        body if watcher_notice(body) => ("Watcher", theme::RAISED),
        TranscriptBody::HostNotice { .. } => ("DevWorks", theme::PANEL),
        _ => return,
    };
    let mut bubble = |ui: &mut Ui| {
        egui::Frame::new()
            .fill(fill)
            .stroke(theme::soft_line())
            .corner_radius(theme::radius())
            .inner_margin(theme::margin(12, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width().max(0.0));
                ui.horizontal(|ui| {
                    ui.label(RichText::new(who).strong());
                    widgets::caption(ui, format!("#{}", entry.sequence.get()));
                });
                match &entry.body {
                    TranscriptBody::UserMessage { content } => {
                        for c in content {
                            match c {
                                UserContent::Text { text } => {
                                    widgets::text_with_github_links(ui, text);
                                }
                                UserContent::Attachment { artifact } => {
                                    chip(
                                        ui,
                                        format!(
                                            "Attachment · {} · {}",
                                            artifact.media_type,
                                            bytes_label(artifact.byte_length.get())
                                        ),
                                        Tone::Accent,
                                    );
                                }
                            }
                        }
                    }
                    TranscriptBody::AssistantAttempt {
                        visible_text,
                        interrupted,
                        ..
                    } => {
                        assistant_markdown(ui, markdown, visible_text);
                        if *interrupted {
                            chip(ui, "Interrupted", Tone::Attention);
                        }
                    }
                    body @ TranscriptBody::HostNotice { artifact, .. } => {
                        let text = notice_texts.get(artifact.version_id.as_str());
                        let shown = match text {
                            Some(text) if watcher_notice(body) => {
                                let lines: Vec<&str> = text.lines().collect();
                                let mut shown = lines[..lines.len().min(NOTICE_LINES)].join("\n");
                                if lines.len() > NOTICE_LINES {
                                    shown.push_str(&format!(
                                        "\n… {} more lines",
                                        lines.len() - NOTICE_LINES
                                    ));
                                }
                                shown
                            }
                            Some(text) => text.clone(),
                            None if watcher_notice(body) => "Watcher event".into(),
                            None => "Host notice".into(),
                        };
                        ui.label(RichText::new(&shown).color(theme::MUTED));
                        for (label, url) in widgets::extract_github_links(&shown) {
                            ui.hyperlink_to(label, url);
                        }
                    }
                    _ => {}
                }
            });
    };
    if matches!(&entry.body, TranscriptBody::UserMessage { .. }) {
        let width = (ui.available_width() * 0.76).min(640.0);
        ui.with_layout(Layout::right_to_left(Align::TOP), |ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(width, 0.0),
                Layout::top_down(Align::Min),
                bubble,
            );
        });
    } else {
        bubble(ui);
    }
}

pub fn bytes_label(n: i64) -> String {
    match n {
        n if n >= 1 << 20 => format!("{:.1} MB", n as f64 / f64::from(1 << 20)),
        n if n >= 1 << 10 => format!("{:.1} KB", n as f64 / 1024.0),
        n => format!("{n} B"),
    }
}

fn hosted_activity(ui: &mut Ui, activity: &[serde_json::Value]) {
    if activity.is_empty() {
        return;
    }
    if let Some(status) = activity.iter().rev().find_map(|event| {
        let update = &event["SessionUpdate"];
        (update["sessionUpdate"] == "hosted_steering_status")
            .then_some(update["status"].as_str())
            .flatten()
    }) {
        match status {
            "review_pending" => widgets::caption(
                ui,
                "Resolve Antigravity's pending approval or question before sending another instruction.",
            ),
            "not_applied" => widgets::caption(
                ui,
                "Antigravity did not confirm the instruction. Check the reply before sending it again.",
            ),
            _ => (),
        }
    }
    egui::CollapsingHeader::new("Project agent activity").show(ui, |ui| {
        egui::ScrollArea::vertical()
            .id_salt("hosted-activity")
            .max_height(180.0)
            .show(ui, |ui| {
                for event in activity {
                    if let Some(permission) = event.get("Permission") {
                        let tool = permission["tool"].as_str().unwrap_or("Tool");
                        let decision = permission["decision"].as_str().unwrap_or("Unavailable");
                        ui.label(format!("{tool} · {decision}"));
                    }
                    if let Some(update) = event.get("SessionUpdate") {
                        let title = update["title"].as_str().or_else(|| update["kind"].as_str());
                        let status = update["status"].as_str();
                        if let Some(title) = title {
                            if let Some(status) = status {
                                ui.label(format!("{title} · {status}"));
                            } else {
                                ui.label(title);
                            }
                        }
                        if let Some(changes) = update["content"].as_array() {
                            for change in changes {
                                let Some(path) = change["path"].as_str() else {
                                    continue;
                                };
                                egui::CollapsingHeader::new(format!("Changes to {path}")).show(
                                    ui,
                                    |ui| {
                                        if let Some(old) = change["oldText"].as_str() {
                                            widgets::caption(ui, "Before");
                                            ui.monospace(old);
                                        }
                                        if let Some(new) = change["newText"].as_str() {
                                            widgets::caption(ui, "After");
                                            ui.monospace(new);
                                        }
                                    },
                                );
                            }
                        }
                    }
                }
            });
    });
}

/// The composer: pending attachments, the input, the controls aligned with Send along its
/// bottom edge, and the scope / pinned model / shortcut line below its border (UI-02).
fn composer(
    ui: &mut Ui,
    chat: &mut Chat,
    surface: Surface,
    online: Result<(), &str>,
    actions: &mut Vec<ChatAction>,
    bound: f32,
) {
    let start = ui.cursor().min.y;
    let overhead = chat.composer_overheads[surface.index()];
    let mut scrolled = 0.0;
    let input_block = chat.input_block();
    let accepts_input = online.is_ok() && input_block.is_none();
    let steer = chat
        .selected
        .as_deref()
        .and_then(|id| chat.hosted_state(id))
        .and_then(|state| state.steer.clone());
    let can_edit_draft =
        online.is_ok() && (input_block.is_none() || chat.selected.is_none() || steer.is_some());
    let route_ready = chat.managed_route_ready();
    let enabled = accepts_input && route_ready && chat.sending.is_none();
    let thinking_matches = chat.thinking_off_matches_selection();
    let send_enabled = enabled && thinking_matches;
    let thinking_off_model = chat.thinking_off_model();
    let managed = chat.managed();
    let native_routing = chat.native_routing();
    if let Some(state) = chat
        .selected
        .as_deref()
        .and_then(|id| chat.hosted_state(id))
    {
        hosted_activity(ui, &state.activity);
        if steer.is_none()
            && matches!(
                state.status,
                Some(devworks_engine::WorkspaceReplyStatus::Running)
            )
            && matches!(state.selection, HostedAgentSelection::Antigravity { .. })
            && !state.stop_requested
        {
            widgets::caption(ui, "Steering is unavailable for this Antigravity reply.");
        }
    }
    let stop = chat
        .selected
        .as_deref()
        .and_then(|id| chat.hosted_state(id))
        .and_then(|state| state.stop.clone());
    let input_id = egui::Id::unique(("composer", surface.salt()));
    // The send shortcut is taken before the multiline input can turn it into a newline.
    let focused = ui.ctx().memory(|m| m.has_focus(input_id));
    if send_enabled && focused && ui.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Enter)) {
        actions.push(ChatAction::Send);
    }
    egui::Frame::new()
        .fill(theme::RAISED)
        .stroke(theme::line())
        .corner_radius(theme::radius())
        .inner_margin(theme::margin(12, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let selection = chat.selection();
            let draft = chat.draft_mut();
            // The draft and attachment areas scroll within what the measured overhead (the
            // action row, metadata line and margins) leaves of the bound.
            let row = ui.spacing().interact_size.y + ui.spacing().item_spacing.y;
            // At least one row of draft; the two areas share exactly what is left.
            let room = (bound - overhead).max(row);
            let attachments_height = if draft.attachments.is_empty() {
                0.0
            } else {
                (room * 0.4).min(96.0)
            };
            if !draft.attachments.is_empty() {
                // Attachment chips wrap inside a bounded, vertically scrolling area.
                scrolled += egui::ScrollArea::vertical()
                    .id_salt(("composer-attachments", surface.salt()))
                    .max_height(attachments_height)
                    .min_scrolled_height(attachments_height)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.set_max_width(ui.available_width());
                        // Chips are framed groups, which egui does not wrap: lay them out in
                        // rows of as many fixed-width slots as fit.
                        let slot = ATTACHMENT_CHIP_WIDTH + 96.0;
                        let per_row = ((ui.available_width() / slot) as usize).max(1);
                        for row in draft.attachments.chunks(per_row) {
                            ui.horizontal(|ui| {
                                for a in row {
                                    ui.scope(|ui| {
                                        ui.set_max_width(slot);
                                        attachment_chip(ui, a, actions);
                                    });
                                }
                            });
                        }
                    })
                    .inner_rect
                    .height();
            }
            let input_height = room - attachments_height;
            scrolled += egui::ScrollArea::vertical()
                .id_salt(("composer-input", surface.salt()))
                .max_height(input_height)
                // egui's default minimum (64) would let a small window's draft area overflow.
                .min_scrolled_height(input_height.min(row * 2.0))
                .stick_to_bottom(true)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.set_max_width(ui.available_width());
                    let input = egui::TextEdit::multiline(&mut draft.text)
                        .id(input_id)
                        .hint_text(if managed {
                            "Message this agent…"
                        } else {
                            "Ask about any project, feature, PR, or agent…"
                        })
                        .desired_rows(if surface == Surface::Home { 2 } else { 3 })
                        .desired_width(f32::INFINITY)
                        .frame(egui::Frame::NONE);
                    ui.add_enabled(can_edit_draft, input).widget_info(|| {
                        egui::WidgetInfo::labeled(
                            egui::Role::TextInput,
                            can_edit_draft,
                            if native_routing {
                                COMPOSER_LABEL
                            } else {
                                HOSTED_COMPOSER_LABEL
                            },
                        )
                    });
                })
                .inner_rect
                .height();
            ui.horizontal_wrapped(|ui| {
                if let Some(state) = chat
                    .selected
                    .as_deref()
                    .and_then(|id| chat.hosted_state(id))
                    && !state.commands.is_empty()
                {
                    ui.menu_button("Slash commands", |ui| {
                        for name in &state.commands {
                            if ui
                                .add_enabled(accepts_input, egui::Button::new(format!("/{name}")))
                                .clicked()
                            {
                                actions.push(ChatAction::InsertHostedCommand(name.clone()));
                                ui.close();
                            }
                        }
                    });
                }
                if chat.attachments_allowed()
                    && widgets::icon_button(
                        ui,
                        widgets::Icon::Plus,
                        ATTACH_LABEL,
                        ATTACH_LABEL,
                        accepts_input,
                        None,
                    )
                    .clicked()
                {
                    actions.push(ChatAction::AttachDialog);
                }
                if !managed && native_routing {
                    ui.add_enabled(
                        enabled,
                        egui::Checkbox::new(&mut chat.draft_mut().structured_reply, "JSON reply"),
                    )
                    .on_hover_text("Request one JSON object with a reply field. Requires a model that supports JSON schema.");
                    let draft = chat.draft_mut();
                    if thinking_matches && let Some(model) = &thinking_off_model {
                        let mut thinking_off = draft.thinking_off_model.is_some();
                        if ui.add_enabled(enabled, egui::Checkbox::new(&mut thinking_off, "Thinking off")).changed() {
                            draft.thinking_off_model = thinking_off.then(|| model.clone());
                        }
                    } else if draft.thinking_off_model.is_some()
                        && ui.add_enabled(enabled, egui::Button::new("Clear Thinking off")).clicked()
                    {
                        draft.thinking_off_model = None;
                    }
                }
                // A conversation's selection may be its durable pin: it is changed only once
                // the router said what it is pinned to (never over an unknown pin).
                let key = chat.draft_key();
                // The exact selection belongs to its pending save or legacy first route.
                let known = (key == NEW_DRAFT
                    || chat
                        .routing
                        .status
                        .get(&key)
                        .is_some_and(|s| s.availability.is_some()))
                    && !chat.route_selection_locked(&key);
                if native_routing {
                    selectors(
                        ui,
                        chat,
                        &selection,
                        surface,
                        accepts_input && known,
                        actions,
                    );
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let draft = chat.draft();
                    let ready = draft.is_some_and(|d| !d.is_empty() && !d.busy());
                    let why = if online.is_err() {
                        "The runtime is offline."
                    } else if let Some(reason) = input_block {
                        reason
                    } else if chat.sending.is_some() {
                        "Saving the previous message…"
                    } else if let Some(guidance) = chat.route_replacement_guidance(&chat.draft_key()) {
                        guidance
                    } else if !route_ready {
                        "Choose a confirmed route before sending."
                    } else if !thinking_matches {
                        "Select the original embedded model or clear Thinking off."
                    } else if draft.is_some_and(Draft::busy) {
                        "Waiting for attachments to be stored."
                    } else {
                        "Write a message or attach a file first."
                    };
                    let send = ui
                        .add_enabled(send_enabled && ready, egui::Button::new("Send"))
                        .on_disabled_hover_text(why)
                        .widget_info_labeled(SEND_LABEL);
                    if send.clicked() {
                        actions.push(ChatAction::Send);
                    }
                    if let Some(steer) = steer
                        && ui
                            .add_enabled(
                                online.is_ok()
                                    && draft.is_some_and(|draft| {
                                        !draft.text.trim().is_empty()
                                            && draft.text.len() <= devworks_engine::hosted_agent::MAX_STEERING_BYTES
                                            && draft.attachments.is_empty()
                                    }),
                                egui::Button::new("Send now"),
                            )
                            .on_hover_text("Steers the running reply or sends a follow-up in this chat if it has finished.")
                            .on_disabled_hover_text(
                                "Write a text instruction of up to 8 KiB to steer the active reply.",
                            )
                            .clicked()
                    {
                        actions.push(ChatAction::SteerHosted(steer));
                    }
                    if let Some(stop) = stop
                        && ui
                            .add_enabled(online.is_ok(), egui::Button::new("Stop reply"))
                            .clicked()
                    {
                        actions.push(ChatAction::StopHosted(stop));
                    }
                });
            });
        });
    ui.horizontal_wrapped(|ui| {
        if !managed {
            widgets::caption(ui, "All projects");
        }
        let key = chat.draft_key();
        if !native_routing {
            if let Some(state) = chat.hosted_state(&key) {
                widgets::caption(ui, hosted_selection_label(&state.selection));
            }
        } else if managed && !chat.routing.selections.contains_key(&key) {
            widgets::caption(ui, "Managed default");
        } else {
            widgets::caption(
                ui,
                routing::status_line(
                    &chat.routing.catalog.items,
                    &chat.selection(),
                    chat.routing.status.get(&key),
                ),
            );
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            widgets::caption(ui, "Cmd / Ctrl + Enter to send");
        });
    });
    // Measure for the next frame: the transcript is sized from the total, the draft area from
    // the overhead. A change repaints once more so both converge immediately.
    let total = ui.cursor().min.y - start;
    let i = surface.index();
    let (old_total, old_overhead) = (chat.composer_heights[i], chat.composer_overheads[i]);
    chat.composer_heights[i] = total;
    chat.composer_overheads[i] = (total - scrolled).max(0.0);
    if (total - old_total).abs() > 0.5 || (chat.composer_overheads[i] - old_overhead).abs() > 0.5 {
        ui.ctx().request_repaint();
    }
}

/// The route selector (tiers first, then named models) and the separate effort selector.
fn selectors(
    ui: &mut Ui,
    chat: &Chat,
    selection: &Selection,
    surface: Surface,
    enabled: bool,
    actions: &mut Vec<ChatAction>,
) {
    let r = &chat.routing;
    let managed = chat.managed();
    let needs_route_replacement = chat.route_replacement_guidance(&chat.draft_key()).is_some();
    let managed_default = managed && !r.selections.contains_key(&chat.draft_key());
    let route_ready = chat.managed_route_ready();
    let current = if managed_default {
        "Managed default".to_owned()
    } else {
        routing::intent_label(&r.catalog.items, &selection.intent)
    };
    let effort_text = format!("Effort: {}", routing::effort_label(&selection.effort));
    let mut picked = None;
    let route_hover = r.catalog_error.clone().unwrap_or_else(|| {
        if needs_route_replacement {
            "Choose an available model to replace the retired pin with provider-default effort."
                .into()
        } else {
            "Tiers allocate round robin; a named model is used directly.".into()
        }
    });
    ui.add_enabled_ui(enabled, |ui| {
        egui::ComboBox::from_id_salt(("model", surface.salt()))
            .selected_text(current.clone())
            .show_ui(ui, |ui| {
                let options = if needs_route_replacement {
                    routing::replacement_options(&r.catalog.items, &selection.intent)
                } else {
                    routing::options(&r.catalog.items)
                };
                for (label, intent) in options {
                    let on = !managed_default && routing::same_intent(&intent, &selection.intent);
                    if managed && !on && matches!(intent, devworks_core::protocol::records::RouteIntent::DevWorksAuto {}) {
                        // Managed automatic routing resolves from its configured input policy.
                        continue;
                    }
                    if ui.selectable_label(on, label).clicked() && (!on || !route_ready) {
                        picked = Some(intent);
                    }
                }
            })
            .response
            .on_hover_text(route_hover)
            .widget_info(|| combo_info(routing::ROUTE_LABEL, enabled, &current));
        let mut effort = None;
        let can_pick_effort = enabled && !managed_default && !needs_route_replacement;
        ui.add_enabled_ui(can_pick_effort, |ui| {
            egui::ComboBox::from_id_salt(("effort", surface.salt()))
                .selected_text(effort_text.clone())
                .show_ui(ui, |ui| {
                    for e in routing::efforts(&r.catalog.items, &selection.intent) {
                        let on = routing::effort_label(&e) == routing::effort_label(&selection.effort);
                        if ui.selectable_label(on, routing::effort_label(&e)).clicked() && !on {
                            effort = Some(e);
                        }
                    }
                })
                .response
                .on_hover_text("Effort is separate from the route; an explicit effort is only sent to a model that declares it.")
                .on_disabled_hover_text("Choose a model or tier first.")
                .widget_info(|| combo_info(routing::EFFORT_LABEL, can_pick_effort, &effort_text));
        });
        if let Some(effort) = effort {
            actions.push(ChatAction::SetSelection(Selection {
                intent: selection.intent.clone(),
                effort,
            }));
        }
    });
    if let Some(intent) = picked {
        // Ordinary route changes retain effort. Replacing a retired pin begins at provider
        // default, as disclosed by the chooser, so the inherited effort cannot block the new model.
        actions.push(ChatAction::SetSelection(Selection {
            intent,
            effort: if needs_route_replacement {
                devworks_core::protocol::records::EffortName::Default
            } else {
                selection.effort.clone()
            },
        }));
    }
}

/// A named selector with its current choice as its value.
fn combo_info(label: &str, enabled: bool, value: &str) -> egui::WidgetInfo {
    let mut info = egui::WidgetInfo::labeled(egui::Role::ComboBox, enabled, label);
    info.current_text_value = Some(value.to_owned());
    info
}

fn attachment_chip(ui: &mut Ui, a: &Attachment, actions: &mut Vec<ChatAction>) {
    egui::Frame::new()
        .fill(theme::PANEL)
        .stroke(theme::soft_line())
        .corner_radius(theme::radius())
        .inner_margin(theme::margin(6, 4))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                if let Some(t) = &a.preview {
                    ui.add(
                        egui::Image::new(t)
                            .max_size(egui::vec2(48.0, 48.0))
                            .alt_text(format!("Preview of {}", a.name)),
                    );
                }
                ui.vertical(|ui| {
                    // A chip never grows wider than this: long names and notes wrap.
                    ui.set_max_width(ATTACHMENT_CHIP_WIDTH);
                    ui.add(egui::Label::new(RichText::new(&a.name).small()).wrap());
                    let (text, tone) = match &a.state {
                        AttachState::WaitingForConversation => {
                            ("Waiting for the conversation".to_owned(), Tone::Neutral)
                        }
                        AttachState::Pasting => ("Preparing…".to_owned(), Tone::Neutral),
                        AttachState::Storing | AttachState::Saving(_) => {
                            ("Storing…".to_owned(), Tone::Neutral)
                        }
                        AttachState::Stored(r) => (
                            format!("Stored · {}", bytes_label(r.byte_length.get())),
                            Tone::Good,
                        ),
                        AttachState::Unconfirmed(_) => {
                            ("Not confirmed".to_owned(), Tone::Attention)
                        }
                        AttachState::Failed(e) => (format!("Failed: {e}"), Tone::Bad),
                    };
                    chip(ui, text, tone);
                    if matches!(a.state, AttachState::Unconfirmed(_)) {
                        let label = format!("Confirm upload of {}", a.name);
                        if ui
                            .small_button("Confirm")
                            .on_hover_text(&label)
                            .widget_info_labeled(&label)
                            .clicked()
                        {
                            actions.push(ChatAction::ConfirmAttachment(a.local));
                        }
                    }
                    if matches!(a.state, AttachState::Failed(_)) && a.path.is_some() {
                        let label = format!("Retry upload of {}", a.name);
                        if ui
                            .small_button("Retry")
                            .on_hover_text(&label)
                            .widget_info_labeled(&label)
                            .clicked()
                        {
                            actions.push(ChatAction::RetryAttachment(a.local));
                        }
                    }
                    if let Some(note) = &a.preview_note {
                        widgets::caption(ui, note.clone());
                    }
                });
                let label = format!("Remove attachment {}", a.name);
                if ui
                    .small_button("×")
                    .on_hover_text(&label)
                    .widget_info_labeled(&label)
                    .clicked()
                {
                    actions.push(ChatAction::Remove(a.local));
                }
            });
        });
}

/// The Home header: New Chat beside Coordinator instructions, reachable with either sidebar tab.
pub fn header_actions(ui: &mut Ui, online: bool, actions: &mut Vec<ChatAction>) {
    if widgets::secondary_button(ui, "Coordinator instructions").clicked() {
        actions.push(ChatAction::OpenInstructions);
    }
    if ui
        .add_enabled(online, egui::Button::new("New Chat"))
        .on_disabled_hover_text("The runtime is offline.")
        .clicked()
    {
        actions.push(ChatAction::NewChat);
    }
}

fn hosted_model_label(selection: &HostedAgentSelection) -> String {
    match selection.thinking() {
        Some(thinking) => format!("{} · {}", selection.model().as_str(), thinking.as_str()),
        None => selection.model().as_str().to_owned(),
    }
}

fn hosted_selection_label(selection: &HostedAgentSelection) -> String {
    format!(
        "{} · {}",
        selection.provider_label(),
        hosted_model_label(selection)
    )
}

pub(crate) fn project_chat_actions(
    ui: &mut Ui,
    online: bool,
    chat: &Chat,
    actions: &mut Vec<ChatAction>,
) {
    let menu = &chat.hosted_menu;
    let Some(project) = &menu.project else { return };
    ui.menu_button("Project Chat", |ui| {
        egui::ScrollArea::vertical()
            .max_height(360.0)
            .show(ui, |ui| {
                if menu.probing {
                    widgets::caption(ui, "Checking models and permissions for this worktree…");
                }
                if let Some(error) = &menu.probe_error {
                    widgets::caption(ui, error);
                }
                if ui.button("Manage CLI accounts").clicked() {
                    actions.push(ChatAction::OpenHostedProviderConnections);
                    ui.close();
                }
                match &menu.worktrees {
                    Some(Ok(trees)) if !trees.is_empty() => {
                        ui.menu_button("Prepare project worktree", |ui| {
                            for tree in trees {
                                if ui
                                    .add_enabled(
                                        online && !menu.probing,
                                        egui::Button::new(&tree.branch),
                                    )
                                    .on_hover_text(&tree.path)
                                    .clicked()
                                {
                                    actions.push(ChatAction::ProbeHosted {
                                        project: project.clone(),
                                        worktree: tree.id.clone(),
                                    });
                                    ui.close();
                                }
                            }
                        });
                    }
                    Some(Ok(_)) if menu.models.is_empty() => {
                        widgets::caption(
                            ui,
                            "Create an owned worktree for a project work item to use hosted Chat.",
                        );
                    }
                    Some(Err(error)) => {
                        widgets::caption(ui, error);
                    }
                    None if menu.models.is_empty() => {
                        widgets::caption(ui, "Finding project worktrees…");
                    }
                    _ => {}
                }
                if ui
                    .add_enabled(
                        online && !menu.probing,
                        egui::Button::new("Refresh project worktrees"),
                    )
                    .clicked()
                {
                    actions.push(ChatAction::RefreshHostedWorktrees(project.clone()));
                }
                for (offer, selection) in menu.models.iter().enumerate() {
                    let model = hosted_model_label(selection);
                    let checkout = selection.chat_checkout().and_then(|(id, _)| {
                        menu.worktrees
                            .as_ref()?
                            .as_ref()
                            .ok()?
                            .iter()
                            .find(|tree| &tree.id == id)
                    });
                    let label = match checkout {
                        Some(tree) => format!(
                            "New {} chat · {model} · {}",
                            selection.provider_label(),
                            tree.branch
                        ),
                        None => format!("New {} chat · {model}", selection.provider_label()),
                    };
                    if ui
                        .add_enabled(
                            online && !menu.probing && chat.starting.is_none(),
                            egui::Button::new(label),
                        )
                        .clicked()
                    {
                        actions.push(ChatAction::StartHosted {
                            project: project.clone(),
                            generation: menu.generation,
                            offer,
                        });
                        ui.close();
                    }
                }
                if !menu.models.is_empty() && !menu.sessions.is_empty() {
                    ui.separator();
                }
                for session in &menu.sessions {
                    if ui
                        .selectable_label(
                            chat.selected.as_deref() == Some(session.id.as_str()),
                            &session.title.0,
                        )
                        .clicked()
                    {
                        actions.push(ChatAction::OpenHosted {
                            project: project.clone(),
                            session: session.id.clone(),
                        });
                        ui.close();
                    }
                }
                if menu.history_error {
                    widgets::caption(ui, "Project Chat history unavailable.");
                    if ui
                        .add_enabled(online, egui::Button::new("Retry project Chat history"))
                        .clicked()
                    {
                        actions.push(ChatAction::MoreHosted(project.clone()));
                    }
                } else if menu.next.is_some() && ui.button("Older project chats").clicked() {
                    actions.push(ChatAction::MoreHosted(project.clone()));
                }
            });
    });
}

/// The Home right sidebar: Current first, Chat History second.
pub fn sidebar(
    ui: &mut Ui,
    chat: &mut Chat,
    online: Result<(), &str>,
    actions: &mut Vec<ChatAction>,
    watchers: &mut dyn FnMut(&mut Ui, &str),
) {
    ui.horizontal(|ui| {
        if ui
            .selectable_label(chat.tab == SidebarTab::Current, "Current")
            .clicked()
        {
            chat.tab = SidebarTab::Current;
        }
        if ui
            .selectable_label(chat.tab == SidebarTab::History, "Chat History")
            .clicked()
        {
            chat.tab = SidebarTab::History;
        }
    });
    widgets::divider(ui);
    ui.add_space(6.0);
    match chat.tab {
        SidebarTab::Current => {
            let session = chat.selected_session().map(|s| s.id.as_str().to_owned());
            egui::ScrollArea::vertical()
                .id_salt("sidebar-current")
                .show(ui, |ui| {
                    ui.label(RichText::new("Watchers").strong());
                    match session.as_deref() {
                        Some(session) => watchers(ui, session),
                        None => widgets::caption(
                            ui,
                            "Start or select a conversation to see its watchers.",
                        ),
                    }
                    ui.add_space(10.0);
                    current::show(ui, chat.current_summary.as_ref(), online, actions);
                });
        }
        SidebarTab::History => history(ui, chat, online, actions),
    }
}

fn history(ui: &mut Ui, chat: &mut Chat, online: Result<(), &str>, actions: &mut Vec<ChatAction>) {
    ui.add(
        egui::TextEdit::singleline(&mut chat.history_query)
            .hint_text("Search conversations")
            .desired_width(f32::INFINITY),
    )
    .widget_info(|| egui::WidgetInfo::labeled(egui::Role::TextInput, true, "Search conversations"));
    if let Err(reason) = online {
        widgets::state_block(
            ui,
            &ViewState::Offline {
                reason: reason.to_owned(),
            },
        );
        return;
    }
    let (mut reload, mut more) = (false, false);
    let ready = paged::gate(
        ui,
        &Ok(()),
        &chat.sessions,
        "conversations",
        &mut reload,
        &mut more,
    );
    if reload {
        actions.push(ChatAction::RetrySessions);
    }
    if more {
        actions.push(ChatAction::MoreSessions);
    }
    if !ready {
        return;
    }
    // Rows interleave a header before the first session of each date group.
    enum Row {
        Group(String),
        Session(String, String, bool),
    }
    let now = jiff::Zoned::now();
    let mut rows: Vec<Row> = Vec::new();
    let mut current = None;
    for s in chat.filtered() {
        let group = date_group(&now, last_activity(s));
        if current.as_ref() != Some(&group) {
            rows.push(Row::Group(group.label()));
            current = Some(group);
        }
        rows.push(Row::Session(
            s.id.as_str().to_owned(),
            s.title.0.clone(),
            s.closed,
        ));
    }
    if rows.is_empty() {
        widgets::state_block(
            ui,
            &ViewState::Empty {
                title: if chat.sessions.items.is_empty() {
                    "No conversations yet".into()
                } else {
                    "No conversations match".into()
                },
                body: if chat.sessions.items.is_empty() {
                    "Start one with New Chat or by sending a message.".into()
                } else {
                    "Try another search, or read older conversations.".into()
                },
            },
        );
        paged::load_more_control(ui, &chat.sessions, &mut more);
        if more {
            actions.push(ChatAction::MoreSessions);
        }
        return;
    }
    let selected = chat.selected.clone();
    virtual_list::rows(
        ui,
        &mut chat.scrolls,
        "chat-history",
        30.0,
        rows.len(),
        |ui, i| match &rows[i] {
            Row::Group(label) => {
                ui.label(RichText::new(label).small().strong().color(theme::DIM));
            }
            Row::Session(id, title, closed) => {
                ui.horizontal(|ui| {
                    let r = ui.selectable_label(selected.as_deref() == Some(id), title);
                    if r.clicked() {
                        actions.push(ChatAction::Select(id.clone()));
                    }
                    if *closed {
                        chip(ui, "Closed", Tone::Neutral);
                    }
                });
            }
        },
    );
    paged::load_more_control(ui, &chat.sessions, &mut more);
    if more {
        actions.push(ChatAction::MoreSessions);
    }
}

/// Extension for naming icon-only and selector controls for screen readers.
trait Named {
    fn widget_info_labeled(self, label: &str) -> Self;
}
impl Named for egui::Response {
    fn widget_info_labeled(self, label: &str) -> Self {
        let (enabled, label) = (self.enabled(), label.to_owned());
        let typ = if self.sense.senses_click() {
            egui::Role::Button
        } else {
            egui::Role::Unknown
        };
        self.widget_info(|| egui::WidgetInfo::labeled(typ, enabled, label.clone()));
        self
    }
}

/// Converts a failure to the notice the chat surfaces show.
pub fn failure_notice(what: &str, f: &Failure) -> (Tone, String) {
    (Tone::Bad, format!("{what}: {}", f.describe()))
}

#[cfg(test)]
mod preview_tests {
    use super::*;
    use devworks_core::protocol::{AttemptId, Id};
    use devworks_engine::providers::live::LiveTurn;
    use egui_kittest::kittest::Queryable;
    use std::{cell::RefCell, rc::Rc};

    #[test]
    fn chat_renders_reasoning_separately_and_clears_it_on_finalization() {
        let session = Id::new("reasoning-chat").unwrap();
        let mut chat = Chat::new();
        chat.selected = Some(session.as_str().into());
        chat.transcripts
            .entry(session.as_str().into())
            .or_default()
            .loaded = true;
        let mut turn = LiveTurn {
            session_id: session,
            attempt_id: AttemptId(Id::new("attempt").unwrap()),
            context_epoch: 0,
            revision: 1,
            text: String::new(),
            reasoning: "First consider the fixture.".into(),
            finalized_through: None,
        };
        chat.apply_text_preview(Some(turn.clone()));
        let state = Rc::new(RefCell::new(chat));
        let ui_state = state.clone();
        let mut harness = egui_kittest::Harness::new_ui(move |ui| {
            transcript_state(
                ui,
                &mut ui_state.borrow_mut(),
                Surface::Home,
                Ok(()),
                &mut Vec::new(),
            );
        });
        harness.run();
        assert!(harness.query_by_label("Streaming response").is_none());
        harness.get_by_label("Reasoning").click();
        harness.run();
        harness.get_by_label("First consider the fixture.");

        turn.revision += 1;
        turn.text = "The answer is ready.".into();
        state.borrow_mut().apply_text_preview(Some(turn.clone()));
        harness.run();
        harness.get_by_label("First consider the fixture.");
        harness.get_by_label("Streaming response");
        harness.get_by_label("The answer is ready.");

        turn.revision += 1;
        turn.reasoning.clear();
        turn.finalized_through = Some(5);
        state.borrow_mut().apply_text_preview(Some(turn));
        harness.run();
        assert!(harness.query_by_label("Reasoning").is_none());
        assert!(
            harness
                .query_by_label("First consider the fixture.")
                .is_none()
        );
        harness.get_by_label("The answer is ready.");
    }
}
