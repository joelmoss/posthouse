"""Reads secrets from Google Secret Manager, on the Mac running Ansible.

See docs/adr/0005-secrets-and-private-config.md.
"""

import shutil
import subprocess

from ansible.errors import AnsibleLookupError
from ansible.plugins.lookup import LookupBase

DOCUMENTATION = r"""
name: posthouse_secret
short_description: Read a secret from Google Secret Manager
description:
  - Reads each named secret with C(gcloud secrets versions access), as the
    account given, or as whichever one gcloud has active. It must have signed in
    on this machine with C(gcloud auth login). Nothing is cached and
    no cloud credential reaches the server; Secret Manager's audit log records
    every read.
  - Returns each value exactly as stored, which must be UTF-8 text. Store
    binary values base64-encoded, and every secret without a trailing newline
    (C(printf %s ... | gcloud secrets create NAME --data-file=-)).
  - Use it on a task with C(no_log) set, or through the secret_file role, so
    the value stays out of Ansible's output.
options:
  _terms:
    description: The names of the secrets.
    required: true
  project:
    description: The Google Cloud project that holds the secrets.
    type: str
    vars:
      - name: posthouse_secrets_project
  account:
    description:
      - The Google account to read them as, whichever one gcloud has active.
    type: str
    vars:
      - name: posthouse_secrets_account
  version:
    description: Which version to read.
    type: str
    default: latest
  default:
    description:
      - What to give instead when Secret Manager says the secret doesn't
        exist, or has no versions, for a secret that is optional. Any other
        failure, such as a sign-in that has run out, still stops the run.
    type: str
"""

EXAMPLES = r"""
- name: Use the Hetzner API token
  hetzner.hcloud.firewall:
    api_token: "{{ lookup('posthouse_secret', 'hcloud-token') }}"
  no_log: true

- name: Read Sentry's DSN, or nothing if it hasn't been stored
  ansible.builtin.set_fact:
    sentry_dsn: "{{ lookup('posthouse_secret', 'sentry-dsn', default='') }}"
  no_log: true
"""

RETURN = r"""
_raw:
  description: The value of each secret.
  type: list
  elements: str
"""


class LookupModule(LookupBase):
    def run(self, terms, variables=None, **kwargs):
        self.set_options(var_options=variables, direct=kwargs)
        project = self.get_option("project")
        account = self.get_option("account")
        version = self.get_option("version")
        default = self.get_option("default")
        if not project:
            raise AnsibleLookupError(
                "posthouse_secret needs posthouse_secrets_project, the Google "
                "Cloud project that holds the secrets (posthouse-ops sets it)."
            )

        gcloud = shutil.which("gcloud")
        if gcloud is None:
            raise AnsibleLookupError(
                "posthouse_secret needs gcloud, the Google Cloud CLI, on this machine."
            )

        return [self._read(gcloud, project, account, name, version, default) for name in terms]

    @staticmethod
    def _read(gcloud, project, account, name, version, default):
        # --quiet and no input: gcloud fails at once, with its reason on
        # stderr, instead of waiting for an answer to a prompt nobody sees.
        command = [
            gcloud,
            "secrets",
            "versions",
            "access",
            version,
            f"--secret={name}",
            f"--project={project}",
            "--quiet",
        ]
        sign_in = "gcloud auth login"
        if account:
            command.append(f"--account={account}")
            # It leaves the account that other work uses active.
            sign_in += f" {account} --no-activate"
        result = subprocess.run(
            command,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            check=False,
        )
        if result.returncode != 0:
            error = result.stderr.decode(errors="replace").strip()
            # gcloud's message for a missing secret, or one with no
            # versions, and only that: anything else stops the run.
            if default is not None and "NOT_FOUND" in error:
                return default
            raise AnsibleLookupError(
                f"Couldn't read the secret {name} from Google Secret Manager in "
                f"{project}: {error} (if "
                f"the sign-in has run out, run {sign_in})"
            )
        # Decoded by hand, not with text=True, which would turn \r\n into \n.
        try:
            return result.stdout.decode("utf-8")
        except UnicodeDecodeError:
            raise AnsibleLookupError(
                f"The secret {name} isn't UTF-8 text. Store binary values "
                "base64-encoded, and decode them where they're used."
            ) from None
