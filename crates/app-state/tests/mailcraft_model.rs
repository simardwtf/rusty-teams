//! What Teams knows about MailCraft: the settings in the store, when the rail shows the
//! launcher and its badge, the tooltip, and how a file can be emailed.

// In a `mailcraft` module so that `cargo test -p app-state mailcraft` selects these tests.
mod mailcraft {
    use std::path::PathBuf;

    use mailcraft_link::Capabilities;
    use state::mailcraft::{
        Availability, EmailLevel, MailCraftModel, MailCraftSettings, RailMode, Reach,
    };
    use store::Store;

    const ALL: Capabilities = Capabilities {
        compose: true,
        attach_path: true,
        pop_out: true,
        unread: true,
    };

    fn installed() -> Availability {
        Availability::Installed {
            version: "0.18.0".to_owned(),
            flatpak: false,
        }
    }

    fn model(availability: Availability, reach: Reach, unread: Option<u32>) -> MailCraftModel {
        MailCraftModel {
            availability,
            reach,
            unread,
        }
    }

    fn too_old() -> Availability {
        Availability::TooOld {
            found: "0.17.4".to_owned(),
        }
    }

    #[test]
    fn settings_default_and_round_trip_through_meta() {
        let store = Store::open_in_memory().unwrap();
        let defaults = MailCraftSettings::load(&store);
        assert_eq!(defaults, MailCraftSettings::default());
        assert_eq!(defaults.path, None);
        assert_eq!(defaults.port, 7991);
        assert!(defaults.launch_with_control);
        assert!(defaults.badge);
        assert_eq!(defaults.rail, RailMode::Auto);

        let chosen = MailCraftSettings {
            path: Some(PathBuf::from("/opt/mailcraft/mailcraft")),
            port: 8123,
            launch_with_control: false,
            badge: false,
            rail: RailMode::Never,
        };
        chosen.save(&store);
        assert_eq!(MailCraftSettings::load(&store), chosen);
        let meta = |key: &str| store.meta(key).unwrap();
        assert_eq!(
            meta("mailcraft.path").as_deref(),
            Some("/opt/mailcraft/mailcraft")
        );
        assert_eq!(meta("mailcraft.port").as_deref(), Some("8123"));
        assert_eq!(meta("mailcraft.launch_with_control").as_deref(), Some("0"));
        assert_eq!(meta("mailcraft.badge").as_deref(), Some("0"));
        assert_eq!(meta("mailcraft.rail").as_deref(), Some("never"));

        // Back to "find automatically".
        MailCraftSettings::default().save(&store);
        assert_eq!(
            MailCraftSettings::load(&store),
            MailCraftSettings::default()
        );
        let always = MailCraftSettings {
            rail: RailMode::Always,
            ..MailCraftSettings::default()
        };
        always.save(&store);
        assert_eq!(MailCraftSettings::load(&store).rail, RailMode::Always);
    }

    #[test]
    fn invalid_port_reads_default() {
        let store = Store::open_in_memory().unwrap();
        for port in ["0", "70000", "-1", "abc", "", " "] {
            store.set_meta("mailcraft.port", port).unwrap();
            assert_eq!(MailCraftSettings::load(&store).port, 7991, "{port:?}");
        }
        store.set_meta("mailcraft.port", " 8000 ").unwrap();
        assert_eq!(MailCraftSettings::load(&store).port, 8000);
    }

    #[test]
    fn invalid_switches_rail_and_path_read_default() {
        let store = Store::open_in_memory().unwrap();
        store
            .set_meta("mailcraft.launch_with_control", "yes")
            .unwrap();
        store.set_meta("mailcraft.badge", "").unwrap();
        store.set_meta("mailcraft.rail", "sometimes").unwrap();
        store.set_meta("mailcraft.path", "   ").unwrap();
        assert_eq!(
            MailCraftSettings::load(&store),
            MailCraftSettings::default()
        );
    }

    #[test]
    fn launcher_auto_shows_only_when_installed() {
        let shown = |availability| {
            model(availability, Reach::NotRunning, None).show_launcher(RailMode::Auto)
        };
        assert!(!shown(Availability::Unknown));
        assert!(!shown(Availability::Missing));
        assert!(!shown(too_old()));
        assert!(shown(installed()));
        assert!(shown(Availability::Installed {
            version: "0.18.0".to_owned(),
            flatpak: true,
        }));
    }

    #[test]
    fn launcher_always_shows_when_missing_and_never_hides() {
        for availability in [Availability::Unknown, Availability::Missing, too_old()] {
            let missing = model(availability, Reach::NotRunning, None);
            assert!(missing.show_launcher(RailMode::Always));
            assert!(!missing.show_launcher(RailMode::Never));
        }
        let connected = model(installed(), Reach::Connected(ALL), Some(2));
        assert!(connected.show_launcher(RailMode::Always));
        assert!(!connected.show_launcher(RailMode::Never));
    }

    #[test]
    fn badge_needs_connected_unread_and_setting() {
        let on = MailCraftSettings::default();
        let off = MailCraftSettings {
            badge: false,
            ..MailCraftSettings::default()
        };
        assert_eq!(
            model(installed(), Reach::Connected(ALL), Some(12)).badge(&on),
            Some(12)
        );
        assert_eq!(
            model(installed(), Reach::Connected(ALL), Some(12)).badge(&off),
            None
        );
        assert_eq!(
            model(installed(), Reach::Connected(ALL), None).badge(&on),
            None
        );
        // No pill for an empty Inbox, as the rail shows none for 0.
        assert_eq!(
            model(installed(), Reach::Connected(ALL), Some(0)).badge(&on),
            None
        );
        for reach in [Reach::NotRunning, Reach::NoControl, Reach::PortTaken] {
            assert_eq!(model(installed(), reach, Some(12)).badge(&on), None);
        }
        assert_eq!(
            model(Availability::Missing, Reach::Connected(ALL), Some(12)).badge(&on),
            None
        );
    }

