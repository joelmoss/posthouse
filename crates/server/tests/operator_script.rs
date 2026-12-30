//! `bin/operator`, which gives the production server a command over SSH. Whom mail was to must go
//! on standard input, since the server's own logs keep the command line.

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::LazyLock;

/// Stands in for `ssh`: says what it was given on its command line, and then, unless told not to
/// read it, on its standard input.
const SSH: &str = "#!/bin/sh
printf 'asked: %s\\n' \"$*\"
[ \"$1\" = -n ] || sed 's/^/typed: /'
";

/// Where that is.
static FOLDER: LazyLock<PathBuf> = LazyLock::new(|| {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join("operator-script");
    std::fs::create_dir_all(&folder).unwrap();
    let ssh = folder.join("ssh");
    std::fs::write(&ssh, SSH).unwrap();
    std::fs::set_permissions(&ssh, PermissionsExt::from_mode(0o755)).unwrap();
    folder
});

fn operator(args: &[&str], typed: &str) -> Output {
    let folder = FOLDER.display();
    let path = std::env::var("PATH").unwrap();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bin/operator");
    let mut running = Command::new(script)
        .args(args)
        .env("PATH", format!("{folder}:{path}"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // One that never reads it may have ended already.
    let _ = running.stdin.take().unwrap().write_all(typed.as_bytes());
    running.wait_with_output().unwrap()
}

#[test]
fn an_address_to_clear_goes_on_standard_input() {
    let given = operator(
        &["clear-suppressed", "example.com", "ann@example.org", "back"],
        "",
    );
    let piped = operator(
        &["clear-suppressed", "example.com", "-", "back"],
        "ann@example.org\n",
    );

    for ran in [given, piped] {
        assert!(ran.status.success());
        let said = String::from_utf8(ran.stdout).unwrap();
        let (asked, typed) = said.split_once("\ntyped: ").expect(&said);
        assert!(asked.ends_with("'clear-suppressed' 'example.com' '-' 'back'"));
        assert_eq!(typed, "ann@example.org\n");
    }
}

#[test]
fn our_own_domain_needs_a_name_as_well_as_a_reason() {
    let command = ["add-own-domain", "joel@posthouse.email", "joel@example.com"];

    let without = operator(&[&command[..], &["our own mail"]].concat(), "");
    let with = operator(
        &[&command[..], &["Zoë O'Neil", "our own mail"]].concat(),
        "",
    );

    assert_eq!(without.status.code(), Some(2));
    let said = String::from_utf8(without.stderr).unwrap();
    assert!(said.contains("a name for its mail"), "{said}");
    assert!(with.status.success());
    let asked = String::from_utf8(with.stdout).unwrap();
    assert!(
        asked
            .trim_end()
            .ends_with("'Zoë O'\\''Neil' 'our own mail'"),
        "{asked}"
    );
}

#[test]
fn an_address_out_of_its_place_never_reaches_the_server() {
    for args in [
        &["clear-suppressed", "ann@example.org", "example.com", "back"][..],
        &["clear-suppressed", "ann@example.org", "-", "back"],
        &["clear-suppressed", "example.com", "back", "ann@example.org"],
        &["clear-suppressed", "example.com", "ann@example.org"],
        &["list-suppressed", "ann@example.org"],
        &["list-suppressed", "example.com", "ann@example.org"],
        &["resend-delivery", "x:1", "for", "ann@example.org"],
        &["close-delivery", "x:1", "sent", "ann@example.org has it"],
    ] {
        let ran = operator(args, "");
        assert_eq!(ran.status.code(), Some(2), "{args:?}");
        assert_eq!(String::from_utf8(ran.stdout).unwrap(), "", "{args:?}");
    }
}
