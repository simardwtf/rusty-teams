use std::ffi::OsString;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Approval mode written to a fresh profile: auto-approves read-only tools
/// only, so `bash` and file edits prompt. Checked against omp 19.7.1
/// (valid values: always-ask, always-ask-cached, write, yolo; omp's own
/// default is `yolo`, which is why the profile must set this explicitly).
pub const SAFE_APPROVAL_MODE: &str = "always-ask";

/// Config-root dirname handed to omp as `PI_CONFIG_DIR`. omp joins it to
/// `$HOME` (an absolute path is appended, not honored; checked on 19.7.1), so
/// the app creates `~/.rusty-teams-omp` for omp's daemon, log and debug
/// files instead of sharing the terminal omp's `~/.omp`. omp's native-library
/// cache stays in `~/.omp/natives` regardless (version- and hash-keyed, read
/// only once extracted).
pub const OMP_CONFIG_DIRNAME: &str = ".rusty-teams-omp";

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

    /// Creates the agent directory (0700 on Unix) and publishes `config.yml`
    /// with the safe approval mode, only if no config exists yet. The file
    /// is written to a temp file, fsynced, then hard-linked into place, so a
    /// failed or killed write never leaves a partial `config.yml` behind.
    pub fn ensure(&self) -> io::Result<()> {
        let agent = self.agent_dir();
        let mut db = std::fs::DirBuilder::new();
        db.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            db.mode(0o700);
        }
        db.create(&agent)?;
        let target = agent.join("config.yml");
        if target.exists() {
            return Ok(());
        }
        let tmp = agent.join(format!(".config.yml.{}.tmp", std::process::id()));
        let content = format!("tools:\n  approvalMode: {SAFE_APPROVAL_MODE}\n");
        let result = write_temp(&tmp, content.as_bytes()).and_then(|()| {
            match std::fs::hard_link(&tmp, &target) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
                other => other,
            }
        });
        let _ = std::fs::remove_file(&tmp);
        result
    }

    /// Child environment: the parent's variables minus `TEAMS_*` and any
    /// inherited `PI_CODING_AGENT_DIR` / `PI_CONFIG_DIR`, plus this profile's
    /// agent dir and [`OMP_CONFIG_DIRNAME`].
    pub fn child_env(
        &self,
        parent: impl Iterator<Item = (OsString, OsString)>,
    ) -> Vec<(OsString, OsString)> {
        let mut env: Vec<_> = parent
            .filter(|(k, _)| {
                let k = k.to_string_lossy();
                !k.get(..6).is_some_and(|p| p.eq_ignore_ascii_case("TEAMS_"))
                    && k != "PI_CODING_AGENT_DIR"
                    && k != "PI_CONFIG_DIR"
            })
            .collect();
        env.push((
            OsString::from("PI_CODING_AGENT_DIR"),
            self.agent_dir().into_os_string(),
        ));
        env.push((
            OsString::from("PI_CONFIG_DIR"),
            OsString::from(OMP_CONFIG_DIRNAME),
        ));
        env
    }
}

fn write_temp(path: &Path, content: &[u8]) -> io::Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path)?;
    f.write_all(content)?;
    f.sync_all()
}
