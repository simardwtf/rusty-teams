use std::collections::BTreeSet;
use std::path::Path;

use phone_core::Secret;
use phone_sip::{
    AccountError, AccountLine, PrivateProfile, ProfileConfig, VOIPMS_CA_PEM, default_audio_module,
    pick_loopback_port, valid_audio_module,
};

fn cfg() -> ProfileConfig {
    let mut c = ProfileConfig::new(41_234);
    c.module_path = "/usr/lib/baresip/modules".into();
    c.audio_module = "alsa.so".into();
    c
}

#[cfg(unix)]
fn mode(p: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).unwrap().permissions().mode() & 0o777
}

const ALLOWED_KEYS: &[&str] = &[
    "module_path",
    "module",
    "ctrl_tcp_listen",
    "sip_trans_def",
    "sip_cafile",
    "sip_verify_server",
    "audio_player",
    "audio_source",
    "audio_path",
];

#[cfg(unix)]
#[test]
fn modes_are_private() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("profile");
    let p = PrivateProfile::create(&root, &cfg()).unwrap();
    assert_eq!(mode(&root), 0o700);
    assert_eq!(mode(&p.config_path()), 0o600);
    assert_eq!(mode(&p.accounts_path()), 0o600);
    assert_eq!(mode(&root.join("voipms-ca.pem")), 0o600);
    p.write_accounts(&[]).unwrap();
    assert_eq!(mode(&p.accounts_path()), 0o600);
    // A pre-existing loose directory is tightened.
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
    PrivateProfile::create(&root, &cfg()).unwrap();
    assert_eq!(mode(&root), 0o700);
}

#[test]
fn config_has_only_the_listed_keys() {
    let d = tempfile::tempdir().unwrap();
    let mut c = cfg();
    c.audio_player = Some("default".into());
    c.audio_source = Some("default".into());
    let p = PrivateProfile::create(d.path(), &c).unwrap();
    let text = std::fs::read_to_string(p.config_path()).unwrap();
    let mut modules = BTreeSet::new();
    for line in text.lines() {
        let (k, v) = line.split_once(' ').unwrap();
        assert!(ALLOWED_KEYS.contains(&k), "unexpected key {k}");
        if k == "module" {
            modules.insert(v.to_owned());
        }
    }
    let want: BTreeSet<String> = [
        "ctrl_tcp.so",
        "account.so",
        "menu.so",
        "srtp.so",
        "g722.so",
        "g711.so",
        "opus.so",
        "alsa.so",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    assert_eq!(modules, want);
    assert!(text.contains("module_path \"/usr/lib/baresip/modules\"\n"));
    assert!(text.contains("ctrl_tcp_listen 127.0.0.1:41234\n"));
    assert!(text.contains("sip_verify_server yes\n"));
    assert!(text.contains("audio_player \"alsa,default\"\n"));
    assert!(!modules.contains("stdio.so"));
    assert!(!modules.contains("ice.so"));
    assert_eq!(
        text.lines()
            .filter(|l| l.starts_with("sip_verify_server "))
            .collect::<Vec<_>>(),
        ["sip_verify_server yes"]
    );
}

#[test]
fn ca_is_pinned_into_the_profile_by_default_and_overridable() {
    let d = tempfile::tempdir().unwrap();
    let p = PrivateProfile::create(d.path(), &cfg()).unwrap();
    let text = std::fs::read_to_string(p.config_path()).unwrap();
    let ca = d.path().join("voipms-ca.pem");
    assert!(text.contains(&format!("sip_cafile \"{}\"\n", ca.display())));
    assert_eq!(std::fs::read_to_string(&ca).unwrap(), VOIPMS_CA_PEM);
    let cafile = text.lines().find(|l| l.starts_with("sip_cafile ")).unwrap();
    assert!(!cafile.contains("/etc/ssl"));
    assert_eq!(VOIPMS_CA_PEM.matches("BEGIN CERTIFICATE").count(), 3);

    let d2 = tempfile::tempdir().unwrap();
    let mut c = cfg();
    c.ca_file = Some("/tmp/test-ca.pem".into());
    let p2 = PrivateProfile::create(d2.path(), &c).unwrap();
    let text2 = std::fs::read_to_string(p2.config_path()).unwrap();
    assert!(text2.contains("sip_cafile \"/tmp/test-ca.pem\"\n"));
    assert!(!d2.path().join("voipms-ca.pem").exists());
}

#[test]
fn accounts_start_empty_and_ctrl_is_loopback() {
    let d = tempfile::tempdir().unwrap();
    let p = PrivateProfile::create(d.path(), &cfg()).unwrap();
    assert_eq!(std::fs::read_to_string(p.accounts_path()).unwrap(), "");
    let text = std::fs::read_to_string(p.config_path()).unwrap();
    let listen = text
        .lines()
        .find(|l| l.starts_with("ctrl_tcp_listen"))
        .unwrap();
    assert!(listen.starts_with("ctrl_tcp_listen 127.0.0.1:"));
    // Re-creating the profile never discards existing accounts.
    let line = AccountLine::new("owner", "montreal1.voip.ms").unwrap();
    p.write_accounts(&[(&line, None)]).unwrap();
    PrivateProfile::create(d.path(), &cfg()).unwrap();
    assert!(
        !std::fs::read_to_string(p.accounts_path())
            .unwrap()
            .is_empty()
    );
}

#[test]
fn path_with_spaces_and_accents() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("Mon profil é");
    let p = PrivateProfile::create(&root, &cfg()).unwrap();
    assert!(p.config_path().is_file());
    let text = std::fs::read_to_string(p.config_path()).unwrap();
    assert!(text.contains(&format!(
        "sip_cafile \"{}/voipms-ca.pem\"\n",
        root.display()
    )));
}

