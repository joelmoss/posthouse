# Local only. Production installs Debian's postfix package with Ansible.
FROM debian:trixie-slim
RUN apt-get update \
 && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends postfix ca-certificates \
 && rm -rf /var/lib/apt/lists/*
COPY entrypoint.sh /usr/local/bin/entrypoint.sh
EXPOSE 25
ENTRYPOINT ["/usr/local/bin/entrypoint.sh"]
