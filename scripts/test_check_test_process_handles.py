"""Exercise the test process handle check on fixture repositories and on this checkout."""

from pathlib import Path
import subprocess
import sys
import tempfile
import textwrap
import unittest

import check_test_process_handles as subject

FINDING = "test code opens a process by PID with the right to end it"


class TestProcessHandlesTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)

    def write(self, name, text):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(textwrap.dedent(text).lstrip("\n"), encoding="utf-8")

    def errors(self):
        return subject.check(self.root)[1]

    def run_check(self):
        return subprocess.run([sys.executable, str(Path(subject.__file__).resolve()),
                               "--root", str(self.root)], capture_output=True, text=True)

    def test_repository_passes(self):
        checked, errors = subject.check(subject.ROOT)
        self.assertEqual(errors, [])
        self.assertGreater(checked, 0)

    def test_termination_by_pid_in_test_code_is_reported_with_file_and_line(self):
        self.write("src/main.rs", """
            mod native;
            fn main() {}
            #[cfg(test)]
            mod tests;
        """)
        self.write("src/tests.rs", """
            fn end(pid: u32) {
                let handle = unsafe {
                    OpenProcess(
                        PROCESS_TERMINATE | SYNCHRONIZE,
                        0,
                        pid,
                    )
                };
            }
        """)
        self.write("src/native.rs", """
            pub fn production() {}
            #[cfg(all(test, windows))]
            mod windows_tests {
                fn end(pid: u32) { unsafe { OpenProcess(PROCESS_ALL_ACCESS, 0, pid) }; }
            }
            #[test]
            fn shell() { Command::new("TASKKILL.exe").args(["/F", "/PID", "1"]); }
        """)
        self.write("tests/integration.rs", """
            #[test]
            fn script() {
                let script = r#"
                    Get-Process ping | Stop-Process -Force
                "#;
            }
        """)
        errors = self.errors()
        self.assertEqual([error.split(": ", 1)[0] for error in errors], [
            "src/native.rs:4",
            "src/native.rs:7",
            "src/tests.rs:3",
            "tests/integration.rs:4",
        ])
        self.assertIn(FINDING, errors[0])
        self.assertIn("(`TASKKILL`)", errors[1])
        self.assertIn("(`Stop-Process`)", errors[3])
        result = self.run_check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("src/tests.rs:3: " + FINDING, result.stderr)
        self.assertIn("Test process handles: FAIL (4 findings)", result.stderr)

    def test_the_same_call_in_production_code_is_accepted(self):
        # A file's name confers nothing: `tests.rs` here is a production module.
        self.write("src/main.rs", """
            mod tests;
            fn close(pid: u32) {
                unsafe { OpenProcess(PROCESS_TERMINATE | SYNCHRONIZE, 0, pid) };
            }
            #[cfg(any(test, windows))]
            fn either(pid: u32) { OpenProcess(PROCESS_TERMINATE, 0, pid); }
            #[cfg(not(test))]
            fn shell() { Command::new("taskkill"); }
        """)
        self.write("src/tests.rs", """
            pub fn end(pid: u32) { OpenProcess(PROCESS_TERMINATE, 0, pid); }
        """)
        self.assertEqual(self.errors(), [])
        result = self.run_check()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Test process handles: OK", result.stdout)

    def test_other_access_comments_and_handles_are_accepted_in_test_code(self):
        self.write("src/lib.rs", """
            #[cfg(test)]
            mod tests {
                // OpenProcess(PROCESS_TERMINATE, 0, pid) and taskkill, in a comment.
                /* Stop-Process -Id 1 */
                fn observe(pid: u32) {
                    unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, 0, pid) };
                }
                fn duplicate(child: &Child) {
                    DuplicateHandle(process, child.as_raw_handle(), process, &mut handle,
                                    PROCESS_TERMINATE, 0, 0);
                }
                const NOTE: &str = "PROCESS_TERMINATE OpenProcess";
            }
        """)
        self.assertEqual(self.errors(), [])

    def test_an_exemption_needs_a_reason(self):
        self.write("src/lib.rs", """
            #[cfg(test)]
            mod tests {
                fn above(pid: u32) {
                    // allow-end-by-pid: the PID comes from a process this test cannot create.
                    // A second comment line keeps the marker in place.
                    OpenProcess(PROCESS_TERMINATE, 0, pid);
                }
                fn same_line(pid: u32) {
                    OpenProcess(PROCESS_TERMINATE, 0, pid); // allow-end-by-pid: a stated reason
                }
            }
        """)
        self.assertEqual(self.errors(), [])
        self.write("src/lib.rs", """
            #[cfg(test)]
            mod tests {
                fn without_reason(pid: u32) {
                    // allow-end-by-pid:
                    OpenProcess(PROCESS_TERMINATE, 0, pid);
                }
            }
        """)
        errors = self.errors()
        self.assertEqual(len(errors), 2, errors)
        self.assertEqual(errors[0], "src/lib.rs:4: exemption marker without a reason")
        self.assertTrue(errors[1].startswith("src/lib.rs:5: " + FINDING), errors[1])

    def test_a_marker_that_exempts_nothing_fails(self):
        self.write("src/lib.rs", """
            fn production(pid: u32) {
                // allow-end-by-pid: production code is not checked.
                OpenProcess(PROCESS_TERMINATE, 0, pid);
            }
            #[cfg(test)]
            mod tests {
                fn separated(pid: u32) {
                    // allow-end-by-pid: a line of code separates it from the call.
                    let access = 1;
                    OpenProcess(PROCESS_TERMINATE, 0, pid);
                }
            }
        """)
        self.assertEqual(self.errors(), [
            "src/lib.rs:2: exemption marker exempts nothing",
            "src/lib.rs:8: exemption marker exempts nothing",
            "src/lib.rs:10: " + subject.OPEN_PROCESS_FINDING + subject.REMEDY,
        ])

    def test_literals_and_comments_do_not_move_test_boundaries(self):
        self.write("src/lib.rs", """
            fn production<'a>(text: &'a str) {
                let brace = '}';
                let quote = '"';
                let string = "} \\" }";
                let raw = r#"} " }"#;
                /* } /* nested } */ } */
                // }
            }
            #[cfg(test)]
            mod tests {
                const CLOSE: char = '{';
                const TEXT: &str = "{ /* //";
                fn end(pid: u32) { OpenProcess(PROCESS_TERMINATE, 0, pid); }
            }
            fn after(pid: u32) { OpenProcess(PROCESS_TERMINATE, 0, pid); }
        """)
        self.assertEqual([error.split(": ", 1)[0] for error in self.errors()],
                         ["src/lib.rs:13"])

    def test_test_items_end_where_their_item_ends(self):
        self.write("src/lib.rs", """
            fn production(pid: u32) {
                #[cfg(test)]
                hook(pid);
                OpenProcess(PROCESS_TERMINATE, 0, pid);
                #[cfg(test)]
                let pair: Vec<(u32, u32)> = vec![(pid, OpenProcess(PROCESS_TERMINATE, 0, pid))];
                match pid {
                    #[cfg(test)]
                    0 => OpenProcess(PROCESS_TERMINATE, 0, pid),
                    _ => OpenProcess(PROCESS_TERMINATE, 0, pid),
                }
            }
            #[cfg(test)]
            fn generic<A, B>(pid: u32) { OpenProcess(PROCESS_TERMINATE, 0, pid); }
            fn later(pid: u32) { OpenProcess(PROCESS_TERMINATE, 0, pid); }
        """)
        self.assertEqual([error.split(": ", 1)[0] for error in self.errors()],
                         ["src/lib.rs:6", "src/lib.rs:9", "src/lib.rs:14"])

    def test_module_declarations_decide_what_is_test_code(self):
        self.write("src/lib.rs", """
            #[cfg(test)]
            #[path = "helpers/renamed.rs"]
            pub(crate) mod support;
            #[cfg(test)]
            mod inline {
                mod nested;
            }
            mod plain;
        """)
        call = "fn end(pid: u32) { OpenProcess(PROCESS_TERMINATE, 0, pid); }\n"
        self.write("src/helpers/renamed.rs", "mod deeper;\n" + call)
        self.write("src/helpers/renamed/deeper.rs", call)
        self.write("src/inline/nested.rs", call)
        self.write("src/plain.rs", call)
        # No declaration reaches this file, whatever its name says.
        self.write("src/orphan_tests.rs", call)
        self.assertEqual([error.split(": ", 1)[0] for error in self.errors()], [
            "src/helpers/renamed.rs:2",
            "src/helpers/renamed/deeper.rs:1",
            "src/inline/nested.rs:1",
        ])

    def test_a_module_that_resolves_to_no_file_fails(self):
        self.write("src/lib.rs", """
            #[cfg(test)]
            mod missing;
        """)
        self.assertEqual(self.errors(), ["src/lib.rs:2: module `missing` resolves to no file"])
        self.assertEqual(self.run_check().returncode, 1)

    def test_cfg_predicates_that_require_test(self):
        for predicate, expected in [
            ("test", True),
            ("all(test, windows)", True),
            ('all(target_os = "macos", test)', True),
            ("any(test, all(test, unix))", True),
            ("any(test, windows)", False),
            ("not(test)", False),
            ("windows", False),
            ("any()", False),
        ]:
            with self.subTest(predicate=predicate):
                self.assertEqual(subject.requires_test(predicate), expected)


if __name__ == "__main__":
    unittest.main()
