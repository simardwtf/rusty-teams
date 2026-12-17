use std::path::PathBuf;
use std::time::SystemTime;

use ::omp::{LiveSession, SessionSummary};
use chrono::{DateTime, FixedOffset, Local, NaiveDate, Offset, TimeZone};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupKind {
    Live,
    Today,
    Yesterday,
    Older,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionEntry {
    pub id: String,
    pub title: Option<String>,
    pub cwd: PathBuf,
    /// Last write of the session file; `None` for a live session not yet saved.
    pub modified: Option<SystemTime>,
    /// Session file, when one exists.
    pub path: Option<PathBuf>,
    pub live: bool,
    pub busy: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionGroup {
    pub kind: GroupKind,
    pub entries: Vec<SessionEntry>,
}

/// The session sidebar: live sessions first, then saved ones by day. Empty
/// groups are left out; headings are the view's to localise.
#[derive(Debug, Default)]
pub struct SessionListModel {
    groups: Vec<SessionGroup>,
}

impl SessionListModel {
    /// Groups by calendar day in the local time zone.
    pub fn build(live: &[LiveSession], history: &[SessionSummary], now: SystemTime) -> Self {
        let offset = DateTime::<Local>::from(now).offset().fix();
        Self::build_at(live, history, now, offset)
    }

    /// [`build`](Self::build) with an explicit day boundary offset.
    pub fn build_at(
        live: &[LiveSession],
        history: &[SessionSummary],
        now: SystemTime,
        offset: FixedOffset,
    ) -> Self {
        let day_of = |t: SystemTime| -> NaiveDate {
            offset
                .from_utc_datetime(&DateTime::<chrono::Utc>::from(t).naive_utc())
                .date_naive()
        };
        let today = day_of(now);

        let mut live_sorted: Vec<&LiveSession> = live.iter().collect();
        live_sorted.sort_by_key(|l| std::cmp::Reverse(l.last_activity));
        let live_entries: Vec<SessionEntry> = live_sorted
            .into_iter()
            .map(|l| {
                let saved = history.iter().find(|h| h.id == l.session_id);
                SessionEntry {
                    id: l.session_id.clone(),
                    title: saved.and_then(|h| h.title.clone()),
                    cwd: l.cwd.clone(),
                    modified: saved.map(|h| h.modified),
                    path: saved.map(|h| h.path.clone()),
                    live: true,
                    busy: l.busy,
                }
            })
            .collect();

        let mut saved: Vec<&SessionSummary> = history
            .iter()
            .filter(|h| !live.iter().any(|l| l.session_id == h.id))
            .collect();
        saved.sort_by_key(|h| std::cmp::Reverse(h.modified));

        let mut groups = Vec::new();
        if !live_entries.is_empty() {
            groups.push(SessionGroup {
                kind: GroupKind::Live,
                entries: live_entries,
            });
        }
        for kind in [GroupKind::Today, GroupKind::Yesterday, GroupKind::Older] {
            let entries: Vec<SessionEntry> = saved
                .iter()
                .filter(|h| {
                    // A file dated in the future (clock skew) counts as today.
                    let age = today.signed_duration_since(day_of(h.modified)).num_days();
                    match kind {
                        GroupKind::Today => age <= 0,
                        GroupKind::Yesterday => age == 1,
                        _ => age > 1,
                    }
                })
                .map(|h| SessionEntry {
                    id: h.id.clone(),
                    title: h.title.clone(),
                    cwd: h.cwd.clone(),
                    modified: Some(h.modified),
                    path: Some(h.path.clone()),
                    live: false,
                    busy: false,
                })
                .collect();
            if !entries.is_empty() {
                groups.push(SessionGroup { kind, entries });
            }
        }
        Self { groups }
    }

    pub fn groups(&self) -> &[SessionGroup] {
        &self.groups
    }

    /// Entries whose title or working directory contains `query`, ignoring
    /// case, in list order. A blank query matches everything.
    pub fn search(&self, query: &str) -> Vec<&SessionEntry> {
        let query = query.trim().to_lowercase();
        self.groups
            .iter()
            .flat_map(|g| &g.entries)
            .filter(|e| {
                query.is_empty()
                    || e.title
                        .as_deref()
                        .is_some_and(|t| t.to_lowercase().contains(&query))
                    || e.cwd.to_string_lossy().to_lowercase().contains(&query)
            })
            .collect()
    }
}
