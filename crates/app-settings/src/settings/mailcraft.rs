//! Settings → MailCraft. The page lives with the rest of MailCraft in `crate::mailcraft`; this
//! routes the section to it and lends it the rows of the other settings pages.

use gpui_kit::IntoElement;

pub(crate) use super::rows::{
    Choice, ROW_INSET, control_row, select, stacked_field, text_button, toggle_row,
};

pub fn render() -> impl IntoElement {
    crate::mailcraft::settings_page::SettingsPage
}