    #[test]
    fn email_level_follows_availability_and_reach() {
        let level = |availability, reach| model(availability, reach, None).email_level();
        assert_eq!(
            level(Availability::Unknown, Reach::NotRunning),
            EmailLevel::None
        );
        assert_eq!(
            level(Availability::Missing, Reach::NotRunning),
            EmailLevel::Setup
        );
        assert_eq!(level(too_old(), Reach::NotRunning), EmailLevel::Setup);
        assert_eq!(
            level(installed(), Reach::Connected(ALL)),
            EmailLevel::Attach
        );
        for reach in [Reach::NoControl, Reach::NotRunning, Reach::PortTaken] {
            assert_eq!(level(installed(), reach), EmailLevel::Mailto, "{reach:?}");
        }
        let no_path = Capabilities {
            attach_path: false,
            ..ALL
        };
        assert_eq!(
            level(installed(), Reach::Connected(no_path)),
            EmailLevel::Mailto
        );
        let no_compose = Capabilities {
            compose: false,
            ..ALL
        };
        assert_eq!(
            level(installed(), Reach::Connected(no_compose)),
            EmailLevel::Mailto
        );
    }

    /// A Flatpak MailCraft cannot read Teams' staging folder, so it gets files by `mailto:`
    /// and Downloads; its control channel still gives the unread count.
    #[test]
    fn flatpak_connected_mails_without_attaching_and_keeps_the_badge() {
        let flatpak = model(
            Availability::Installed {
                version: "0.18.0".to_owned(),
                flatpak: true,
            },
            Reach::Connected(ALL),
            Some(7),
        );
        assert_eq!(flatpak.email_level(), EmailLevel::Mailto);
        assert_eq!(flatpak.badge(&MailCraftSettings::default()), Some(7));
        assert_eq!(flatpak.tooltip_key(), "mailcraft.tooltip_unread");
    }

    #[test]
    fn tooltip_key_per_state() {
        let key = |availability, reach, unread| model(availability, reach, unread).tooltip_key();
        assert_eq!(
            key(installed(), Reach::Connected(ALL), Some(12)),
            "mailcraft.tooltip_unread"
        );
        assert_eq!(
            key(installed(), Reach::Connected(ALL), None),
            "mailcraft.tooltip_open"
        );
        for reach in [Reach::NotRunning, Reach::NoControl, Reach::PortTaken] {
            assert_eq!(
                key(installed(), reach, None),
                "mailcraft.tooltip_no_count",
                "{reach:?}"
            );
        }
        assert_eq!(
            key(Availability::Missing, Reach::NotRunning, None),
            "mailcraft.tooltip_missing"
        );
        assert_eq!(
            key(too_old(), Reach::NotRunning, None),
            "mailcraft.tooltip_missing"
        );
        assert_eq!(
            key(Availability::Unknown, Reach::NotRunning, None),
            "mailcraft.tooltip_open"
        );
    }

    #[test]
    fn every_tooltip_key_has_english_and_german_text() {
        let _guard = app_base::ui_locale::locale_test_lock();
        let states = [
            model(installed(), Reach::Connected(ALL), Some(1)),
            model(installed(), Reach::Connected(ALL), None),
            model(installed(), Reach::NotRunning, None),
            model(Availability::Missing, Reach::NotRunning, None),
        ];
        for locale in ["en", "de"] {
            app_base::ui_locale::apply_locale(locale);
            for state in &states {
                let key = state.tooltip_key();
                assert_ne!(app_base::ui_locale::tr(key), key, "{locale}");
            }
        }
    }

    #[test]
    fn detection_results_map_to_availability() {
        use mailcraft_link::{DetectError, Install, Launch, Version};
        let native = Install {
            launch: Launch::Native(PathBuf::from("/usr/bin/mailcraft")),
            cli: None,
            version: Version(0, 18, 2),
        };
        assert_eq!(
            Availability::from_detection(&Ok(native.clone())),
            Availability::Installed {
                version: "0.18.2".to_owned(),
                flatpak: false,
            }
        );
        let flatpak = Install {
            launch: Launch::Flatpak {
                app_id: mailcraft_link::FLATPAK_APP_ID.to_owned(),
            },
            ..native
        };
        assert_eq!(
            Availability::from_detection(&Ok(flatpak)),
            Availability::Installed {
                version: "0.18.2".to_owned(),
                flatpak: true,
            }
        );
        assert_eq!(
            Availability::from_detection(&Err(DetectError::TooOld {
                found: Version(0, 17, 4),
                need: mailcraft_link::MIN_MAILCRAFT_VERSION,
            })),
            too_old()
        );
        for error in [
            DetectError::NotFound,
            DetectError::NotExecutable(PathBuf::from("/opt/mailcraft")),
            DetectError::VersionUnreadable("garbage".to_owned()),
        ] {
            assert_eq!(
                Availability::from_detection(&Err(error)),
                Availability::Missing
            );
        }
    }
}
