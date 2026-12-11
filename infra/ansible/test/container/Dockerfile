# A stand-in for a blank Hetzner Debian 13 server: systemd as PID 1, sshd,
# Python and curl, which test/run checks the website through, and ss. test/run builds and starts it.
FROM debian:trixie
# As on Hetzner's image, apt installs no recommended packages, so a role must
# name every package it needs.
RUN echo 'APT::Install-Recommends "false";' >/etc/apt/apt.conf.d/99posthouse-no-recommends
RUN apt-get update \
  && apt-get install --yes --no-install-recommends systemd systemd-sysv python3 openssh-server curl iproute2 \
  && rm -rf /var/lib/apt/lists/*
STOPSIGNAL SIGRTMIN+3
CMD ["/lib/systemd/systemd"]
