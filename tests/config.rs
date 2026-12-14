//! Configuration files written for earlier releases keep working, with the settings added since
//! left off. Every `tests/fixtures/*.toml` is checked, so a deployment's own file can be added.

use std::{fs, path::Path};

use turn_server::config::{Config, Interface, LogLevel};

fn load(text: &str) -> Config {
    let config = toml::from_str::<Config>(text).expect("the file parses");
    config.validate().expect("the file is valid");
    config
}

fn fixture(name: &str) -> Config {
    load(&fs::read_to_string(Path::new("tests/fixtures").join(name)).unwrap())
}

#[test]
fn every_fixture_and_the_shipped_example_load() {
    let mut loaded = vec![load(include_str!("../turn-server.toml"))];

    for entry in fs::read_dir("tests/fixtures").unwrap() {
        let path = entry.unwrap().path();

        if path.extension().is_some_and(|it| it == "toml") {
            loaded.push(load(&fs::read_to_string(&path).unwrap()));
        }
    }

    assert!(loaded.len() >= 4, "fixtures are missing");
}

#[test]
fn a_4_1_6_config_keeps_its_values() {
    let config = fixture("config-4.1.6.toml");

    assert_eq!(config.server.realm, "turn.example.org");
    assert_eq!(config.server.max_threads, 8);
    assert_eq!(config.server.port_range.to_string(), "49152..65535");

    assert_eq!(config.server.interfaces.len(), 3);
    assert!(
        matches!(
            &config.server.interfaces[0],
            Interface::Udp {
                idle_timeout: 30,
                mtu: 1400,
                ..
            }
        ),
        "{:?}",
        config.server.interfaces[0]
    );
    assert!(matches!(
        &config.server.interfaces[1],
        Interface::Tcp {
            idle_timeout: 60,
            ssl: None,
            ..
        }
    ));
    assert!(matches!(
        &config.server.interfaces[2],
        Interface::Tcp { ssl: Some(ssl), .. } if ssl.private_key == "/etc/turn-server/tls.key"
    ));

    let hooks = config.hooks.expect("hooks");
    assert_eq!(hooks.endpoint, "https://hooks.example.org:8443");
    assert_eq!((hooks.max_channel_size, hooks.timeout), (2048, 10));
    assert!(hooks.ssl.is_some());

    let api = config.api.expect("api");
    assert_eq!(
        (api.listen.to_string(), api.timeout),
        ("127.0.0.1:3000".to_string(), 15)
    );
    assert!(api.ssl.is_some());

    let prometheus = config.prometheus.expect("prometheus");
    assert_eq!(prometheus.listen.to_string(), "127.0.0.1:9184");
    assert!(prometheus.ssl.is_some());

    assert!(matches!(config.log.level, LogLevel::Debug));
    assert!(!config.log.stdout);
    assert_eq!(
        config.log.file_directory.as_deref(),
        Some("/var/log/turn-server")
    );

    assert_eq!(config.auth.static_auth_secret.as_deref(), Some("change-me"));
    assert!(config.auth.enable_hooks_auth);
    assert_eq!(
        config
            .auth
            .static_credentials
            .get("user1")
            .map(String::as_str),
        Some("test")
    );
}

// The example as shipped with a certificate added. Its `idle-timeout = 20` is the default, so
// reading that spelling now changes nothing for such a deployment.
#[test]
fn the_shipped_example_with_a_certificate_keeps_the_default_idle_timeout() {
    let config = fixture("config-4.1.6-tls.toml");

    for interface in &config.server.interfaces {
        let (Interface::Udp { idle_timeout, .. } | Interface::Tcp { idle_timeout, .. }) = interface;
        assert_eq!(*idle_timeout, 20);
    }

    assert!(matches!(
        config.server.interfaces.last(),
        Some(Interface::Tcp { ssl: Some(ssl), .. })
            if ssl.certificate_chain == "/etc/turn-rs/tls/certificate.crt"
    ));
}

// What a client could rely on before must not change when the server is upgraded without touching
// its file: every limit stays off, and the lifetime cap stays at the longest RFC 8656 allows.
#[test]
fn settings_added_since_are_off_without_a_line_in_the_file() {
    for name in ["config-4.1.6.toml", "config-4.1.6-example.toml"] {
        let config = fixture(name);

        assert_eq!(config.server.max_lifetime, 3600, "{name}");
        assert_eq!(config.server.max_allocations_per_user, 0, "{name}");
        assert_eq!(config.server.max_allocations_per_ip, 0, "{name}");
        assert_eq!(config.server.max_unauthenticated_udp_sources, 0, "{name}");
        assert_eq!(config.server.drain_timeout, 0, "{name}");
        assert_eq!(config.server.relay_queue_size, 32, "{name}");
        assert_eq!(config.log.stats_interval, 0, "{name}");
        assert!(!config.server.strict_allocate_mismatch, "{name}");
        assert!(!config.auth.static_auth_secret_expiry, "{name}");

        if let Some(hooks) = config.hooks {
            assert_eq!(hooks.unknown_user_ttl, 0, "{name}");
            assert_eq!(hooks.max_lookups_per_ip, 0, "{name}");
        }
    }
}

// The key is `idle-timeout` in the documentation; files written with `idle_timeout` keep working.
#[test]
fn idle_timeout_is_read_in_both_spellings() {
    for key in ["idle-timeout", "idle_timeout"] {
        for transport in ["udp", "tcp"] {
            let config = load(&format!(
                "[[server.interfaces]]\ntransport = \"{transport}\"\nlisten = \"0.0.0.0:3478\"\nexternal = \"203.0.113.10:3478\"\n{key} = 77\n"
            ));

            let (Interface::Udp { idle_timeout, .. } | Interface::Tcp { idle_timeout, .. }) =
                &config.server.interfaces[0];
            assert_eq!(*idle_timeout, 77, "{key} on {transport}");
        }
    }
}

#[test]
fn the_stats_interval_is_read_from_the_log_section() {
    assert_eq!(load("[log]\nstats-interval = 30\n").log.stats_interval, 30);
    assert_eq!(load("").log.stats_interval, 0);
}
