//! The server's settings, read from its environment.

use posthouse_server::state::{AppState, DblSource, DkimPublishing, RdapSource, Settings};
use std::collections::HashMap;

/// A master key: version 3, and 32 bytes.
const MASTER_KEY: &str = "3:c2VjcmV0LW1hc3Rlci1rZXktZm9yLXRlc3RzLTAwMDA=";

/// The settings from exactly these variables.
fn exactly(vars: &[(&str, &str)]) -> Result<Settings, String> {
    let vars: HashMap<String, String> = vars
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
    Settings::from_vars(|name| vars.get(name).cloned()).map_err(|error| error.to_string())
}

/// Production's object storage settings.
const S3: [(&str, &str); 5] = [
    (
        "POSTHOUSE_S3_ENDPOINT",
        "https://fsn1.your-objectstorage.com",
    ),
    ("POSTHOUSE_S3_REGION", "fsn1"),
    ("POSTHOUSE_S3_BUCKET", "posthouse-mail"),
    ("POSTHOUSE_S3_ACCESS_KEY", "s3-access-123"),
    ("POSTHOUSE_S3_SECRET_KEY", "s3-secret-456"),
];

const DAILY_LIMITS: [(&str, &str); 2] = [
    ("POSTHOUSE_INITIAL_DAILY_LIMIT", "20"),
    ("POSTHOUSE_DAILY_LIMIT", " 300 "),
];

