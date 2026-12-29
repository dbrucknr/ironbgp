"""Collects what is needed to look into a problem with ironbgpd on this host.

    collect.py OUT [--since WHEN] [--health URL] [--metrics URL]

Writes OUT/ and OUT.tar.gz. It only reads, apart from those two. Python 3.6, with
nothing but its library, because that is what Red Hat 8 has.

Two rules:

- What could not be read is said (in summary.txt, and on standard output). Nothing is left out in silence: "no answer" must not read as "no problem".
- No password leaves the host. The two files that hold them are copied with each one
  replaced. Then every file is searched for each password, and if one is found
  nothing is kept at all.
"""

import argparse
import http.client
import json
import os
import re
import shutil
import subprocess
import sys
import tarfile
import time
import urllib.request

CONFIG = "/etc/ironbgpd/ironbgpd.toml"
SAVED = "/etc/ironbgpd/dynamic_peers.toml"
CLIENT = "/usr/local/bin/ironbgp"
DAEMON = "/usr/local/bin/ironbgpd"
# Enough for a day of logs, and small enough to send.
MOST_BYTES = 64 * 1024 * 1024
LOG_LINES = "200000"
HIDDEN = "(hidden)"
# A shorter one is found in ordinary text by chance.
SEARCHABLE = 6

# `md5_password = VALUE`, in a table or an inline table, the key quoted or not.
SECRET = re.compile(
    r"""(["']?md5_password["']?\s*=\s*)("(?:[^"\\\n]|\\.)*"|'[^'\n]*'|[^\n]*)"""
)


# A key written with an escape, wherever a key can be. It could be that one.
ESCAPED_KEY = re.compile(r"""\"(?:[^"\\\n]|\\.)*\\.(?:[^"\\\n]|\\.)*"\s*=""")


class Refused(Exception):
    """What was collected must not leave the host."""


def unquoted(value):
    """The TOML string `value` stands for."""
    if value.startswith("'"):
        return value[1:-1]

    def char(match):
        code = match.group(1)
        if code[0] in "uU":
            return chr(int(code[1:], 16))
        return {"b": "\b", "t": "\t", "n": "\n", "f": "\f", "r": "\r"}.get(code, code)

    return re.sub(r"\\(u[0-9A-Fa-f]{4}|U[0-9A-Fa-f]{8}|.)", char, value[1:-1])


def hide(text):
    """`text` without its passwords, and the passwords."""
    # A string over several lines, or a key written with escapes, is more than the
    # expression above knows.
    if re.search(r"md5_password[\"']?\s*=\s*(\"\"\"|''')", text) or ESCAPED_KEY.search(text):
        raise ValueError("written in a way this script cannot hide passwords in")
    found = set()

    def replace(match):
        value = match.group(2)
        if len(value) > 1 and value[0] in "\"'" and value[-1] == value[0]:
            found.add(unquoted(value))
            found.add(value[1:-1])
        return match.group(1) + '"' + HIDDEN + '"'

    return SECRET.sub(replace, text), found


