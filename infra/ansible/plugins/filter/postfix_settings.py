"""Layers settings on Postfix's main.cf, as postconf -e does.

The edge role uses it to put production's settings on top of the shared base,
edge/postfix/main.cf, as bin/dev's Postfix does with postconf -e
(edge/README.md).
"""

import re

from ansible.errors import AnsibleFilterError

SETTING = re.compile(r"^([A-Za-z0-9_]+)\s*=")


def postfix_settings(text, settings):
    """Returns main.cf's text with each of settings set, as postconf -e would:
    a setting already there is replaced where it is, with any continuation
    lines, and the others are added at the end, in the order given."""
    for name, value in settings.items():
        if "\n" in str(value) or "\r" in str(value):
            raise AnsibleFilterError(f"The Postfix setting {name} has a line break in its value.")
    lines = []
    seen = set()
    replacing = False
    for line in text.splitlines():
        # A line that starts with white space continues the setting before
        # it, so it goes with a setting that is replaced.
        if replacing and line[:1].isspace() and line.strip():
            continue
        replacing = False
        match = SETTING.match(line)
        if match and match.group(1) in settings:
            lines.append(f"{match.group(1)} = {settings[match.group(1)]}")
            seen.add(match.group(1))
            replacing = True
        else:
            lines.append(line)
    lines.extend(f"{name} = {value}" for name, value in settings.items() if name not in seen)
    return "\n".join(lines) + "\n"


class FilterModule:
    def filters(self):
        return {"postfix_settings": postfix_settings}
