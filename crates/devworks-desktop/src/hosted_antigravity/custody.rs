//! Same-boot ownership of idle, running Antigravity Chat sessions.
use super::{AntigravitySession, Authority, HostedAgentSelection, Id, ProjectId, SessionEvent};
use devworks_adapters::process::antigravity::AntigravityProfileStamp;
use devworks_core::locks::LockExt;
use devworks_core::ports::storage::{StorageError, StoredHostedNativeSession};
use devworks_core::services::approvals::hosted_permission::Worktree;
use devworks_engine::hosted_agent::HostedSteering;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};

const MAX_IDLE_CHATS: usize = 4;
const CHAT_IDLE_LIMIT: Duration = Duration::from_secs(5 * 60);

pub(super) struct ChildSession {
    pub(super) session: AntigravitySession,
    pub(super) feed: mpsc::Receiver<SessionEvent>,
    pub(super) process: Id,
    pub(super) profile: AntigravityProfileStamp,
}

pub(super) struct IdleChat {
    pub(super) child: ChildSession,
    pub(super) owner: Arc<Authority>,
    pub(super) project: ProjectId,
    pub(super) selection: HostedAgentSelection,
    pub(super) worktree: Worktree,
    pub(super) path: PathBuf,
    pub(super) binding: StoredHostedNativeSession,
    pub(super) last_stop: watch::Receiver<bool>,
}

struct Entry {
    expires: Instant,
    chat: IdleChat,
}

impl Entry {
    fn current(&self, now: Instant) -> bool {
        now < self.expires && self.chat.child.session.is_active() && !*self.chat.last_stop.borrow()
    }
}

struct SteeringSlot {
    project: ProjectId,
    turn: Id,
    stop: watch::Receiver<bool>,
    pending: Arc<AtomicBool>,
    waiting_for_review: Arc<AtomicBool>,
    send: mpsc::Sender<QueuedSteering>,
}

impl SteeringSlot {
    fn available(&self, project: &ProjectId, turn: &Id) -> bool {
        &self.project == project
            && &self.turn == turn
            && !*self.stop.borrow()
            && self.stop.has_changed().is_ok()
            && !self.send.is_closed()
            && !self.pending.load(Ordering::Acquire)
            && !self.waiting_for_review.load(Ordering::Acquire)
    }
}

pub(super) struct QueuedSteering {
    pub(super) message: Option<HostedSteering>,
    pending: Arc<AtomicBool>,
    saved: Option<SyncSender<()>>,
}
impl QueuedSteering {
    pub(super) fn acknowledge_saved(&mut self) {
        if let Some(saved) = self.saved.take() {
            let _ = saved.send(());
        }
    }
}
impl Drop for QueuedSteering {
    fn drop(&mut self) {
        self.pending.store(false, Ordering::Release);
    }
}

pub(super) struct ActiveSteering {
    custody: Arc<ChatCustody>,
    session: Id,
    turn: Id,
    waiting_for_review: Arc<AtomicBool>,
    pub(super) receive: mpsc::Receiver<QueuedSteering>,
}
impl ActiveSteering {
    pub(super) fn set_waiting_for_review(&self, waiting: bool) {
        self.waiting_for_review.store(waiting, Ordering::Release);
    }

    pub(super) fn finish(mut self) -> Option<QueuedSteering> {
        self.revoke();
        self.receive.close();
        self.receive.try_recv().ok()
    }

    fn revoke(&self) {
        let mut slots = self.custody.steering.locked();
        if slots
            .get(&self.session)
            .is_some_and(|slot| slot.turn == self.turn)
        {
            slots.remove(&self.session);
        }
    }
}
impl Drop for ActiveSteering {
    fn drop(&mut self) {
        self.revoke();
    }
}

#[derive(Default)]
pub(super) struct ChatCustody {
    steering: Mutex<HashMap<Id, SteeringSlot>>,
    entries: Mutex<HashMap<Id, Entry>>,
    reaper: OnceLock<()>,
    closed: AtomicBool,
}

impl ChatCustody {
    pub(super) fn activate_steering(
        self: &Arc<Self>,
        project: ProjectId,
        session: Id,
        turn: Id,
        stop: watch::Receiver<bool>,
    ) -> Option<ActiveSteering> {
        let mut slots = self.steering.locked();
        if self.closed.load(Ordering::Acquire) || slots.contains_key(&session) {
            return None;
        }
        let (send, receive) = mpsc::channel(1);
        let waiting_for_review = Arc::new(AtomicBool::new(false));
        slots.insert(
            session.clone(),
            SteeringSlot {
                project,
                turn: turn.clone(),
                stop,
                pending: Arc::new(AtomicBool::new(false)),
                waiting_for_review: waiting_for_review.clone(),
                send,
            },
        );
        Some(ActiveSteering {
            custody: self.clone(),
            session,
            turn,
            waiting_for_review,
            receive,
        })
    }

    pub(super) fn can_steer(&self, project: &ProjectId, session: &Id, turn: &Id) -> bool {
        self.steering
            .locked()
            .get(session)
            .is_some_and(|slot| slot.available(project, turn))
    }

    pub(super) fn steer(
        &self,
        project: &ProjectId,
        session: &Id,
        turn: &Id,
        message: HostedSteering,
    ) -> Result<(), StorageError> {
        let (saved, receipt) = sync_channel(1);
        {
            let slots = self.steering.locked();
            let slot = slots
                .get(session)
                .filter(|slot| slot.available(project, turn))
                .ok_or(StorageError::ScopeDenied)?;
            slot.pending.store(true, Ordering::Release);
            slot.send
                .try_send(QueuedSteering {
                    message: Some(message),
                    pending: slot.pending.clone(),
                    saved: Some(saved),
                })
                .map_err(|_| StorageError::ScopeDenied)?;
        }
        // The desktop network worker waits for the transcript commit. If the
        // turn drops its queue without saving this message, the draft stays open.
        receipt.recv().map_err(|_| StorageError::ScopeDenied)
    }

