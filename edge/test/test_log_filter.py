"""The outbound Postfix's log filter (edge/postfix-outbound/log-filter).

Run with `python3 edge/test/test_log_filter.py`. Needs only Python and Perl.
"""

import os
import signal
import socket
import subprocess
import sys
import tempfile
import time
import unittest

FILTER = os.path.join(os.path.dirname(__file__), "..", "postfix-outbound", "log-filter")
AT = "Dec 22 11:08:16 out postfix/"
MX = "mx.example.org[192.0.2.1]:25"


def filtered(*lines):
    done = subprocess.run(
        ["perl", FILTER], input="\n".join(lines) + "\n", capture_output=True, text=True, check=True
    )
    return done.stdout.splitlines()


class Kept(unittest.TestCase):
    """What finds a message, and says what became of it, is kept."""

    def check(self, line, expected):
        self.assertEqual(filtered(AT + line), [AT + expected])

    def test_outcomes(self):
        fields = "relay=" + MX + ", delay=0.05, delays=0.01/0.02/0.02/0.01, "
        self.check(
            "smtp[324]: 4jtsmw4D7PzBYjv: to=<ann@example.org>, " + fields
            + "dsn=2.0.0, status=sent (250 2.0.0 Ok: queued as 9C871156BE7)",
            "smtp[324]: 4jtsmw4D7PzBYjv: to=<[address]>, " + fields
            + "dsn=2.0.0, status=sent (250 2.0.0 [removed])",
        )
        self.check(
            "smtp[324]: 4jtsmw4D7PzBYjv: to=<ann@example.org>, orig_to=<bob@example.org>, " + fields
            + "dsn=5.1.1, status=bounced (host mx.example.org[192.0.2.1] said: "
            "550-5.1.1 <ann@example.org>: no Ann here (in reply to RCPT TO command))",
            "smtp[324]: 4jtsmw4D7PzBYjv: to=<[address]>, " + fields
            + "dsn=5.1.1, status=bounced (host mx.example.org[192.0.2.1] said: 550-5.1.1; "
            "in reply to RCPT TO command)",
        )
        self.check(
            "smtp[324]: 4jtsmw4D7PzBYjv: to=<ann@example.org>, relay=none, delay=30, "
            "delays=0/0/30/0, dsn=4.4.1, status=deferred (connect to " + MX + ": Connection timed out)",
            "smtp[324]: 4jtsmw4D7PzBYjv: to=<[address]>, relay=none, delay=30, "
            "delays=0/0/30/0, dsn=4.4.1, status=deferred (connect to " + MX + ": Connection timed out)",
        )
        # The server couldn't say whether the Domain is Receiving.
        self.check(
            "error[356]: 4jtsmw4D7PzBYjv: to=<ann@example.org>, relay=none, delay=16, "
            "delays=0.6/15/0/0, dsn=4.3.0, status=deferred (address resolver failure)",
            "error[356]: 4jtsmw4D7PzBYjv: to=<[address]>, relay=none, delay=16, "
            "delays=0.6/15/0/0, dsn=4.3.0, status=deferred (address resolver failure)",
        )

    def test_the_rest_of_a_messages_way(self):
        for line in [
            "smtpd[303]: connect from localhost[127.0.0.1]",
            "smtpd[303]: 4jtsmw4D7PzBYjv: client=localhost[127.0.0.1]",
            "smtpd[303]: lost connection after DATA (55 bytes) from localhost[127.0.0.1]",
            "smtpd[303]: disconnect from localhost[127.0.0.1] ehlo=1 mail=1 rcpt=2/3 commands=4/5",
            "qmgr[269]: 4jtsmw4D7PzBYjv: removed",
            "bounce[7]: 4jtsmw4D7PzBYjv: sender non-delivery notification: 4jtsmw4D7PzBYjw",
            "smtp[324]: Untrusted TLS connection established to " + MX + ": TLSv1.3 with cipher "
            "TLS_AES_256_GCM_SHA384 (256/256 bits) key-exchange x25519",
            "master[1]: daemon started -- version 3.10.13, configuration /etc/postfix",
            "smtp[324]: connect to " + MX + ": Connection refused",
        ]:
            self.check(line, line)
        self.check(
            "qmgr[269]: 4jtsmw4D7PzBYjv: from=<joel@example.com>, size=217, nrcpt=2 (queue active)",
            "qmgr[269]: 4jtsmw4D7PzBYjv: from=<[address]>, size=217, nrcpt=2 (queue active)",
        )
        delivery = "info: header X-Posthouse-Delivery: 5b0c7f0e-3b7a-4c52-9e64-d1a2b3c4d5e6:2"
        self.check(
            "cleanup[9]: 4jtsmw4D7PzBYjv: " + delivery
            + " from localhost[127.0.0.1]; from=<joel@example.com> to=<ann@example.org> proto=ESMTP helo=<x>",
            "cleanup[9]: 4jtsmw4D7PzBYjv: " + delivery,
        )
        self.check(
            "smtpd[303]: NOQUEUE: reject: RCPT from localhost[127.0.0.1]: 550 5.1.1 <ann@example.org>: "
            "Recipient address rejected; from=<joel@example.com> to=<ann@example.org> proto=ESMTP helo=<x>",
            "smtpd[303]: NOQUEUE: reject: RCPT from localhost[127.0.0.1]: 550 5.1.1 [removed]",
        )
        self.check(
            "smtpd[303]: fatal: open lock file /x/secret: Permission denied",
            "smtpd[303]: fatal: Permission denied",
        )


