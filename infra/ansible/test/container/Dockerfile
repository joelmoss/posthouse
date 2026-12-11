# A stand-in for a blank Hetzner Debian 13 server: systemd as PID 1, sshd,
# Python and curl, which test/run checks the website through. test/run builds and starts it.
FROM debian:trixie
RUN apt-get update \
  && apt-get install --yes --no-install-recommends systemd systemd-sysv python3 openssh-server curl \
  && rm -rf /var/lib/apt/lists/*
STOPSIGNAL SIGRTMIN+3
CMD ["/lib/systemd/systemd"]
