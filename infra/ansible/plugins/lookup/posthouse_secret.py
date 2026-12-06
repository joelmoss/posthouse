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
  - Reads each named secret with C(gcloud secrets versions access), signed in
    as whoever ran C(gcloud auth login) on this machine. Nothing is cached and
    no cloud credential reaches the server; Secret Manager's audit log records
    every read.
  - Returns each value exactly as stored. Store secrets without a trailing
    newline (C(printf %s ... | gcloud secrets create NAME --data-file=-)).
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
  version:
    description: Which version to read.
    type: str
    default: latest
"""

EXAMPLES = r"""
- name: Use the Hetzner API token
  hetzner.hcloud.firewall:
    api_token: "{{ lookup('posthouse_secret', 'hcloud-token') }}"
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
        version = self.get_option("version")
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

        return [self._read(gcloud, project, name, version) for name in terms]

    @staticmethod
    def _read(gcloud, project, name, version):
        result = subprocess.run(
            [
                gcloud,
                "secrets",
                "versions",
                "access",
                version,
                f"--secret={name}",
                f"--project={project}",
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        if result.returncode != 0:
            raise AnsibleLookupError(
                f"Couldn't read the secret {name} from Google Secret Manager in "
                f"{project}: {result.stderr.strip()} (if the sign-in has run out, "
                "run gcloud auth login)"
            )
        return result.stdout
