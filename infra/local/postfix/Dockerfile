# Local only. Production installs Debian's postfix package with Ansible.
FROM debian:trixie-slim
# python3-dkim is for the stand-in, which checks signatures with it. It brings the
# Python that bin/dev smoke sends mail with from the inbound instance.
RUN apt-get update \
 && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends postfix ca-certificates python3-dkim \
 && rm -rf /var/lib/apt/lists/*
COPY entrypoint.sh /usr/local/bin/entrypoint.sh
EXPOSE 25
ENTRYPOINT ["/usr/local/bin/entrypoint.sh"]
