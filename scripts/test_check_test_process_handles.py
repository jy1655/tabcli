"""Exercise the process handle check on Git fixture repositories and on this checkout."""

import os
from pathlib import Path
import subprocess
import sys
import tempfile
import textwrap
import unittest
from unittest import mock

import check_test_process_handles as subject

OPEN = subject.OPEN_PROCESS_FINDING + subject.REMEDY


class TestProcessHandlesTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.git("init", "-q")

    def git(self, *arguments, input=None):
        return subprocess.run(["git", *arguments], cwd=self.root, env=subject.git_environment(),
                              check=True, capture_output=True, input=input).stdout

    def track(self, name, text):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        if isinstance(text, str):
            text = textwrap.dedent(text).lstrip("\n").encode("utf-8")
        path.write_bytes(text)
        self.git("add", "--", name)
        return path

    def errors(self):
        return subject.check(self.root)[1]

    def run_check(self, root=None):
        return subprocess.run([sys.executable, str(Path(subject.__file__).resolve()),
                               "--root", str(root or self.root)], capture_output=True, text=True)

    def test_repository_passes(self):
        checked, errors = subject.check(subject.ROOT)
        self.assertEqual(errors, [])
        self.assertGreater(checked, 0)

    def test_open_process_with_the_right_to_end_is_reported_in_any_file(self):
        self.track("src/production.rs", """
            fn close(pid: u32) {
                unsafe { OpenProcess(PROCESS_TERMINATE | SYNCHRONIZE, 0, pid) };
            }
        """)
        self.track("tests/integration.rs", """
            fn end(pid: u32) {
                let handle = unsafe {
                    OpenProcess(
                        PROCESS_QUERY_LIMITED_INFORMATION
                            | PROCESS_ALL_ACCESS,
                        0,
                        pid,
                    )
                };
            }
        """)
        self.assertEqual(self.errors(), [
            "src/production.rs:2: " + OPEN,
            "tests/integration.rs:3: " + OPEN,
        ])
        result = self.run_check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("src/production.rs:2: " + OPEN, result.stderr)
        self.assertIn("Test process handles: FAIL (2 findings)", result.stderr)

    def test_the_access_is_read_only_inside_the_call(self):
        self.track("src/lib.rs", """
            fn observe(pid: u32) {
                OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, 0, pid);
                let later = PROCESS_TERMINATE;
                OpenProcessToken(process, TOKEN_QUERY | PROCESS_TERMINATE);
                NtOpenProcess(&mut handle, PROCESS_TERMINATE, &attributes, &id);
                DuplicateHandle(process, child, process, &mut handle, PROCESS_TERMINATE, 0, 0);
                open_observed_process(pid, PROCESS_TERMINATE);
            }
        """)
        self.assertEqual(self.errors(), [])
        self.assertEqual(self.run_check().returncode, 0)

    def test_commands_are_found_anywhere_in_any_case(self):
        self.track("src/lib.rs", """
            // TASKKILL in a comment.
            const SCRIPT: &str = "Write-Host first\\nStop-Process -Id 123";
            fn shell() { Command::new("taskkill.exe").args(["/F", "/PID", "1"]); }
        """)
        self.assertEqual([error.split(": ", 1) for error in self.errors()], [
            ["src/lib.rs:1", subject.COMMAND_FINDING.format("TASKKILL")],
            ["src/lib.rs:2", subject.COMMAND_FINDING.format("Stop-Process")],
            ["src/lib.rs:3", subject.COMMAND_FINDING.format("taskkill")],
        ])

    def test_no_marker_exempts_a_command(self):
        self.track("src/lib.rs", """
            fn shell() {
                Command::new("taskkill"); // allow-end-by-pid: a stated reason
                // allow-end-by-pid: a stated reason
                Command::new("Stop-Process");
            }
        """)
        self.assertEqual(self.errors(), [
            "src/lib.rs:2: " + subject.COMMAND_FINDING.format("taskkill"),
            "src/lib.rs:2: exemption marker exempts nothing",
            "src/lib.rs:3: exemption marker exempts nothing",
            "src/lib.rs:4: " + subject.COMMAND_FINDING.format("Stop-Process"),
        ])

    def test_a_command_inside_a_marker_is_reported(self):
        self.track("src/lib.rs", """
            // allow-end-by-pid: original taskkill exception: // allow-end-by-pid: see #508
            fn f() {}
            // allow-end-by-pid: nothing here calls taskkill
            fn g() {}
        """)
        self.assertEqual(self.errors(), [
            "src/lib.rs:1: " + subject.COMMAND_FINDING.format("taskkill"),
            "src/lib.rs:1: exemption marker exempts nothing",
            "src/lib.rs:3: " + subject.COMMAND_FINDING.format("taskkill"),
            "src/lib.rs:3: exemption marker exempts nothing",
        ])

    def test_a_marker_at_the_end_of_the_line_exempts_it(self):
        self.track("src/lib.rs", """
            fn end(pid: u32) {
                OpenProcess(PROCESS_TERMINATE, 0, pid); // allow-end-by-pid: a stated reason
            }
        """)
        self.assertEqual(self.errors(), [])

    def test_a_marker_alone_on_the_line_above_exempts_it(self):
        self.track("src/lib.rs", """
            fn end(pid: u32) {
                // allow-end-by-pid: a stated reason
                OpenProcess(
                    PROCESS_TERMINATE,
                    0,
                    pid,
                );
            }
        """)
        self.assertEqual(self.errors(), [])

    def test_a_marker_without_a_reason_fails_and_exempts_nothing(self):
        self.track("src/lib.rs", """
            fn end(pid: u32) {
                // allow-end-by-pid:
                OpenProcess(PROCESS_TERMINATE, 0, pid);
            }
        """)
        self.assertEqual(self.errors(), [
            "src/lib.rs:2: exemption marker without a reason",
            "src/lib.rs:3: " + OPEN,
        ])

    def test_a_marker_that_exempts_nothing_fails(self):
        self.track("src/lib.rs", """
            // allow-end-by-pid: nothing follows
            fn nothing() {}
            fn two_lines_below(pid: u32) {
                // allow-end-by-pid: a blank line separates it from the call

                OpenProcess(PROCESS_TERMINATE, 0, pid);
            }
        """)
        self.assertEqual(self.errors(), [
            "src/lib.rs:1: exemption marker exempts nothing",
            "src/lib.rs:4: exemption marker exempts nothing",
            "src/lib.rs:6: " + OPEN,
        ])

    def test_a_marker_on_a_code_line_does_not_exempt_the_next_line(self):
        self.track("src/lib.rs", """
            fn end(pid: u32) -> bool {
                "unrelated" // allow-end-by-pid: this line holds no finding
                    .contains(OpenProcess(PROCESS_TERMINATE, 0, pid))
            }
        """)
        self.assertEqual(self.errors(), [
            "src/lib.rs:2: exemption marker exempts nothing",
            "src/lib.rs:3: " + OPEN,
        ])

    def test_marker_text_before_a_finding_does_not_exempt_it(self):
        # The marker starts at the first marker prefix on the line, so a trailing one after it
        # is part of its reason.
        self.track("src/lib.rs", """
            fn end(pid: u32) {
                let note = "// allow-end-by-pid: in a string"; OpenProcess(PROCESS_TERMINATE, 0, pid);
                let s = "// allow-end-by-pid: s"; OpenProcess(PROCESS_TERMINATE, 0, pid); // allow-end-by-pid: r
            }
        """)
        self.assertEqual(self.errors(), [
            "src/lib.rs:2: exemption marker exempts nothing",
            "src/lib.rs:2: " + OPEN,
            "src/lib.rs:3: exemption marker exempts nothing",
            "src/lib.rs:3: " + OPEN,
        ])

    def test_a_comment_that_only_contains_a_marker_does_not_exempt_the_next_line(self):
        self.track("src/lib.rs", """
            fn end(pid: u32) {
                // example: // allow-end-by-pid: a stated reason
                OpenProcess(PROCESS_TERMINATE, 0, pid);
            }
        """)
        self.assertEqual(self.errors(), [
            "src/lib.rs:2: exemption marker exempts nothing",
            "src/lib.rs:3: " + OPEN,
        ])

    def test_a_symbolic_link_in_the_index_is_refused_as_a_regular_file(self):
        self.track("src/lib.rs", "fn f() {}\n")
        # What a checkout with `core.symlinks=false` makes of a link: a regular file that holds
        # the target's name, and an index entry of mode 120000.
        target = self.git("hash-object", "-w", "--stdin", input=b"lib.rs").decode().strip()
        self.git("update-index", "--add", "--cacheinfo", f"120000,{target},src/link.rs")
        (self.root / "src/link.rs").write_bytes(b"lib.rs")
        self.assertEqual(self.errors(), ["src/link.rs: is a symbolic link in the Git index"])

    def test_variables_that_select_another_index_are_ignored(self):
        self.track("src/lib.rs", "fn f() { Command::new(\"taskkill\"); }\n")
        scratch = self.root.parent / (self.root.name + "-scratch-index")
        scratch.write_bytes(b"not an index")
        self.addCleanup(scratch.unlink)
        with mock.patch.dict(os.environ, {"GIT_INDEX_FILE": str(scratch)}):
            self.track("src/other.rs", "fn g() {}\n")
            self.assertEqual([error.split(": ", 1)[0] for error in self.errors()],
                             ["src/lib.rs:1"])
            result = subprocess.run([sys.executable, str(Path(subject.__file__).resolve()),
                                     "--root", str(self.root)], capture_output=True, text=True)
        self.assertIn("src/lib.rs:1: ", result.stderr)
        self.assertIn("Test process handles: FAIL (1 findings)", result.stderr)
        self.assertEqual(scratch.read_bytes(), b"not an index")

    def test_a_symbolic_link_is_refused(self):
        self.track("src/lib.rs", "fn f() {}\n")
        target = self.track("src/real.rs", "fn g() {}\n")
        os.remove(self.root / "src/lib.rs")
        try:
            os.symlink(target, self.root / "src/lib.rs")
        except (OSError, NotImplementedError) as error:
            self.skipTest(f"symlink creation unavailable: {error}")
        self.assertEqual(self.errors(), ["src/lib.rs: is a symbolic link or lies under one"])
        self.assertEqual(self.run_check().returncode, 1)

    def test_a_path_under_a_linked_directory_is_refused(self):
        self.track("linked/lib.rs", "fn f() {}\n")
        self.track("real/lib.rs", "fn f() {}\n")
        (self.root / "linked/lib.rs").unlink()
        (self.root / "linked").rmdir()
        try:
            os.symlink(self.root / "real", self.root / "linked", target_is_directory=True)
        except (OSError, NotImplementedError) as error:
            self.skipTest(f"symlink creation unavailable: {error}")
        self.assertEqual(self.errors(), ["linked/lib.rs: is a symbolic link or lies under one"])

    def test_a_path_that_is_not_a_regular_file_is_refused(self):
        path = self.track("src/lib.rs", "fn f() {}\n")
        path.unlink()
        path.mkdir()
        self.assertEqual(self.errors(), ["src/lib.rs: is not a regular file"])
        path.rmdir()
        self.assertEqual(len(self.errors()), 1)
        self.assertTrue(self.errors()[0].startswith("src/lib.rs: cannot be read:"))

    def test_an_unreadable_file_is_refused(self):
        self.track("src/lib.rs", "fn f() {}\n")
        refused = PermissionError(13, "Permission denied")
        with mock.patch.object(Path, "read_bytes", side_effect=refused):
            self.assertEqual(self.errors(),
                             ["src/lib.rs: cannot be read: [Errno 13] Permission denied"])

    def test_a_file_that_is_not_utf8_is_refused(self):
        self.track("src/lib.rs", b"fn f() { let s = \"\xff\"; }\n")
        self.assertEqual(self.errors(), ["src/lib.rs: is not UTF-8"])
        self.assertEqual(self.run_check().returncode, 1)

    def test_a_missing_root_fails(self):
        result = self.run_check(self.root / "missing")
        self.assertEqual(result.returncode, 1)
        self.assertIn("is not a directory", result.stderr)

    def test_a_directory_that_is_not_the_top_of_a_work_tree_fails(self):
        self.track("src/lib.rs", "fn f() {}\n")
        with self.assertRaisesRegex(subject.CheckError, "is not the top of a Git work tree"):
            subject.check(self.root / "src")
        with tempfile.TemporaryDirectory() as outside:
            result = self.run_check(Path(outside))
            self.assertEqual(result.returncode, 1)
            self.assertIn("git failed", result.stderr)

    def test_a_tree_without_tracked_rust_files_fails(self):
        (self.root / "untracked.rs").write_text("fn f() {}\n", encoding="utf-8")
        self.track("README.md", "text\n")
        with self.assertRaisesRegex(subject.CheckError, "no tracked .rs file"):
            subject.check(self.root)
        self.assertEqual(self.run_check().returncode, 1)


if __name__ == "__main__":
    unittest.main()
