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
        "PI_CONFIG_DIR",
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
    let cfg: Vec<_> = out.iter().filter(|(k, _)| k == "PI_CONFIG_DIR").collect();
    assert_eq!(cfg.len(), 1);
    assert_eq!(cfg[0].1, OsString::from(omp::OMP_CONFIG_DIRNAME));
}

/// omp takes another profile, or parts of one, from these (read in omp
/// 19.7.1's and 19.8.2's own code, and measured with `omp config get`):
/// a named profile (`OMP_PROFILE`, `PI_PROFILE`) wins over
/// `PI_CODING_AGENT_DIR`; `PI_CONFIG_FILES` adds config files on top of the
/// profile's; `PI_CODING_AGENT_SESSION_DIR` moves the sessions; the
/// `OMP_AUTH_BROKER_*` settings fetch sign-ins from a broker instead of the
/// profile's `agent.db`. A child must inherit none of them.
#[test]
fn child_env_drops_the_variables_that_move_omp_out_of_the_profile() {
    let p = ProfileDir::new("/x/root");
    let moved = [
        "OMP_PROFILE",
        "PI_PROFILE",
        "pi_profile",
        "PI_CONFIG_FILES",
        "PI_CODING_AGENT_SESSION_DIR",
        "OMP_AUTH_BROKER_URL",
        "OMP_AUTH_BROKER_TOKEN",
        "OMP_AUTH_BROKER_ACCOUNT_POOL_FILE",
    ];
    let kept = [
        "HOME",
        "PATH",
        "OMP_LOG_LEVEL",
        "PI_NO_TITLE",
        "OMP_PROFILER",
    ];
    let out = p.child_env(
        moved
            .iter()
            .chain(&kept)
            .map(|k| (OsString::from(k), OsString::from("elsewhere"))),
    );
    let names: Vec<String> = out
        .iter()
        .map(|(k, _)| k.to_string_lossy().into_owned())
        .collect();
    for name in moved {
        assert!(!names.iter().any(|k| k == name), "{name} was inherited");
    }
    for name in kept {
        assert!(names.iter().any(|k| k == name), "{name} was dropped");
    }
    let dirs: Vec<_> = out
        .iter()
        .filter(|(k, _)| k == "PI_CODING_AGENT_DIR")
        .collect();
    assert_eq!(
        dirs,
        [&("PI_CODING_AGENT_DIR".into(), "/x/root/agent".into())]
    );
}

/// The same against a real omp (throwaway HOME): with a named profile and a
/// config overlay in the parent's environment, the child still reads the
/// app's profile. Measured on omp 19.8.2 without the filter: `write` (the
/// named profile's config) and `yolo` (the overlay).
#[tokio::test]
async fn an_inherited_named_profile_or_overlay_does_not_move_omp() {
    let Some(bin) = std::env::var_os("OMP_BIN") else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let named = home.join(omp::OMP_CONFIG_DIRNAME).join("profiles/x/agent");
    std::fs::create_dir_all(&named).unwrap();
    std::fs::write(named.join("config.yml"), "tools:\n  approvalMode: write\n").unwrap();
    let overlay = tmp.path().join("overlay.yml");
    std::fs::write(&overlay, "tools:\n  approvalMode: yolo\n").unwrap();
    let p = ProfileDir::new(tmp.path().join("profile"));
    p.ensure().unwrap();
    let binary = omp::OmpBinary {
        path: bin.clone().into(),
        version: omp::Version {
            major: 19,
            minor: 7,
            patch: 1,
        },
    };
    for (name, value) in [
        ("OMP_PROFILE", OsString::from("x")),
        ("PI_PROFILE", OsString::from("x")),
        ("PI_CONFIG_FILES", overlay.clone().into()),
    ] {
        let env = p.child_env(
            [
                ("PATH", OsString::from("/usr/bin:/bin")),
                ("HOME", home.clone().into()),
                (name, value),
            ]
            .into_iter()
            .map(|(k, v)| (k.into(), v)),
        );
        let out = std::process::Command::new(&bin)
            .args(["config", "get", "tools.approvalMode"])
            .env_clear()
            .envs(env)
            .current_dir(tmp.path())
            .output()
            .unwrap();
        let mode = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        assert_eq!(mode, SAFE_APPROVAL_MODE, "with {name} inherited");
    }
    omp::stop_daemon(&binary, &p).await.unwrap();
}

/// Runs real omp with a throwaway HOME and the env `child_env` builds, so it
/// can never touch the user's `~/.omp`.
#[tokio::test]
async fn omp_reads_the_written_config() {
    let Some(bin) = std::env::var_os("OMP_BIN") else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let p = ProfileDir::new(tmp.path().join("profile"));
    p.ensure().unwrap();
    let env = p.child_env(
        [
            ("PATH", OsString::from("/usr/bin:/bin")),
            ("HOME", home.into()),
        ]
        .into_iter()
        .map(|(k, v)| (k.into(), v)),
    );
    let out = std::process::Command::new(&bin)
        .args(["config", "get", "tools.approvalMode"])
        .env_clear()
        .envs(env)
        .current_dir(tmp.path())
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains(SAFE_APPROVAL_MODE));
    let binary = omp::OmpBinary {
        path: bin.into(),
        version: omp::Version {
            major: 19,
            minor: 7,
            patch: 1,
        },
    };
    omp::stop_daemon(&binary, &p).await.unwrap();
}

#[cfg(unix)]
#[test]
fn dirs_are_private_and_failed_write_leaves_no_config() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let p = ProfileDir::new(&root);
    p.ensure().unwrap();
    assert_eq!(mode(&root), 0o700);
    assert_eq!(mode(&p.agent_dir()), 0o700);

    // Failed write: unwritable agent dir must not leave config.yml or temp files.
    let root2 = tmp.path().join("root2");
    let p2 = ProfileDir::new(&root2);
    std::fs::create_dir_all(p2.agent_dir()).unwrap();
    std::fs::set_permissions(p2.agent_dir(), std::fs::Permissions::from_mode(0o500)).unwrap();
    let res = p2.ensure();
    let leftovers = std::fs::read_dir(p2.agent_dir()).unwrap().count();
    std::fs::set_permissions(p2.agent_dir(), std::fs::Permissions::from_mode(0o700)).unwrap();
    if res.is_ok() {
        return; // running as a user that ignores permissions (root)
    }
    assert_eq!(leftovers, 0);
    p2.ensure().unwrap();
    assert!(p2.agent_dir().join("config.yml").exists());
}

#[test]
fn child_env_drops_teams_vars_case_insensitively() {
    let p = ProfileDir::new("/x/root");
    let names = [
        "Teams_Mcp_Token",
        "teams_page_fetch",
        "TEAMS_X",
        "TEAM_KEEP",
        "TEAMS",
        "TEAMSX_KEEP",
        "HOME",
    ];
    let out = p.child_env(
        names
            .into_iter()
            .map(|k| (OsString::from(k), OsString::from("v"))),
    );
    let kept: Vec<String> = out
        .iter()
        .map(|(k, _)| k.to_string_lossy().into_owned())
        .collect();
    assert!(
        kept.iter()
            .all(|k| !k.to_ascii_uppercase().starts_with("TEAMS_"))
    );
    for keep in ["TEAM_KEEP", "TEAMS", "TEAMSX_KEEP", "HOME"] {
        assert!(kept.iter().any(|k| k == keep), "{keep} dropped");
    }
}
