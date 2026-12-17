use ::omp::UiRequest;

/// Dialogs omp is waiting on, oldest first. An answer or a cancel removes the
/// card, so an answer arriving after omp closed the dialog finds nothing and
/// is never sent.
#[derive(Debug, Default)]
pub struct ApprovalQueue {
    pending: Vec<UiRequest>,
}

impl ApprovalQueue {
    /// Adds a request. One that is already pending (same id) is ignored.
    pub fn push(&mut self, req: UiRequest) {
        if !self.pending.iter().any(|r| r.id == req.id) {
            self.pending.push(req);
        }
    }

    /// omp closed the dialog `target_id`; its card goes away.
    pub fn cancel(&mut self, target_id: &str) {
        self.pending.retain(|r| r.id != target_id);
    }

    /// Takes the request `id` out for answering. `None` when it was already
    /// answered or cancelled.
    pub fn answer(&mut self, id: &str) -> Option<UiRequest> {
        let at = self.pending.iter().position(|r| r.id == id)?;
        Some(self.pending.remove(at))
    }

    pub fn pending(&self) -> &[UiRequest] {
        &self.pending
    }
}