#[test]
fn newline_or_quote_in_a_value_is_rejected() {
    let d = tempfile::tempdir().unwrap();
    for bad in ["a\nmodule stdio.so", "x\" y"] {
        let mut c = cfg();
        c.audio_player = Some(bad.into());
        assert!(PrivateProfile::create(d.path(), &c).is_err());
    }
}

#[test]
fn account_line_forces_tls_and_srtp() {
    let line = AccountLine::new("owner", "montreal1.voip.ms").unwrap();
    // Inside the URI. baresip 1.1.0 uses this parameter for REGISTER; a parameter after `>` is ignored.
    assert_eq!(
        line.render(None).unwrap(),
        "<sip:owner@montreal1.voip.ms;transport=tls>;mediaenc=srtp-mand"
    );
    let pw = Secret::new("pa;ss>word é".into());
    assert_eq!(
        line.render(Some(&pw)).unwrap(),
        "<sip:owner@montreal1.voip.ms;transport=tls>;mediaenc=srtp-mand;auth_pass=\"pa;ss>word é\""
    );
    let with = line.clone().with_regint(60);
    assert!(
        with.render(None)
            .unwrap()
            .ends_with("mediaenc=srtp-mand;regint=60")
    );
}

#[test]
fn generated_config_sets_sip_trans_def_tls() {
    let d = tempfile::tempdir().unwrap();
    let p = PrivateProfile::create(d.path(), &cfg()).unwrap();
    let text = std::fs::read_to_string(p.config_path()).unwrap();
    assert!(
        text.lines().any(|line| line == "sip_trans_def tls"),
        "{text}"
    );
    let modules: Vec<&str> = text
        .lines()
        .filter_map(|line| line.strip_prefix("module "))
        .collect();
    let srtp = modules.iter().position(|m| *m == "srtp.so");
    let account = modules.iter().position(|m| *m == "account.so");
    assert!(
        srtp.is_some_and(|s| account.is_some_and(|a| s < a)),
        "srtp.so must load before account.so so srtp-mand attaches: {modules:?}"
    );
}

