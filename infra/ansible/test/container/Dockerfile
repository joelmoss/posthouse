# A stand-in for a blank Hetzner Debian 13 server: systemd as PID 1, sshd and
# Python. test/run builds and starts it.
FROM debian:trixie
RUN apt-get update \
  && apt-get install --yes --no-install-recommends systemd systemd-sysv python3 openssh-server \
  && rm -rf /var/lib/apt/lists/*
STOPSIGNAL SIGRTMIN+3
CMD ["/lib/systemd/systemd"]