/// The settings from these variables, and production's DKIM, object storage
/// and daily limits unless they name their own.
fn settings(vars: &[(&str, &str)]) -> Result<Settings, String> {
    let dkim = [
        ("POSTHOUSE_MASTER_KEY", MASTER_KEY),
        ("POSTHOUSE_CLOUDFLARE_TOKEN", "cf-token-123"),
        ("POSTHOUSE_CLOUDFLARE_ZONE_ID", "zone123"),
    ];
    let names_dkim = vars.iter().any(|(name, _)| {
        name.starts_with("POSTHOUSE_CLOUDFLARE") || *name == "POSTHOUSE_DKIM_PUBLISH"
    });
    let mut all: Vec<(&str, &str)> = dkim
        .into_iter()
        .filter(|(name, _)| !names_dkim || *name == "POSTHOUSE_MASTER_KEY")
        .collect();
    if !vars
        .iter()
        .any(|(name, _)| name.starts_with("POSTHOUSE_S3_"))
    {
        all.extend_from_slice(&S3);
    }
    if !vars.iter().any(|(name, _)| name.ends_with("DAILY_LIMIT")) {
        all.extend_from_slice(&DAILY_LIMITS);
    }
    all.extend_from_slice(vars);
    exactly(&all)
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

#[test]
fn production_publishes_dkim_keys_through_cloudflare() {
    let settings = settings(&[("POSTHOUSE_DQS_KEY", "abc123")]).unwrap();
    assert_eq!(
        settings.dkim,
        DkimPublishing::Cloudflare {
            token: "cf-token-123".into(),
            zone_id: "zone123".into()
        }
    );
    assert_eq!(settings.master_key.version(), 3);
}

#[test]
fn production_stores_mail_in_its_object_storage_and_never_shows_the_secret() {
    let settings = settings(&[("POSTHOUSE_DQS_KEY", "abc123")]).unwrap();
    assert_eq!(settings.s3.endpoint, "https://fsn1.your-objectstorage.com");
    assert_eq!(settings.s3.region, "fsn1");
    assert_eq!(settings.s3.bucket, "posthouse-mail");
    assert_eq!(settings.s3.access_key, "s3-access-123");
    assert_eq!(settings.s3.secret_key, "s3-secret-456");
    assert!(!format!("{settings:?}").contains("s3-secret-456"));
}

#[test]
fn without_all_of_its_object_storage_settings_the_server_refuses_to_start() {
    for (missing, _) in S3 {
        let mut vars: Vec<(&str, &str)> = S3
            .into_iter()
            .filter(|(name, _)| *name != missing)
            .collect();
        vars.push(("POSTHOUSE_DQS_KEY", "abc123"));
        let error = settings(&vars).unwrap_err();
        assert!(error.contains(missing), "{error}");
    }
    let mut vars = S3.to_vec();
    vars[0] = ("POSTHOUSE_S3_ENDPOINT", "fsn1");
    vars.push(("POSTHOUSE_DQS_KEY", "abc123"));
    let error = settings(&vars).unwrap_err();
    assert!(error.contains("POSTHOUSE_S3_ENDPOINT"), "{error}");
}

#[test]
fn without_both_daily_limits_the_server_refuses_to_start() {
    let with = |limits: &[(&'static str, &'static str)]| {
        let mut vars = vec![("POSTHOUSE_DQS_KEY", "abc123")];
        vars.extend_from_slice(limits);
        settings(&vars)
    };
    let limits = with(&DAILY_LIMITS).unwrap().daily_limits;
    assert_eq!((limits.new.get(), limits.normal.get()), (20, 300));

    let (new, normal) = ("POSTHOUSE_INITIAL_DAILY_LIMIT", "POSTHOUSE_DAILY_LIMIT");
    for (limits, wrong) in [
        (&[(new, "20")][..], "POSTHOUSE_DAILY_LIMIT is not set"),
        (
            &[(normal, "300")],
            "POSTHOUSE_INITIAL_DAILY_LIMIT is not set",
        ),
        (
            &[(new, " "), (normal, "300")],
            "INITIAL_DAILY_LIMIT is not set",
        ),
        (&[(new, "20"), (normal, "0")], "1 or more"),
        (&[(new, "-1"), (normal, "300")], "1 or more"),
        (&[(new, "some"), (normal, "300")], "1 or more"),
        (&[(new, "301"), (normal, "300")], "more than"),
    ] {
        let error = with(limits).unwrap_err();
        assert!(error.contains(wrong), "{limits:?}: {error}");
    }
}

/// The operator's commands read the same settings, and keep no uploads.
#[tokio::test]
async fn only_serving_needs_a_folder_for_uploads_with_a_full_path() {
    let uploads = "POSTHOUSE_UPLOADS_FOLDER";
    for folder in [None, Some(""), Some("uploads")] {
        let mut vars = vec![("POSTHOUSE_DQS_KEY", "abc123")];
        vars.extend(folder.map(|folder| (uploads, folder)));
        let settings = settings(&vars).unwrap();
        let db = sqlx::PgPool::connect_lazy("postgres://nowhere").unwrap();
        let error = AppState::new(db, settings).err().unwrap().to_string();
        assert!(error.contains(uploads), "{error}");
    }
}

#[test]
fn without_a_master_key_the_server_refuses_to_start() {
    let error = exactly(&[
        ("POSTHOUSE_DQS_KEY", "abc123"),
        ("POSTHOUSE_DKIM_PUBLISH", "log"),
    ])
    .unwrap_err();
    assert!(error.contains("POSTHOUSE_MASTER_KEY is not set"), "{error}");
    for wrong in [
        "c2VjcmV0",
        "0:c2VjcmV0LW1hc3Rlci1rZXktZm9yLXRlc3RzLTAwMDA=",
        "1:c2hvcnQ=",
    ] {
        let error =
            settings(&[("POSTHOUSE_DQS_KEY", "k"), ("POSTHOUSE_MASTER_KEY", wrong)]).unwrap_err();
        assert!(error.contains("POSTHOUSE_MASTER_KEY"), "{error}");
    }
}

#[test]
fn dkim_keys_need_cloudflare_or_the_log_but_not_both() {
    let error = settings(&[
        ("POSTHOUSE_DQS_KEY", "k"),
        ("POSTHOUSE_CLOUDFLARE_TOKEN", "cf-token-123"),
    ])
    .unwrap_err();
    assert!(error.contains("POSTHOUSE_CLOUDFLARE_ZONE_ID"), "{error}");
    let local = settings(&[
        ("POSTHOUSE_DQS_KEY", "k"),
        ("POSTHOUSE_DKIM_PUBLISH", "log"),
    ])
    .unwrap();
    assert_eq!(local.dkim, DkimPublishing::Log);
    let error = settings(&[
        ("POSTHOUSE_DQS_KEY", "k"),
        ("POSTHOUSE_DKIM_PUBLISH", "log"),
        ("POSTHOUSE_CLOUDFLARE_TOKEN", "cf-token-123"),
    ])
    .unwrap_err();
    assert!(error.contains("Both"), "{error}");
}

#[test]
fn the_master_key_and_cloudflare_token_never_show_in_debug_output() {
    let shown = format!(
        "{:?}",
        settings(&[("POSTHOUSE_DQS_KEY", "abc123")]).unwrap()
    );
    assert!(!shown.contains("cf-token-123"), "{shown}");
    assert!(!shown.contains("c2VjcmV0"), "{shown}");
    assert!(shown.contains("version: 3"), "{shown}");
}

#[test]
fn a_blank_dkim_publish_setting_counts_as_unset() {
    let settings = settings(&[
        ("POSTHOUSE_DQS_KEY", "k"),
        ("POSTHOUSE_DKIM_PUBLISH", " "),
        ("POSTHOUSE_CLOUDFLARE_TOKEN", "cf-token-123"),
        ("POSTHOUSE_CLOUDFLARE_ZONE_ID", "zone123"),
    ])
    .unwrap();
    assert!(matches!(settings.dkim, DkimPublishing::Cloudflare { .. }));
    let local = settings_log(" log ");
    assert_eq!(local.dkim, DkimPublishing::Log);
}

fn settings_log(value: &str) -> Settings {
    settings(&[
        ("POSTHOUSE_DQS_KEY", "k"),
        ("POSTHOUSE_DKIM_PUBLISH", value),
    ])
    .unwrap()
}
