# Local only. Production installs Debian's postfix package with Ansible.
FROM debian:trixie-slim
RUN apt-get update \
 && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends postfix ca-certificates \
 && rm -rf /var/lib/apt/lists/* \
 && groupadd -g 5000 vmail && useradd -u 5000 -g 5000 -d /var/mail/vhosts -s /usr/sbin/nologin vmail \
 && mkdir -p /var/mail/vhosts && chown vmail:vmail /var/mail/vhosts
COPY entrypoint.sh /usr/local/bin/entrypoint.sh
EXPOSE 25
ENTRYPOINT ["/usr/local/bin/entrypoint.sh"]
