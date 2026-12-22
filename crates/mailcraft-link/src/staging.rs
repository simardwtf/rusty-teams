use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const MAX_NAME_BYTES: usize = 200;

/// A private area for copies of files that are about to be attached.
///
/// Each file gets its own `<root>/<uuid>/` directory (mode 0700 on Unix).
#[derive(Clone, Debug)]
pub struct Staging {
    root: PathBuf,
}

impl Staging {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// Makes a fresh slot directory and returns the path for `name` inside it.
    pub fn slot(&self, name: &str) -> io::Result<PathBuf> {
        create_private_dir(&self.root, true)?;
        let dir = self.root.join(uuid::Uuid::new_v4().to_string());
        create_private_dir(&dir, false)?;
        Ok(dir.join(sanitize_name(name)))
    }

    /// Removes a staged file and its slot directory. Refuses anything that is not a file directly
    /// inside a slot directly inside the root. When the file is not there (its download failed),
    /// removes the slot directory if nothing else is in it.
    pub fn release(&self, path: &Path) -> io::Result<()> {
        let root = fs::canonicalize(&self.root)?;
        let in_root = |slot: &Path| slot.parent() == Some(root.as_path());
        let real = match fs::canonicalize(path) {
            Ok(real) => real,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let slot = match path.parent() {
                    Some(slot) if !slot.as_os_str().is_empty() => fs::canonicalize(slot)?,
                    _ => return Err(outside()),
                };
                if !in_root(&slot) {
                    return Err(outside());
                }
                return fs::remove_dir(slot);
            }
            Err(error) => return Err(error),
        };
        let slot = real
            .parent()
            .filter(|slot| in_root(slot))
            .ok_or_else(outside)?;
        if fs::symlink_metadata(&real)?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "path is a directory",
            ));
        }
        fs::remove_file(&real)?;
        fs::remove_dir(slot)
    }

    /// Removes the whole slot directory of a staged file, whatever it holds. For a slot whose
    /// download misbehaved: `release` refuses a link or a stranger, and the slot would stay
    /// until the next sweep. Refuses a slot that is not directly inside the root, or is a link.
    pub fn discard(&self, slot_file: &Path) -> io::Result<()> {
        let root = fs::canonicalize(&self.root)?;
        let slot = match slot_file.parent() {
            Some(slot) if !slot.as_os_str().is_empty() => slot,
            _ => return Err(outside()),
        };
        if fs::symlink_metadata(slot)?.file_type().is_symlink() {
            return Err(outside());
        }
        let real = fs::canonicalize(slot)?;
        if real.parent() != Some(root.as_path()) {
            return Err(outside());
        }
        fs::remove_dir_all(real)
    }

    /// Removes slot directories last modified more than `older_than` ago.
    /// Returns how many were removed.
    pub fn sweep(&self, older_than: Duration) -> usize {
        let Ok(entries) = fs::read_dir(&self.root) else {
            return 0;
        };
        let now = SystemTime::now();
        let mut removed = 0;
        for entry in entries.flatten() {
            let Ok(meta) = fs::symlink_metadata(entry.path()) else {
                continue;
            };
            if !meta.is_dir() {
                continue;
            }
            let old = meta
                .modified()
                .ok()
                .and_then(|modified| now.duration_since(modified).ok())
                .is_some_and(|age| age > older_than);
            if old && fs::remove_dir_all(entry.path()).is_ok() {
                removed += 1;
            }
        }
        removed
    }
}

fn outside() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "path is not inside the staging area",
    )
}

#[cfg(unix)]
fn create_private_dir(path: &Path, recursive: bool) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .recursive(recursive)
        .mode(0o700)
        .create(path)
}

#[cfg(not(unix))]
fn create_private_dir(path: &Path, recursive: bool) -> io::Result<()> {
    fs::DirBuilder::new().recursive(recursive).create(path)
}

/// A file name that is safe to create inside a slot: the last path component,
/// no control characters, no leading dots or spaces, at most 200 bytes with
/// the extension kept.
pub fn sanitize_name(name: &str) -> String {
    let last = name.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = last.chars().filter(|c| !c.is_control()).collect();
    let cleaned = cleaned.trim_start_matches(['.', ' ']).trim_end();
    if cleaned.is_empty() {
        return "file".to_owned();
    }
    if cleaned.len() <= MAX_NAME_BYTES {
        return cleaned.to_owned();
    }
    let ext_start = cleaned
        .rfind('.')
        .filter(|&i| i > 0 && cleaned.len() - i < MAX_NAME_BYTES / 2)
        .unwrap_or(cleaned.len());
    let (stem, ext) = cleaned.split_at(ext_start);
    let mut end = MAX_NAME_BYTES - ext.len();
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{ext}", &stem[..end])
}
