use std::collections::VecDeque;

use ::omp::UiRequest;

/// Request ids remembered after their card went away, so a re-delivered
/// request cannot open a card again.
const RESOLVED_MEMORY: usize = 256;

/// Dialogs omp is waiting on, oldest first. An answer or a cancel removes the
/// card, so an answer arriving after omp closed the dialog finds nothing and
/// is never sent. A request whose card went away (answered, cancelled, or
/// cleared because the child ended) never opens a card again.
#[derive(Debug, Default)]
pub struct ApprovalQueue {
    pending: Vec<UiRequest>,
    /// The most recent ids whose card went away, oldest first.
    resolved: VecDeque<String>,
}

impl ApprovalQueue {
    /// Adds a request. One that is already pending (same id), or whose card
    /// went away before, is ignored.
    pub fn push(&mut self, req: UiRequest) {
        if !self.pending.iter().any(|r| r.id == req.id) && !self.resolved.contains(&req.id) {
            self.pending.push(req);
        }
    }

    /// omp closed the dialog `target_id`; its card goes away.
    pub fn cancel(&mut self, target_id: &str) {
        self.pending.retain(|r| r.id != target_id);
        self.remember(target_id.to_owned());
    }

    /// Takes the request `id` out for answering. `None` when it was already
    /// answered, cancelled or cleared.
    pub fn answer(&mut self, id: &str) -> Option<UiRequest> {
        let at = self.pending.iter().position(|r| r.id == id)?;
        let req = self.pending.remove(at);
        self.remember(req.id.clone());
        Some(req)
    }

    /// The child is gone (`Event::Exited`, `HostEvent::Ended`): nobody waits
    /// on these dialogs any more, so every card goes away.
    pub fn clear(&mut self) {
        let gone: Vec<UiRequest> = self.pending.drain(..).collect();
        for req in gone {
            self.remember(req.id);
        }
    }

    pub fn pending(&self) -> &[UiRequest] {
        &self.pending
    }

    fn remember(&mut self, id: String) {
        if self.resolved.contains(&id) {
            return;
        }
        if self.resolved.len() == RESOLVED_MEMORY {
            self.resolved.pop_front();
        }
        self.resolved.push_back(id);
    }
}
