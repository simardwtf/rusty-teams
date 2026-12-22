//! App-wide phone database (`<app data>/phone/phone.db`), separate from the Teams cache so
//! signing out of Teams never deletes SMS history. Holds no secrets.
//!
//! Timestamps are stored as UTC text `YYYY-MM-DDTHH:MM:SS.mmmZ` (lexicographic order equals
//! time order) and read back as `DateTime<Utc>`. Phone numbers are stored as E.164 strings.

mod calls;
mod conversations;
mod error;
mod messages;
pub mod migrations;
mod settings;
mod store;

pub use calls::{CallDirection, CallId, CallResult, CallRow};
pub use conversations::{ConversationId, ConversationRow, DEFAULT_ACCOUNT};
pub use error::{Error, Result};
pub use messages::{MessageId, MessageRow, MessageStatus, OutgoingRow, Upsert};
pub use store::PhoneStore;