class Collection:
    def __init__(self, out):
        self.out = out
        self.items = {}
        self.secrets = set()
        # Why the search for passwords may not know them all.
        self.unsearched = []
        os.mkdir(out, 0o700)

    def write(self, name, data):
        path = os.path.join(self.out, name)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        cut = len(data) > MOST_BYTES
        with open(path, "wb") as f:
            # The end: the newest of a log.
            f.write(data[-MOST_BYTES:])
        self.items[name] = {"cut": True} if cut else {}

    def missing(self, name, why):
        self.items[name] = {"missing": why}

    def run(self, name, *argv, **options):
        """Keeps what a command says. `ok`: the exit statuses that are an answer."""
        ok = options.get("ok", (0,))
        try:
            done = subprocess.run(
                argv,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                timeout=options.get("timeout", 30),
            )
        except subprocess.TimeoutExpired:
            return self.missing(name, "no answer from {} in time".format(argv[0]))
        except OSError as e:
            return self.missing(name, str(e))
        if done.returncode not in ok:
            last = done.stdout.decode("utf-8", "replace").strip().splitlines()[-1:]
            return self.missing(
                name, "{} ended with {}: {}".format(argv[0], done.returncode, "".join(last))
            )
        self.write(name, done.stdout)
        return done.stdout.decode("utf-8", "replace")

    def read(self, name, path):
        try:
            with open(path, "rb") as f:
                self.write(name, f.read())
        except OSError as e:
            self.missing(name, str(e))

    def settings(self, name, path, optional=False):
        try:
            with open(path, encoding="utf-8") as f:
                text, found = hide(f.read())
        except FileNotFoundError as e:
            if optional:
                self.items[name] = {"none": True}
            else:
                self.missing(name, str(e))
            return
        except (OSError, ValueError) as e:
            self.missing(name, "{}: {}".format(path, e))
            self.unsearched.append("the passwords in {}".format(path))
            return
        self.secrets |= found
        self.write(name, text.encode("utf-8"))

    def fetch(self, name, url):
        """Keeps an HTTP answer, an error's too: /readyz says why with a 503."""
        # No proxy: these are this host's own addresses.
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        try:
            try:
                answer = opener.open(url, timeout=20)
            except urllib.error.HTTPError as e:
                answer = e
            head = "HTTP {}\n".format(answer.getcode()) if "metrics" not in name else ""
            self.write(name, head.encode() + answer.read())
        # The second: it closed before the end, or did not speak HTTP.
        except (OSError, http.client.HTTPException) as e:
            self.missing(name, "{}: {}".format(url, e))

    def summary(self):
        """What the play says: how much there is, and what is not."""
        short = len([s for s in self.secrets if len(s) < SEARCHABLE])
        if short:
            self.unsearched.append("{} password(s) too short to search for".format(short))
        missing = [(n, i["missing"]) for n, i in sorted(self.items.items()) if "missing" in i]
        lines = ["{} items, {} missing".format(len(self.items), len(missing))]
        lines += ["missing: {}: {}".format(*m) for m in missing]
        lines += ["not searched for in the files: {}".format(u) for u in self.unsearched]
        return "\n".join(lines) + "\n"

    def search(self):
        """Refuses if a password is in any file."""
        secrets = [s.encode("utf-8") for s in self.secrets if len(s) >= SEARCHABLE]
        for directory, _, files in os.walk(self.out):
            for file in files:
                path = os.path.join(directory, file)
                with open(path, "rb") as f:
                    data = f.read()
                if any(s in data for s in secrets):
                    raise Refused(
                        "a peer's password is in {}".format(os.path.relpath(path, self.out))
                    )


