use std::ffi::OsString;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Approval mode written to a fresh profile: auto-approves read-only tools
/// only, so `bash` and file edits prompt. Checked against omp 19.7.1
/// (valid values: always-ask, always-ask-cached, write, yolo; omp's own
/// default is `yolo`, which is why the profile must set this explicitly).
pub const SAFE_APPROVAL_MODE: &str = "always-ask";

/// Isolated omp profile: `<root>/agent` is used as `PI_CODING_AGENT_DIR`.
#[derive(Debug, Clone)]
pub struct ProfileDir {
    root: PathBuf,
}

impl ProfileDir {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn agent_dir(&self) -> PathBuf {
        self.root.join("agent")
    }

    pub fn sessions_dir(&self) -> PathBuf {
        self.agent_dir().join("sessions")
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Creates the agent directory and writes `config.yml` with the safe
    /// approval mode, only if no config exists yet.
    pub fn ensure(&self) -> io::Result<()> {
        let agent = self.agent_dir();
        std::fs::create_dir_all(&agent)?;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(agent.join("config.yml")) {
            Ok(mut f) => {
                write!(f, "tools:\n  approvalMode: {SAFE_APPROVAL_MODE}\n")?;
                f.sync_all()
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Child environment: the parent's variables minus `TEAMS_*` and any
    /// inherited `PI_CODING_AGENT_DIR`, plus this profile's agent dir.
    pub fn child_env(
        &self,
        parent: impl Iterator<Item = (OsString, OsString)>,
    ) -> Vec<(OsString, OsString)> {
        let mut env: Vec<_> = parent
            .filter(|(k, _)| {
                let k = k.to_string_lossy();
                !k.starts_with("TEAMS_") && k != "PI_CODING_AGENT_DIR"
            })
            .collect();
        env.push((
            OsString::from("PI_CODING_AGENT_DIR"),
            self.agent_dir().into_os_string(),
        ));
        env
    }
}