class Removed(unittest.TestCase):
    """Nothing that came from mail, or from another server's words, is kept."""

    def test_no_marker_survives(self):
        said = "host mx.example.org[192.0.2.1] said: "
        outcome = ">, relay=" + MX + ", delay=1, delays=1/0/0/0, dsn=5.0.0, status=bounced ("
        texts = [
            "to=<SECRET@example.org" + outcome + "250 2.0.0 Ok: queued as SECRET)",
            "to=<ann@example.org>, orig_to=<SECRET@example.org" + outcome + "x)",
            "to=<SECRÉT.用户@例子.广告, SECRET" + outcome + said + "550 SECRET (in reply to end of DATA command))",
            'to=<"SECRET> a, relay=none"@example.org' + outcome + said + "550 5.1.1 SECRET)",
            "to=<a@example.org" + outcome + said + "550 see SECRET at https://SECRET.example/ (SECRET))",
            "to=<a@example.org" + outcome + "SECRET)",
            "to=<a@example.org" + outcome + "delivery temporarily suspended: " + said + "451 SECRET)",
            # A reply made to look like the fields before it.
            "to=<a@example.org" + outcome + said + "550 >, relay=none, delay=1, delays=1, "
            "dsn=2.0.0, status=sent (SECRET))",
            "to=<a@example.org" + outcome + "Host or domain name not found. Name service error for "
            "name=SECRET.example type=MX: Host not found)",
            "to=<a@example.org>, relay=SECRET@example.org, delay=1, delays=1, dsn=2.0.0, status=sent",
            "from=<SECRET@example.com>, size=1, nrcpt=1 (queue active)",
            "from=<SECRET@example.com>, status=expired, returned to sender",
            "from=<>, to=<SECRET@example.com>",
            "message-id=<SECRET@example.com>",
            "warning: header Subject: SECRET from x[192.0.2.1]; from=<a@example.com>",
            "info: header SECRET",
            "info: header X-Posthouse-Delivery: SECRET from x[192.0.2.1]; from=<SECRET@x.test>",
            "reject: RCPT from x[192.0.2.1]: 554 5.7.1 <SECRET@example.org>: refused; from=<SECRET@x.test>",
            "warning: SECRET@example.org isn't an address",
            "fatal: SECRET",
            "client=x[192.0.2.1], sasl_method=PLAIN, sasl_username=SECRET",
            "SECRET",
            said + "450 4.2.0 SECRET (in reply to RCPT TO command)",
            "",
        ]
        lines = [AT + "smtp[1]: " + queue + text for text in texts for queue in ("", "4jtsmw4D7PzBYjv: ", "NOQUEUE: ")]
        lines += [
            "SECRET",
            "postfix: fatal: SECRET@example.org",
            AT + "master[1]: warning: SECRET@example.org",
            "4jtsmw4D7PzBYjv: to=<SECRET@example.org>",
            AT + "smtp[1]: to=<" + "SECRET" * 200_000 + ">",
        ]
        out = filtered(*lines)
        self.assertEqual(len(out), len(lines))
        for line, kept in zip(lines, out):
            for secret in ("SECR", "用户", "@"):
                self.assertNotIn(secret, kept, line[:200])

    def test_a_last_line_cut_short_is_removed(self):
        done = subprocess.run(["perl", FILTER], input=b"SECRET", capture_output=True, check=True)
        self.assertEqual(done.stdout, b"[a line was removed]\n")


