use phone_store::MessageId;
use state::phone::model::ComposerState;

#[derive(Default)]
enum SendGate {
    #[default]
    Ready,
    Claiming,
    Pending(MessageId),
}

impl SendGate {
    fn enabled(&self, draft: ComposerState) -> bool {
        matches!(self, Self::Ready) && draft.can_send
    }

    // Close synchronously, before either Enter or a click can submit the same draft again.
    fn activate<T>(&mut self, draft: ComposerState, send: impl FnOnce() -> T) -> Option<T> {
        if !self.enabled(draft) {
            return None;
        }
        *self = Self::Claiming;
        Some(send())
    }

    fn claimed(&mut self, id: MessageId) {
        *self = Self::Pending(id);
    }

    fn visible(&mut self, id: MessageId) {
        if matches!(self, Self::Pending(pending) if *pending == id) {
            *self = Self::Ready;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::SendGate;
    use phone_core::{DailyUsage, SmsRules};
    use phone_store::{DEFAULT_ACCOUNT, MessageId, PhoneStore};
    use state::phone::{model::PhoneModel, sync::SyncEvent};

    #[test]
    fn send_refuses_empty_long_and_exhausted_drafts() {
        let mut model = PhoneModel::new(DEFAULT_ACCOUNT, SmsRules::default());
        let gate = SendGate::default();
        assert!(!gate.enabled(model.composer("")));
        assert!(!gate.enabled(model.composer("  ")));
        assert!(gate.enabled(model.composer(&"é".repeat(160))));
        assert!(!gate.enabled(model.composer(&"é".repeat(161))));
        model.apply_event(&PhoneStore::open_in_memory().unwrap(), &SyncEvent::DailyUsage(DailyUsage::Exhausted)).unwrap();
        assert!(!gate.enabled(model.composer("hello")));
    }

    #[test]
    fn double_activation_submits_once_until_the_claim_is_visible() {
        let mut gate = SendGate::default();
        let draft = PhoneModel::new(DEFAULT_ACCOUNT, SmsRules::default()).composer("hello");
        let mut sends = 0;
        for _ in 0..2 {
            gate.activate(draft, || sends += 1);
        }
        assert_eq!(sends, 1);
        gate.claimed(MessageId(7));
        gate.visible(MessageId(6));
        assert!(!gate.enabled(draft));
        gate.visible(MessageId(7));
        assert!(gate.enabled(draft));
    }
}
