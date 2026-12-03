//! The server's settings, read from its environment.

use posthouse_server::state::{DblSource, RdapSource, Settings};
use std::collections::HashMap;

fn settings(vars: &[(&str, &str)]) -> Result<Settings, String> {
    let vars: HashMap<String, String> = vars
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
    Settings::from_vars(|name| vars.get(name).cloned()).map_err(|error| error.to_string())
}

#[test]
fn without_a_dqs_key_the_server_refuses_to_start() {
    for vars in [&[][..], &[("POSTHOUSE_DQS_KEY", " ")][..]] {
        let error = settings(vars).unwrap_err();
        assert!(error.contains("POSTHOUSE_DQS_KEY is not set"), "{error}");
    }
}

#[test]
fn production_checks_spamhaus_and_the_registries() {
    let settings = settings(&[("POSTHOUSE_DQS_KEY", "abc123")]).unwrap();
    assert_eq!(
        settings.dbl,
        DblSource::Spamhaus {
            key: "abc123".into()
        }
    );
    assert_eq!(settings.rdap, RdapSource::Registries);
}

#[test]
fn the_local_stack_uses_its_stand_ins() {
    let local = settings(&[
        ("POSTHOUSE_DBL_SERVER", "127.0.0.1:5354"),
        ("POSTHOUSE_RDAP", "stand-in"),
    ])
    .unwrap();
    assert_eq!(
        local.dbl,
        DblSource::Local("127.0.0.1:5354".parse().unwrap())
    );
    assert_eq!(local.rdap, RdapSource::StandIn);
    assert!(settings(&[("POSTHOUSE_DQS_KEY", "k"), ("POSTHOUSE_RDAP", "fake")]).is_err());
}

#[test]
fn a_dqs_key_and_a_local_blocklist_together_are_refused() {
    let error = settings(&[
        ("POSTHOUSE_DQS_KEY", "abc123"),
        ("POSTHOUSE_DBL_SERVER", "127.0.0.1:5354"),
    ])
    .unwrap_err();
    assert!(error.contains("Both"), "{error}");
}

#[test]
fn the_dqs_key_never_shows_in_debug_output() {
    let settings = settings(&[("POSTHOUSE_DQS_KEY", "abc123")]).unwrap();
    assert!(!format!("{settings:?}").contains("abc123"));
}
