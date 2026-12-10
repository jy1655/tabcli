import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
import unittest
import warnings
import zipfile

SCRIPT = Path(__file__).with_name("verify_windows_archive_text.py")
# Built at run time: a committed CRLF fixture would be rewritten by a Windows checkout.
TEXT = {
    "LICENSE": b"MIT License\n\nCopyright (c) example\n",
    "THIRD_PARTY_NOTICES.md": b"# Third-party notices\n\n## example 1.0.0\n\nlicense text\n",
}


def crlf(data):
    return data.replace(b"\n", b"\r\n")


def mark_encrypted(path, member):
    """Set the encryption flag in the member's central directory entry."""
    data = bytearray(path.read_bytes())
    end = data.rindex(b"PK\x05\x06")
    offset = int.from_bytes(data[end + 16:end + 20], "little")
    marked = 0
    while data[offset:offset + 4] == b"PK\x01\x02":
        name, extra, comment = (
            int.from_bytes(data[offset + at:offset + at + 2], "little") for at in (28, 30, 32)
        )
        if data[offset + 46:offset + 46 + name] == member.encode():
            data[offset + 8] |= 0x01
            marked += 1
        offset += 46 + name + extra + comment
    assert marked == 1, marked
    path.write_bytes(bytes(data))


class WindowsArchiveTextTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.repository = self.root / "repository"
        self.repository.mkdir()
        # No user or system configuration, in particular no core.autocrlf.
        global_config = self.root / "gitconfig"
        global_config.write_bytes(b"")
        self.environment = dict(
            os.environ,
            GIT_CONFIG_GLOBAL=str(global_config),
            GIT_CONFIG_NOSYSTEM="1",
            GIT_AUTHOR_NAME="release test",
            GIT_AUTHOR_EMAIL="release@example.invalid",
            GIT_COMMITTER_NAME="release test",
            GIT_COMMITTER_EMAIL="release@example.invalid",
        )
        self.git("init", "-q")
        for member, data in TEXT.items():
            (self.repository / member).write_bytes(data)
        self.git("add", *TEXT)
        self.git("commit", "-q", "-m", "release")
        self.commit = self.git("rev-parse", "HEAD")

    def git(self, *arguments):
        result = subprocess.run(
            ["git", *arguments], cwd=self.repository, env=self.environment,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, check=True,
        )
        return result.stdout.decode("ascii").strip()

    def archive(self, members):
        path = self.root / "tabcli-1.2.3-x86_64-pc-windows-msvc.zip"
        with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED) as bundle, \
                warnings.catch_warnings():
            # A duplicated member is written on purpose.
            warnings.simplefilter("ignore", UserWarning)
            bundle.writestr("tabcli.exe", b"MZ")
            for member, data in members:
                bundle.writestr(member, data)
        return path

    def verify(self, archive, commit=None, members=()):
        return subprocess.run(
            [sys.executable, "-I", str(SCRIPT), commit or self.commit, str(archive), *members],
            cwd=self.repository, env=self.environment,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        )

    def expected(self):
        return [(member, crlf(data)) for member, data in TEXT.items()]

    def test_archive_with_the_tagged_text_in_crlf_passes(self):
        result = self.verify(self.archive(self.expected()))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(
            f"match {self.commit} with LF converted to CRLF: "
            "LICENSE, THIRD_PARTY_NOTICES.md".encode(),
            result.stdout,
        )
        self.assertEqual(result.stderr, b"")

    def test_one_changed_byte_in_either_member_fails_and_names_it(self):
        for changed in TEXT:
            with self.subTest(changed=changed):
                members = []
                for member, data in self.expected():
                    if member == changed:
                        middle = len(data) // 2
                        replacement = b"x" if data[middle:middle + 1] != b"x" else b"y"
                        data = data[:middle] + replacement + data[middle + 1:]
                    members.append((member, data))
                result = self.verify(self.archive(members))
                self.assertEqual(result.returncode, 1)
                self.assertIn(f"{changed}: differs from".encode(), result.stderr)
                (other,) = set(TEXT) - {changed}
                self.assertNotIn(f"{other}:".encode(), result.stderr)
                self.assertEqual(result.stdout, b"")

    def test_members_that_kept_lf_fail(self):
        result = self.verify(self.archive(TEXT.items()))
        self.assertEqual(result.returncode, 1)
        for member in TEXT:
            self.assertIn(
                f"{member}: differs from {self.commit}:{member} with LF converted to CRLF; "
                "it holds the tagged LF bytes unconverted".encode(),
                result.stderr,
            )

    def test_missing_or_duplicated_member_fails_and_names_it(self):
        missing = self.verify(self.archive(self.expected()[:1]))
        self.assertEqual(missing.returncode, 1)
        self.assertIn(b"THIRD_PARTY_NOTICES.md: appears 0 times", missing.stderr)
        duplicated = self.verify(self.archive(self.expected() + self.expected()[:1]))
        self.assertEqual(duplicated.returncode, 1)
        self.assertIn(b"LICENSE: appears 2 times", duplicated.stderr)

    def test_member_missing_at_the_commit_fails_and_names_it(self):
        self.git("rm", "-q", "THIRD_PARTY_NOTICES.md")
        self.git("commit", "-q", "-m", "without notices")
        without = self.git("rev-parse", "HEAD")
        result = self.verify(self.archive(self.expected()), without)
        self.assertEqual(result.returncode, 1)
        self.assertIn(f"THIRD_PARTY_NOTICES.md: missing at {without}".encode(), result.stderr)
        self.assertNotIn(b"LICENSE:", result.stderr)

    def test_a_stored_name_cut_at_a_nul_byte_is_not_the_member(self):
        shadow = zipfile.ZipInfo("LICENSE")
        shadow.filename = "LICENSE\x00shadow"
        archive = self.archive([(shadow, crlf(TEXT["LICENSE"]))] + self.expected()[1:])
        with zipfile.ZipFile(archive) as bundle:
            # The fixture would pass a check of ZipInfo.filename.
            self.assertIn("LICENSE", bundle.namelist())
        result = self.verify(archive)
        self.assertEqual(result.returncode, 1)
        self.assertIn(b"LICENSE: appears 0 times", result.stderr)

    def test_an_entry_that_is_not_a_regular_file_fails_and_names_it(self):
        for name, attributes, accepted in (
            ("MS-DOS directory", 0x10, False),
            ("Unix directory", (stat.S_IFDIR | 0o755) << 16, False),
            ("Unix symbolic link", (stat.S_IFLNK | 0o777) << 16, False),
            ("Unix regular file, archive bit", (stat.S_IFREG | 0o644) << 16 | 0x20, True),
            ("no attributes", 0, True),
        ):
            with self.subTest(name):
                entry = zipfile.ZipInfo("LICENSE")
                entry.external_attr = attributes
                archive = self.archive([(entry, crlf(TEXT["LICENSE"]))] + self.expected()[1:])
                result = self.verify(archive)
                if accepted:
                    self.assertEqual(result.returncode, 0, result.stderr)
                else:
                    self.assertEqual(result.returncode, 1)
                    self.assertIn(b"LICENSE: is not a regular file", result.stderr)

    def test_an_unreadable_member_does_not_hide_a_differing_one(self):
        members = self.expected()
        members[1] = (members[1][0], members[1][1].replace(b"license", b"LICENSE"))
        archive = self.archive(members)
        mark_encrypted(archive, "LICENSE")
        with zipfile.ZipFile(archive) as bundle:
            self.assertRaises(RuntimeError, bundle.read, "LICENSE")
        result = self.verify(archive)
        self.assertEqual(result.returncode, 1)
        self.assertIn(b"LICENSE: cannot be read: RuntimeError", result.stderr)
        self.assertIn(b"THIRD_PARTY_NOTICES.md: differs from", result.stderr)
        self.assertNotIn(b"Traceback", result.stderr)

    def test_a_size_that_fits_neither_text_is_refused_before_reading(self):
        oversized = crlf(TEXT["LICENSE"]) + bytes(1 << 20)
        archive = self.archive([("LICENSE", oversized)] + self.expected()[1:])
        # Reading this member would fail, so its rejection comes from the declared size.
        mark_encrypted(archive, "LICENSE")
        result = self.verify(archive)
        self.assertEqual(result.returncode, 1)
        self.assertIn(
            f"LICENSE: differs from {self.commit}:LICENSE with LF converted to CRLF; "
            f"it declares {len(oversized)} bytes, not {len(crlf(TEXT['LICENSE']))}".encode(),
            result.stderr,
        )
        self.assertNotIn(b"cannot be read", result.stderr)

    def test_named_members_limit_the_check_for_archives_without_notices(self):
        archive = self.archive(self.expected()[:1])
        result = self.verify(archive, members=["LICENSE"])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(result.stdout.rstrip().endswith(b"CRLF: LICENSE"))
        self.assertEqual(self.verify(archive).returncode, 1)
        lf = self.verify(self.archive(list(TEXT.items())[:1]), members=["LICENSE"])
        self.assertEqual(lf.returncode, 1)
        self.assertIn(b"LICENSE: differs from", lf.stderr)
        for members in (["tabcli.exe"], ["LICENSE", "LICENSE"]):
            with self.subTest(members=members):
                refused = self.verify(archive, members=members)
                self.assertEqual(refused.returncode, 2)
                self.assertIn(b"members must be distinct names", refused.stderr)

    def test_compares_with_the_named_commit_not_the_checkout(self):
        archive = self.archive(self.expected())
        (self.repository / "LICENSE").write_bytes(b"changed\n")
        self.git("commit", "-q", "-am", "change")
        changed = self.git("rev-parse", "HEAD")
        result = self.verify(archive, changed)
        self.assertEqual(result.returncode, 1)
        self.assertIn(b"LICENSE: differs from", result.stderr)
        self.assertEqual(self.verify(archive).returncode, 0)

    def test_requires_a_full_commit_id_of_this_repository(self):
        archive = self.archive(self.expected())
        for commit in ("HEAD", self.commit[:12], self.commit.upper()):
            with self.subTest(commit=commit):
                result = self.verify(archive, commit)
                self.assertEqual(result.returncode, 2)
                self.assertIn(b"full lowercase commit ID", result.stderr)
        unknown = self.verify(archive, "0" * 40)
        self.assertEqual(unknown.returncode, 1)
        self.assertIn(b"is not a commit in this repository", unknown.stderr)


if __name__ == "__main__":
    unittest.main()
