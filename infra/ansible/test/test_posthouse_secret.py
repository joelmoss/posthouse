"""The posthouse_secret lookup, against a stand-in for gcloud.

Run with infra/ansible/test/run, which puts Ansible and pytest on the path.
"""

import os
import stat
from pathlib import Path

import pytest
from ansible.errors import AnsibleError
from ansible.plugins.loader import lookup_loader

PLUGINS = Path(__file__).resolve().parent.parent / "plugins" / "lookup"

# Prints the secret's value, with no newline after it, and records the
# arguments it was given. Exits as gcloud does when the secret is missing.
FAKE_GCLOUD = """#!/bin/sh
printf '%s\\n' "$@" > "$GCLOUD_ARGS"
case "$*" in
  *--secret=missing*) echo "ERROR: NOT_FOUND: Secret [missing] not found" >&2; exit 1 ;;
  *--secret=crlf*) printf 'one\\r\\ntwo\\rthree'; exit 0 ;;
  *--secret=binary*) printf '\\377\\376'; exit 0 ;;
  *--secret=signed-out*) echo "ERROR: There was a problem refreshing your current auth tokens" >&2; exit 1 ;;
esac
printf 'value of the secret\\n  with a second line'
"""


@pytest.fixture
def gcloud(tmp_path, monkeypatch):
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    script = bin_dir / "gcloud"
    script.write_text(FAKE_GCLOUD)
    script.chmod(script.stat().st_mode | stat.S_IEXEC)
    args = tmp_path / "args"
    monkeypatch.setenv("PATH", f"{bin_dir}{os.pathsep}{os.environ['PATH']}")
    monkeypatch.setenv("GCLOUD_ARGS", str(args))
    return args


def lookup(*terms, variables=None, **kwargs):
    lookup_loader.add_directory(str(PLUGINS))
    plugin = lookup_loader.get("posthouse_secret")
    return plugin.run(list(terms), variables=variables or {}, **kwargs)


def test_returns_the_latest_version_exactly(gcloud):
    values = lookup("hcloud-token", variables={"posthouse_secrets_project": "secrets-project"})

    assert values == ["value of the secret\n  with a second line"]
    assert gcloud.read_text().splitlines() == [
        "secrets",
        "versions",
        "access",
        "latest",
        "--secret=hcloud-token",
        "--project=secrets-project",
        "--quiet",
    ]


def test_reads_as_the_account_given_whichever_is_active(gcloud, monkeypatch):
    monkeypatch.setenv("CLOUDSDK_CORE_ACCOUNT", "someone@elsewhere.example")

    lookup(
        "hcloud-token",
        variables={
            "posthouse_secrets_project": "secrets-project",
            "posthouse_secrets_account": "operator@example.com",
        },
    )

    assert "--account=operator@example.com" in gcloud.read_text().splitlines()


def test_says_how_to_sign_in_as_the_account_given(gcloud):
    with pytest.raises(AnsibleError, match="gcloud auth login operator@example.com --no-activate"):
        lookup(
            "signed-out",
            variables={
                "posthouse_secrets_project": "secrets-project",
                "posthouse_secrets_account": "operator@example.com",
            },
        )


def test_keeps_carriage_returns(gcloud):
    values = lookup("crlf", variables={"posthouse_secrets_project": "secrets-project"})

    assert values == ["one\r\ntwo\rthree"]


def test_refuses_a_value_that_is_not_text(gcloud):
    with pytest.raises(AnsibleError, match="isn't UTF-8 text"):
        lookup("binary", variables={"posthouse_secrets_project": "secrets-project"})


def test_reads_a_pinned_version(gcloud):
    lookup("hcloud-token", variables={"posthouse_secrets_project": "secrets-project"}, version="3")

    assert "3" in gcloud.read_text().splitlines()


def test_reads_each_secret_named(gcloud):
    values = lookup("one", "two", variables={"posthouse_secrets_project": "secrets-project"})

    assert len(values) == 2


def test_needs_the_project(gcloud):
    with pytest.raises(AnsibleError, match="posthouse_secrets_project"):
        lookup("hcloud-token")


def test_passes_on_gcloud_s_error_without_the_value(gcloud):
    with pytest.raises(AnsibleError) as error:
        lookup("missing", variables={"posthouse_secrets_project": "secrets-project"})

    assert "NOT_FOUND" in str(error.value)
    assert "gcloud auth login" in str(error.value)


def test_gives_the_default_for_a_secret_that_does_not_exist(gcloud):
    values = lookup(
        "missing", variables={"posthouse_secrets_project": "secrets-project"}, default=""
    )

    assert values == [""]


def test_gives_no_default_when_the_secret_could_not_be_read(gcloud):
    with pytest.raises(AnsibleError, match="refreshing"):
        lookup("signed-out", variables={"posthouse_secrets_project": "secrets-project"}, default="")


def test_says_when_gcloud_is_not_installed(monkeypatch):
    monkeypatch.setenv("PATH", "/nonexistent")

    with pytest.raises(AnsibleError, match="gcloud"):
        lookup("hcloud-token", variables={"posthouse_secrets_project": "secrets-project"})
