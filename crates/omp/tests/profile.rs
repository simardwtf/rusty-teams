use omp::{ProfileDir, SAFE_APPROVAL_MODE};
use std::ffi::OsString;

#[test]
fn ensure_writes_safe_mode_once() {
    let tmp = tempfile::tempdir().unwrap();
    let p = ProfileDir::new(tmp.path());
    p.ensure().unwrap();
    let cfg = p.agent_dir().join("config.yml");
    let text = std::fs::read_to_string(&cfg).unwrap();
    assert!(text.contains("tools:"));
    assert!(text.contains(&format!("approvalMode: {SAFE_APPROVAL_MODE}")));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&cfg).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    std::fs::write(&cfg, "edited: true\n").unwrap();
    p.ensure().unwrap();
    assert_eq!(std::fs::read_to_string(&cfg).unwrap(), "edited: true\n");
}

#[test]
fn child_env_drops_teams_vars() {
    let p = ProfileDir::new("/x/root");
    let input = [
        "TEAMS_PAGE_FETCH",
        "TEAMS_MCP_TOKEN",
        "HOME",
        "PATH",
        "PI_CODING_AGENT_DIR",
    ]
    .into_iter()
    .map(|k| (OsString::from(k), OsString::from("v")));
    let out = p.child_env(input);
    assert!(
        out.iter()
            .all(|(k, _)| !k.to_string_lossy().starts_with("TEAMS_"))
    );
    assert!(out.iter().any(|(k, _)| k == "HOME"));
    assert!(out.iter().any(|(k, _)| k == "PATH"));
    let dirs: Vec<_> = out
        .iter()
        .filter(|(k, _)| k == "PI_CODING_AGENT_DIR")
        .collect();
    assert_eq!(dirs.len(), 1);
    assert_eq!(dirs[0].1, OsString::from("/x/root/agent"));
}

#[test]
fn omp_reads_the_written_config() {
    let Some(bin) = std::env::var_os("OMP_BIN") else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let p = ProfileDir::new(tmp.path());
    p.ensure().unwrap();
    let out = std::process::Command::new(bin)
        .args(["config", "get", "tools.approvalMode"])
        .env("PI_CODING_AGENT_DIR", p.agent_dir())
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains(SAFE_APPROVAL_MODE));
}