class Running(unittest.TestCase):
    """It runs Postfix, and the two stop together."""

    def start(self, folder, script, **settings):
        """Runs `script` as Postfix's stand-in, with `postfix stop` in reach."""
        path = os.path.join(folder, "postfix")
        with open(path, "w") as file:
            file.write("#!/bin/sh\n" + script)
        os.chmod(path, 0o755)
        env = {**os.environ, "PATH": folder + ":" + os.environ["PATH"], "FOLDER": folder, **settings}
        return subprocess.Popen(
            ["perl", FILTER, "postfix", "start-fg"],
            env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )

    def rest(self, running):
        """What it writes from here until it ends. `communicate` would miss
        what `readline` had read ahead."""
        out, err = running.stdout.read(), running.stderr.read()
        running.stdout.close()
        running.stderr.close()
        running.wait(timeout=10)
        return out, err

    def test_told_to_stop_it_stops_postfix_and_passes_on_its_last_lines(self):
        script = """
        if [ "$1" = stop ]; then echo SECRET; touch "$FOLDER/stop"; exit; fi
        echo "postfix/postlog: starting the Postfix mail system"
        echo SECRET >&2
        until [ -f "$FOLDER/stop" ]; do sleep 0.05; done
        echo "postfix/master[1]: terminating on signal 15"
        """
        with tempfile.TemporaryDirectory() as folder:
            running = self.start(folder, script)
            first = running.stdout.readline()
            running.send_signal(signal.SIGTERM)
            out, err = self.rest(running)
        self.assertEqual(
            (first + out).splitlines(),
            [
                "postfix/postlog: starting the Postfix mail system",
                "[a line was removed]",
                "postfix/master[1]: terminating on signal 15",
            ],
        )
        self.assertEqual((err, running.returncode), ("", 0))

    def test_told_to_stop_while_postfix_starts_it_asks_until_it_can(self):
        # `postfix stop` fails until Postfix is up, which here it is only once
        # it has been asked to stop.
        script = """
        if [ "$1" = stop ]; then
          touch "$FOLDER/asked"
          [ -f "$FOLDER/up" ] || exit 1
          touch "$FOLDER/stop"; exit
        fi
        echo "postfix/postlog: starting the Postfix mail system"
        until [ -f "$FOLDER/asked" ]; do sleep 0.05; done
        sleep 0.1
        touch "$FOLDER/up"
        until [ -f "$FOLDER/stop" ]; do [ -d "$FOLDER" ] || exit; sleep 0.05; done
        """
        with tempfile.TemporaryDirectory() as folder:
            running = self.start(folder, script)
            running.stdout.readline()
            running.send_signal(signal.SIGTERM)
            running.communicate(timeout=10)
        self.assertEqual(running.returncode, 0)

    def test_it_tells_systemd_once_postfix_is_up(self):
        script = """
        echo "postfix/postlog: starting the Postfix mail system"
        until [ -f "$FOLDER/go" ]; do sleep 0.05; done
        echo "Dec 22 11:08:16 out postfix/master[1]: daemon started -- version 3.10.13"
        """
        with tempfile.TemporaryDirectory() as folder, socket.socket(
            socket.AF_UNIX, socket.SOCK_DGRAM
        ) as systemd:
            systemd.bind(os.path.join(folder, "systemd"))
            running = self.start(folder, script, NOTIFY_SOCKET=os.path.join(folder, "systemd"))
            running.stdout.readline()
            systemd.setblocking(False)
            with self.assertRaises(BlockingIOError):
                systemd.recv(100)
            open(os.path.join(folder, "go"), "w").close()
            systemd.settimeout(10)
            self.assertEqual(systemd.recv(100), b"READY=1")
            self.rest(running)

    def test_it_fails_when_postfix_stops_by_itself(self):
        with tempfile.TemporaryDirectory() as folder:
            running = self.start(folder, "exit 0\n")
            running.communicate(timeout=10)
        self.assertEqual(running.returncode, 1)

    def test_when_the_filter_dies_postfix_has_nowhere_to_log(self):
        script = """
        echo "postfix/postlog: starting"
        while echo SECRET; do sleep 0.05; done
        touch "$FOLDER/ended"
        """
        with tempfile.TemporaryDirectory() as folder:
            running = self.start(folder, "trap '' PIPE\n" + script)
            running.stdout.readline()
            running.kill()
            out, err = self.rest(running)
            ended = os.path.join(folder, "ended")
            for _ in range(100):
                if os.path.exists(ended):
                    break
                time.sleep(0.05)
            self.assertTrue(os.path.exists(ended))
        self.assertNotIn("SECRET", out + err)


if __name__ == "__main__":
    sys.exit(unittest.main())
