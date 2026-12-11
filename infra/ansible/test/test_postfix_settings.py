"""The postfix_settings filter, which layers settings on edge/postfix/main.cf.

Run with infra/ansible/test/run, which puts Ansible and pytest on the path.
"""

import importlib.util
from pathlib import Path

import pytest
from ansible.errors import AnsibleFilterError

PLUGIN = Path(__file__).resolve().parent.parent / "plugins" / "filter" / "postfix_settings.py"
_spec = importlib.util.spec_from_file_location("postfix_settings", PLUGIN)
_module = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(_module)
postfix_settings = _module.FilterModule().filters()["postfix_settings"]


def test_replaces_a_setting_where_it_is():
    base = "# A comment\nmyhostname = localhost\nbiff = no\n"

    assert postfix_settings(base, {"myhostname": "mx1.example.net"}) == (
        "# A comment\nmyhostname = mx1.example.net\nbiff = no\n"
    )


def test_replaces_a_setting_s_continuation_lines_too():
    base = "smtpd_milters =\n    inet:127.0.0.1:11332,\n    inet:127.0.0.1:11333\n\n# Next\nbiff = no\n"

    assert postfix_settings(base, {"smtpd_milters": "inet:rspamd:11332"}) == (
        "smtpd_milters = inet:rspamd:11332\n\n# Next\nbiff = no\n"
    )


def test_adds_a_new_setting_at_the_end_in_the_order_given():
    base = "biff = no\n"

    assert postfix_settings(
        base, {"smtpd_tls_security_level": "may", "myhostname": "mx1.example.net"}
    ) == ("biff = no\nsmtpd_tls_security_level = may\nmyhostname = mx1.example.net\n")


def test_refuses_a_value_with_a_line_break():
    with pytest.raises(AnsibleFilterError, match="myhostname"):
        postfix_settings("biff = no\n", {"myhostname": "mx1.example.net\nrelayhost = evil"})
