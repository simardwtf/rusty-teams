//! Read-only index of omp session files.
//!
//! Sessions live at `<sessions_dir>/<encoded-cwd>/<timestamp>_<uuid>.jsonl`.
//! Current files start with a fixed-width `type:"title"` slot line, then the
//! `type:"session"` header; legacy files start with the header. Only the first
//! [`PREFIX_BYTES`] of each file are read and transcripts are never parsed.

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::Value;

/// The title slot (256 bytes) and the header must fit in this prefix.
const PREFIX_BYTES: u64 = 4096;

/// How far past the header an untitled file is searched for its first message.
const SCAN_BYTES: u64 = 256 * 1024;

/// Bytes of each entry line inspected to recognise a `message` entry.
const HEAD_BYTES: usize = 24;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    pub id: String,
    pub path: PathBuf,
    pub cwd: PathBuf,
    pub title: Option<String>,
    pub modified: SystemTime,
    pub parent: Option<String>,
}

/// Lists the sessions under `sessions_dir` (`*/*.jsonl`), newest first by mtime.
///
/// Unreadable, malformed and untitled empty-stub files are skipped. A missing
/// directory yields an empty list.
pub fn scan_sessions(sessions_dir: &Path) -> Vec<SessionSummary> {
    let mut found = Vec::new();
    let Ok(buckets) = fs::read_dir(sessions_dir) else {
        return found;
    };
    for bucket in buckets.flatten() {
        let Ok(files) = fs::read_dir(bucket.path()) else {
            continue;
        };
        for file in files.flatten() {
            let path = file.path();
            if path.extension().is_some_and(|e| e == "jsonl") {
                found.extend(summarize(&path));
            }
        }
    }
    found.sort_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| a.path.cmp(&b.path))
    });
    found
}

fn summarize(path: &Path) -> Option<SessionSummary> {
    let file = File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let modified = meta.modified().ok()?;
    let mut prefix = Vec::new();
    (&file).take(PREFIX_BYTES).read_to_end(&mut prefix).ok()?;
    let complete = (prefix.len() as u64) < PREFIX_BYTES;

    // A line only counts once its newline is inside the prefix, or the file ended.
    let mut rest = prefix.as_slice();
    let mut next_line = || {
        let end = match rest.iter().position(|&b| b == b'\n') {
            Some(end) => end,
            None if complete => rest.len(),
            None => return None,
        };
        let line = &rest[..end];
        rest = rest.get(end + 1..).unwrap_or_default();
        Some(line)
    };

    let mut first = serde_json::from_slice::<Value>(next_line()?).ok()?;
    let mut slot_title = None;
    if first.get("type").and_then(Value::as_str) == Some("title") {
        slot_title = non_empty(first.get("title"));
        first = serde_json::from_slice(next_line()?).ok()?;
    }
    if first.get("type").and_then(Value::as_str) != Some("session") {
        return None;
    }
    let id = first.get("id")?.as_str()?.to_owned();
    let cwd = PathBuf::from(first.get("cwd")?.as_str()?);
    let title = slot_title.or_else(|| non_empty(first.get("title")));
    let parent = non_empty(first.get("parentSession"));

    if title.is_none() {
        let offset = (prefix.len() - rest.len()) as u64;
        if !has_entries(file, offset, meta.len())? {
            return None;
        }
    }
    Some(SessionSummary {
        id,
        path: path.to_owned(),
        cwd,
        title,
        modified,
        parent,
    })
}

fn non_empty(v: Option<&Value>) -> Option<String> {
    v?.as_str().filter(|s| !s.is_empty()).map(str::to_owned)
}

/// An untitled file is an empty stub unless a `message` entry follows the
/// header. Entry lines are walked without buffering them (only the first
/// [`HEAD_BYTES`] of each are kept), for at most [`SCAN_BYTES`] past the header;
/// a file that goes on beyond that without a message is treated as non-empty.
fn has_entries(mut file: File, offset: u64, len: u64) -> Option<bool> {
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut reader = BufReader::new(file);
    let mut scanned = 0u64;
    let mut head = [0u8; HEAD_BYTES];
    let mut head_len = 0;
    let mut at_line_start = true;
    while scanned < SCAN_BYTES {
        let buf = reader.fill_buf().ok()?;
        if buf.is_empty() {
            // EOF; an unterminated final line still counts.
            let last = !at_line_start && head[..head_len].starts_with(br#"{"type":"message""#);
            return Some(last);
        }
        let take = buf.len().min((SCAN_BYTES - scanned) as usize);
        let mut used = 0;
        while used < take {
            if at_line_start {
                head_len = 0;
                at_line_start = false;
            }
            let chunk = &buf[used..take];
            let end = chunk.iter().position(|&b| b == b'\n');
            let line_part = &chunk[..end.unwrap_or(chunk.len())];
            let room = HEAD_BYTES - head_len;
            let n = line_part.len().min(room);
            head[head_len..head_len + n].copy_from_slice(&line_part[..n]);
            head_len += n;
            used += line_part.len();
            if end.is_some() {
                used += 1;
                at_line_start = true;
                if head[..head_len].starts_with(br#"{"type":"message""#) {
                    return Some(true);
                }
            }
        }
        reader.consume(take);
        scanned += take as u64;
    }
    // Past the bound with no message seen: more content than boilerplate.
    // An unterminated final line is still checked above only when it ended.
    Some(offset + scanned < len || head[..head_len].starts_with(br#"{"type":"message""#))
}