def collect(c, args):
    # First, so that the two are as far apart as the rest takes.
    if args.metrics:
        c.fetch("metrics-1.txt", args.metrics + "/metrics")
    first = time.time()

    c.settings("config/ironbgpd.toml", CONFIG)
    c.settings("config/dynamic_peers.toml", SAVED, optional=True)
    c.run("config/check.txt", DAEMON, "check", CONFIG, ok=(0, 1))
    c.run("config/files.txt", "ls", "-lan", "--time-style=full-iso", "/etc/ironbgpd", "/var/lib/ironbgpd")
    c.run("service/unit.txt", "systemctl", "cat", "ironbgpd")
    shown = c.run("service/show.txt", "systemctl", "show", "ironbgpd") or ""
    c.run("service/versions.txt", "ls", "-l", DAEMON, CLIENT, "/opt/ironbgp")
    c.run("service/version.txt", DAEMON, "--version")

    if args.health:
        c.fetch("health/livez.txt", args.health + "/livez")
        c.fetch("health/readyz.txt", args.health + "/readyz")
    else:
        c.missing("health/readyz.txt", "the setup has no health_port")
    peers = c.run("peers/list.txt", CLIENT, "peer", "list")
    for address in sorted(set(re.findall(r"^\s*([0-9a-fA-F:.]*[.:][0-9a-fA-F:.]*)\s", peers or "", re.M))):
        c.run("peers/{}.txt".format(address.replace(":", "_")), CLIENT, "peer", "get", address)
    c.run("routes/limits.txt", CLIENT, "route", "limits")

    pid = re.search(r"^MainPID=([1-9]\d*)$", shown, re.M)
    if pid:
        for file in ("status", "limits", "stat", "smaps_rollup"):
            c.read("process/{}.txt".format(file), "/proc/{}/{}".format(pid.group(1), file))
        c.run("process/program.txt", "sha256sum", "/proc/{}/exe".format(pid.group(1)))
        c.run("process/files.txt", "ls", "-l", "/proc/{}/fd".format(pid.group(1)))
    else:
        c.missing("process", "ironbgpd is not running")

    # Not as root: to root the kernel gives each session's TCP MD5 key, and ss prints it.
    c.run("host/sockets.txt", "runuser", "-u", "ironbgpd", "--", "ss", "-tanoimp", "sport = :179 or dport = :179")
    c.run("host/listeners.txt", "ss", "-tlnp")
    c.run("host/addresses.txt", "ip", "address")
    c.run("host/system.txt", "uname", "-a")
    c.read("host/release.txt", "/etc/os-release")
    c.read("host/memory.txt", "/proc/meminfo")
    c.read("host/load.txt", "/proc/loadavg")
    c.run("host/disk.txt", "df", "-h")
    # Times from two machines can only be compared if both clocks are right.
    c.run("host/clock.txt", "timedatectl")

    since = ("--since", args.since)
    plain = ("--no-pager", "-o", "short-iso-precise")
    c.run("log/ironbgpd.txt", "journalctl", "-u", "ironbgpd", *(since + plain + ("-n", LOG_LINES)), timeout=120)
    # Out of memory, a link that went down, a full disk.
    c.run("log/kernel.txt", "journalctl", "-k", *(since + plain + ("-n", "20000")), timeout=60)
    # 1: there are none.
    c.run("log/crashes.txt", "coredumpctl", "--no-pager", "list", "ironbgpd", ok=(0, 1))

    if args.metrics:
        time.sleep(max(0, 10 - (time.time() - first)))
        c.fetch("metrics-2.txt", args.metrics + "/metrics")
    else:
        c.missing("metrics-1.txt", "the setup has no metrics_port")
    return {"metrics_seconds_apart": round(time.time() - first, 1)}


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("out")
    parser.add_argument("--since", default="2 hours ago")
    parser.add_argument("--health", default="")
    parser.add_argument("--metrics", default="")
    args = parser.parse_args()

    os.umask(0o077)
    c = Collection(args.out)
    started = time.time()
    try:
        facts = collect(c, args)
        summary = c.summary()
        # What a failure said can have a password in it too. The summary has it as
        # it was said, which the manifest, being JSON, may not.
        with open(os.path.join(args.out, "summary.txt"), "w", encoding="utf-8") as f:
            f.write(summary)
        facts.update(started=started, ended=time.time(), since=args.since, items=c.items)
        facts["not_searched_for"] = c.unsearched
        with open(os.path.join(args.out, "manifest.json"), "w") as f:
            json.dump(facts, f, indent=1, sort_keys=True)
        c.search()
        with tarfile.open(args.out + ".tar.gz", "w:gz") as tar:
            tar.add(args.out, arcname="ironbgpd")
    except Refused as e:
        shutil.rmtree(args.out)
        sys.exit("nothing was kept: {}".format(e))
    # Without a UTF-8 locale, Python 3.6 cannot print more than ASCII.
    sys.stdout.write(summary.encode("ascii", "backslashreplace").decode())


if __name__ == "__main__":
    main()