#[test]
fn account_line_rejects_injection() {
    assert!(AccountLine::new("a;b", "h").is_err());
    assert!(AccountLine::new("a", "h>x").is_err());
    assert!(AccountLine::new("a", "h\n").is_err());
    assert!(AccountLine::new("", "h").is_err());
    let line = AccountLine::new("a", "h.example").unwrap();
    for bad in ["a\"b", "a\nb", "a\rb"] {
        assert_eq!(
            line.render(Some(&Secret::new(bad.into()))),
            Err(AccountError::InvalidPassword)
        );
    }
}

#[test]
fn strip_passwords_removes_only_auth_pass() {
    let d = tempfile::tempdir().unwrap();
    let p = PrivateProfile::create(d.path(), &cfg()).unwrap();
    let a = AccountLine::new("owner", "montreal1.voip.ms")
        .unwrap()
        .with_regint(60);
    let b = AccountLine::new("other", "toronto1.voip.ms").unwrap();
    let s1 = Secret::new("hunter2;x".into());
    let s2 = Secret::new("plain".into());
    p.write_accounts(&[(&a, Some(&s1)), (&b, Some(&s2))])
        .unwrap();
    let before = std::fs::read_to_string(p.accounts_path()).unwrap();
    assert!(before.contains("auth_pass"));
    p.strip_passwords().unwrap();
    let after = std::fs::read_to_string(p.accounts_path()).unwrap();
    assert!(!after.contains("auth_pass"));
    assert!(!after.contains("hunter2") && !after.contains("plain"));
    let expect = format!("{}\n{}\n", a.render(None).unwrap(), b.render(None).unwrap());
    assert_eq!(after, expect);
    // Idempotent, and lines without passwords stay identical.
    p.strip_passwords().unwrap();
    assert_eq!(std::fs::read_to_string(p.accounts_path()).unwrap(), expect);
}

#[test]
fn pick_loopback_port_gives_a_bindable_port() {
    let port = pick_loopback_port().unwrap();
    assert_ne!(port, 0);
    std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
}

#[test]
fn audio_module_prefers_pulse_when_present() {
    let d = tempfile::tempdir().unwrap();
    assert_eq!(default_audio_module(d.path()), "alsa.so");
    std::fs::write(d.path().join("pulse.so"), b"").unwrap();
    assert_eq!(default_audio_module(d.path()), "pulse.so");
}

#[test]
fn create_sweeps_leftover_temp_files_only() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(d.path().join(".tmpAbC123"), "auth_pass=\"leak\"").unwrap();
    std::fs::write(d.path().join("keep.txt"), "x").unwrap();
    PrivateProfile::create(d.path(), &cfg()).unwrap();
    assert!(!d.path().join(".tmpAbC123").exists());
    assert!(d.path().join("keep.txt").exists());
}

#[test]
fn silent_ring_points_audio_path_at_the_private_profile() {
    let d = tempfile::tempdir().unwrap();
    let mut c = cfg();
    c.silent_ring = true;
    let p = PrivateProfile::create(d.path(), &c).unwrap();
    let text = std::fs::read_to_string(p.config_path()).unwrap();
    let want = format!("audio_path \"{}\"", d.path().display());
    assert!(text.lines().any(|l| l == want), "{text}");
    c.silent_ring = false;
    let p = PrivateProfile::create(d.path(), &c).unwrap();
    let text = std::fs::read_to_string(p.config_path()).unwrap();
    assert!(!text.contains("audio_path"), "{text}");
}

#[test]
fn audio_module_must_be_a_module_name() {
    for good in ["pulse", "alsa.so", "pipe_wire-2"] {
        assert!(valid_audio_module(good), "{good}");
    }
    for bad in [
        "../../tmp/x",
        "/abs/x.so",
        "alsa x",
        "",
        ".so",
        "x.so.so",
        "a/b",
    ] {
        assert!(!valid_audio_module(bad), "{bad}");
        let d = tempfile::tempdir().unwrap();
        let mut c = cfg();
        c.audio_module = bad.into();
        let e = PrivateProfile::create(d.path(), &c).err().expect(bad);
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput, "{bad}");
        assert!(!d.path().join("config").exists(), "{bad}");
    }
}
