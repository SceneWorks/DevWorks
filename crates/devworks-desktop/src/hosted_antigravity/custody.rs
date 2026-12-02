//! Same-boot ownership of idle, running Antigravity Chat sessions.
use super::{AntigravitySession, Authority, HostedAgentSelection, Id, ProjectId, SessionEvent};
use devworks_core::locks::LockExt;
use devworks_core::ports::storage::StoredHostedNativeSession;
use devworks_core::services::approvals::hosted_permission::Worktree;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};

const MAX_IDLE_CHATS: usize = 4;
const CHAT_IDLE_LIMIT: Duration = Duration::from_secs(5 * 60);

pub(super) struct ChildSession {
    pub(super) session: AntigravitySession,
    pub(super) feed: mpsc::Receiver<SessionEvent>,
    pub(super) process: Id,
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

#[derive(Default)]
pub(super) struct ChatCustody {
    entries: Mutex<HashMap<Id, Entry>>,
    reaper: OnceLock<()>,
    closed: AtomicBool,
}

impl ChatCustody {
    pub(super) fn close_chat(&self, id: &Id) {
        self.entries.locked().remove(id);
    }

    pub(super) fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.entries.locked().clear();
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