    pub(super) fn close_chat(&self, id: &Id) {
        self.steering.locked().remove(id);
        self.entries.locked().remove(id);
    }

    pub(super) fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.steering.locked().clear();
        self.entries.locked().clear();
    }

    pub(super) fn attachment_capabilities(
        &self,
        project: &ProjectId,
        id: &Id,
        retained: &StoredHostedNativeSession,
    ) -> super::HostedChatAttachmentCapabilities {
        self.entries
            .locked()
            .get(id)
            .filter(|entry| {
                entry.current(Instant::now())
                    && &entry.chat.project == project
                    && &entry.chat.binding == retained
            })
            .map(|entry| entry.chat.child.session.attachment_capabilities())
            .unwrap_or_default()
    }

    pub(super) fn can_continue(
        &self,
        project: &ProjectId,
        id: &Id,
        retained: &StoredHostedNativeSession,
    ) -> bool {
        self.entries.locked().get(id).is_some_and(|entry| {
            entry.current(Instant::now())
                && &entry.chat.project == project
                && &entry.chat.binding == retained
        })
    }

    pub(super) fn take(&self, id: &Id) -> Option<IdleChat> {
        let entry = self.entries.locked().remove(id)?;
        entry.current(Instant::now()).then_some(entry.chat)
    }

    pub(super) fn retain(self: &Arc<Self>, id: Id, chat: IdleChat) {
        {
            let now = Instant::now();
            let mut entries = self.entries.locked();
            if self.closed.load(Ordering::Acquire) {
                return;
            }
            entries.retain(|_, entry| entry.current(now));
            if entries.len() == MAX_IDLE_CHATS
                && let Some(oldest) = entries
                    .iter()
                    .min_by_key(|(_, entry)| entry.expires)
                    .map(|(id, _)| id.clone())
            {
                entries.remove(&oldest);
            }
            entries.insert(
                id,
                Entry {
                    expires: now + CHAT_IDLE_LIMIT,
                    chat,
                },
            );
        }
        // Dropping an idle entry closes the ACP command and shutdown channels. The existing
        // session worker observes the close and settles the supervised process tree. The
        // runtime's normal owned-process shutdown also covers all retained children.
        self.reaper.get_or_init(|| {
            let custody = Arc::downgrade(self);
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    let Some(custody) = custody.upgrade() else {
                        break;
                    };
                    if custody.closed.load(Ordering::Acquire) {
                        break;
                    }
                    let now = Instant::now();
                    custody
                        .entries
                        .locked()
                        .retain(|_, entry| entry.current(now));
                }
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steering_is_available_for_one_active_chat_turn_and_revoked_on_stop() {
        let custody = Arc::new(ChatCustody::default());
        let project = ProjectId(Id::new("project").unwrap());
        let foreign = ProjectId(Id::new("other-project").unwrap());
        let chat = Id::new("chat").unwrap();
        let turn = Id::new("reply").unwrap();
        let next = Id::new("next-reply").unwrap();
        let (cancel, stop) = watch::channel(false);
        let active = custody
            .activate_steering(project.clone(), chat.clone(), turn.clone(), stop.clone())
            .unwrap();
        assert!(custody.can_steer(&project, &chat, &turn));
        active.set_waiting_for_review(true);
        assert!(!custody.can_steer(&project, &chat, &turn));
        active.set_waiting_for_review(false);
        assert!(custody.can_steer(&project, &chat, &turn));
        assert!(!custody.can_steer(&foreign, &chat, &turn));
        assert!(!custody.can_steer(&project, &chat, &next));
        assert!(
            custody
                .activate_steering(project.clone(), chat.clone(), next.clone(), stop)
                .is_none()
        );
        cancel.send_replace(true);
        assert!(!custody.can_steer(&project, &chat, &turn));
        drop(active);

        let (_next_sender, stop) = watch::channel(false);
        let current = custody
            .activate_steering(project.clone(), chat.clone(), next.clone(), stop)
            .unwrap();
        assert!(custody.can_steer(&project, &chat, &next));
        assert!(!custody.can_steer(&project, &chat, &turn));
        assert!(current.finish().is_none());
        assert!(!custody.can_steer(&project, &chat, &next));
    }

    #[test]
    fn stopping_before_dequeue_drops_the_unacknowledged_steering_receipt() {
        let custody = Arc::new(ChatCustody::default());
        let project = ProjectId(Id::new("project").unwrap());
        let chat = Id::new("chat").unwrap();
        let turn = Id::new("reply").unwrap();
        let (stop, stopped) = watch::channel(false);
        let active = custody
            .activate_steering(project, chat.clone(), turn, stopped)
            .unwrap();
        let (saved, receipt) = sync_channel(1);
        let pending = {
            let slots = custody.steering.locked();
            let slot = slots.get(&chat).unwrap();
            slot.pending.store(true, Ordering::Release);
            assert!(
                slot.send
                    .try_send(QueuedSteering {
                        message: None,
                        pending: slot.pending.clone(),
                        saved: Some(saved),
                    })
                    .is_ok(),
                "queue an instruction before Stop"
            );
            slot.pending.clone()
        };
        assert_eq!(
            receipt.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        );
        stop.send_replace(true);
        drop(active);
        assert_eq!(
            receipt.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        );
        assert!(!pending.load(Ordering::Acquire));
    }
}
