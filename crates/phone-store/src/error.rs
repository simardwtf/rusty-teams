use std::fmt;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    Sqlite(rusqlite::Error),
    Io {
        path: String,
        source: std::io::Error,
    },
    SchemaTooNew {
        found: i64,
        supported: i64,
    },
    /// A stored value could not be read back (bad number, timestamp or enum text).
    Corrupt(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sqlite(e) => write!(f, "phone database error: {e}"),
            Self::Io { path, source } => write!(f, "cannot prepare {path}: {source}"),
            Self::SchemaTooNew { found, supported } => write!(
                f,
                "phone database schema {found} is newer than supported {supported}"
            ),
            Self::Corrupt(what) => write!(f, "phone database holds an invalid {what}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Sqlite(e) => Some(e),
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Self::Sqlite(e)
    }
}
