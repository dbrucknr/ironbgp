"""Tests of collect.py's two rules: no password leaves the host, and what could not
be read is said. Python 3.11, for its TOML reader: it says what a password is.

    python3 -B deploy/ansible/tests/test_collect.py
"""

import contextlib
import importlib.util
import io
import os
import socket
import sys
import tempfile
import threading
import tomllib
import unittest
from unittest import mock

PATH = os.path.join(os.path.dirname(__file__), "../roles/ironbgp/files/collect.py")
spec = importlib.util.spec_from_file_location("collect", PATH)
collect = importlib.util.module_from_spec(spec)
spec.loader.exec_module(collect)

# Each a way to write a peer's password in TOML.
WRITTEN = [
    '[[peers]]\nmd5_password = "correct horse"\n',
    "[[peers]]\nmd5_password='correct horse' # the router's\n",
    '[[peers]]\n"md5_password" = "correct \\"horse\\""\n',
    '[[peers]]\nmd5_password = "corr\\u0065ct\\thorse"\n',
    '[[peers]]\nmd5_password = "a # b = c, d } e"\naddress = "192.0.2.1"\n',
    'peers = [{ address = "192.0.2.1", md5_password = "correct horse", remote_as = 1 }]\n',
    '[[peers]]\nmd5_password = "first one"\n[[peers]]\nmd5_password = \'second one\'\n',
]


def passwords(text):
    return {p["md5_password"] for p in tomllib.loads(text)["peers"]}


class Hiding(unittest.TestCase):
    def test_every_password_is_found_and_replaced(self):
        for text in WRITTEN:
            with self.subTest(text):
                hidden, found = collect.hide(text)
                expected = tomllib.loads(text)
                for peer in expected["peers"]:
                    peer["md5_password"] = collect.HIDDEN
                self.assertEqual(tomllib.loads(hidden), expected, "all else is kept")
                self.assertLessEqual(passwords(text), found)

    def test_what_it_cannot_read_is_not_copied(self):
        for text in [
            '[[peers]]\nmd5_password = """correct\nhorse"""\n',
            "[[peers]]\nmd5_password = '''correct horse'''\n",
            '[[peers]]\n"md5\\u005fpassword" = "correct horse"\n',
            'peers = [{ "md5\\u005fpassword" = "correct horse" }]\n',
            'peers = [{ address = "192.0.2.1", "\\u006dd5_password"="correct horse" }]\n',
        ]:
            with self.subTest(text):
                self.assertTrue(passwords(text))
                self.assertRaises(ValueError, collect.hide, text)

    def test_an_unfinished_string_is_hidden_to_the_end_of_the_line(self):
        hidden, _ = collect.hide('md5_password = "correct horse\nlocal_as = 1\n')
        self.assertNotIn("correct", hidden)
        self.assertIn("local_as = 1", hidden)


class Collecting(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        self.c = collect.Collection(self.path("out"))

    def path(self, name):
        return os.path.join(self.dir.name, name)

    def config(self, text):
        with open(self.path("ironbgpd.toml"), "w") as f:
            f.write(text)
        self.c.settings("config.toml", self.path("ironbgpd.toml"))

    def test_a_password_in_another_file_stops_everything(self):
        self.config(WRITTEN[0])
        self.c.search()
        self.c.write("log/ironbgpd.txt", b"peer says: correct horse\n")
        with self.assertRaisesRegex(collect.Refused, "log/ironbgpd.txt"):
            self.c.search()

    def test_a_refusal_leaves_nothing(self):
        def leak(c, _):
            c.secrets.add("correct horse")
            c.write("log.txt", b"correct horse")
            return {}

        out = self.path("leak")
        with mock.patch.object(collect, "collect", leak), mock.patch.object(sys, "argv", ["", out]):
            with self.assertRaises(SystemExit) as stopped:
                collect.main()
        self.assertNotIn("horse", str(stopped.exception))
        self.assertEqual(os.listdir(self.dir.name), ["out"])

    def test_a_password_in_what_a_failure_said_stops_everything(self):
        for password in ["Connection refused", 'a "quoted" one']:
            with self.subTest(password):

                def fail(c, _, password=password):
                    c.secrets.add(password)
                    c.missing("health/readyz.txt", "why: " + password)
                    return {}

                out, said = self.path("failed"), io.StringIO()
                with mock.patch.object(collect, "collect", fail), mock.patch.object(
                    sys, "argv", ["", out]
                ), contextlib.redirect_stdout(said):
                    with self.assertRaises(SystemExit) as stopped:
                        collect.main()
                self.assertNotIn(password, str(stopped.exception) + said.getvalue())
                self.assertEqual(os.listdir(self.dir.name), ["out"])

    def test_an_answer_that_breaks_off_is_missing(self):
        for answer in [b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nabc", b"not HTTP\r\n\r\n", b""]:
            with self.subTest(answer), socket.create_server(("127.0.0.1", 0)) as server:

                def serve(server=server, answer=answer):
                    connection, _ = server.accept()
                    with connection:
                        connection.recv(4096)
                        connection.sendall(answer)

                thread = threading.Thread(target=serve)
                thread.start()
                self.c.fetch("a", "http://127.0.0.1:{}/livez".format(server.getsockname()[1]))
                thread.join()
                self.assertIn("missing", self.c.items["a"])

    def test_what_the_search_cannot_know_is_said(self):
        self.config('[[peers]]\nmd5_password = "abc"\n')
        self.c.settings("saved.toml", self.dir.name)
        self.assertEqual(self.c.summary().count("not searched for"), 2)

    def test_a_command_without_an_answer_is_missing(self):
        self.c.run("a", "sh", "-c", "echo why; exit 3")
        self.c.run("b", self.path("no such program"))
        self.c.run("c", "sleep", "5", timeout=0.1)
        self.c.read("d", self.path("no such file"))
        self.c.fetch("e", "http://127.0.0.1:1/readyz")
        for name in "abcde":
            self.assertTrue(self.c.items[name]["missing"], name)
        self.assertIn("why", self.c.items["a"]["missing"])
        self.assertEqual(os.listdir(self.path("out")), [])

    def test_the_newest_of_a_long_log_is_kept(self):
        with mock.patch.object(collect, "MOST_BYTES", 4):
            self.c.write("log", b"old new!")
        with open(self.path("out/log"), "rb") as f:
            self.assertEqual(f.read(), b"new!")
        self.assertTrue(self.c.items["log"]["cut"])


if __name__ == "__main__":
    unittest.main()
