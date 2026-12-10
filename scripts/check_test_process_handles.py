#!/usr/bin/env python3
"""Reject Rust code that opens a process by its PID in order to end it.

Windows gives a PID to another process once the last handle to the process that had it is
closed, so code that ends a process it opened by PID can end an unrelated process. A test ends
only a process it holds by a handle from where it created the process: the handle of a
`std::process::Child`, or one duplicated from it.

The check reads every tracked `.rs` file (`git ls-files`) as plain text, test and production
code alike, and reports the file and line where each of these starts:

- an `OpenProcess(` call whose argument text, up to the matching parenthesis and across lines,
  names `PROCESS_TERMINATE` or `PROCESS_ALL_ACCESS`;
- `taskkill` or `stop-process` anywhere in a file, in any case, comments included: both end
  processes by PID or by image name.

A finding is exempted by a comment `// allow-end-by-pid: <reason>` at the end of the line where
it starts, or alone on the line directly above it. A marker without a reason fails the check,
and so does a marker that exempts nothing. The reason must be true: it names the identity check
the line relies on or, where there is none yet, the issue that tracks one.

The check also fails when the root is not the top of a Git work tree, Git fails, no `.rs` file
is tracked, or a tracked `.rs` path is a symbolic link or lies under one, is not a regular file,
cannot be read or is not UTF-8.

It does not see:

- an access mask held in a variable or a constant, passed through another function such as
  `open_observed_process(pid, PROCESS_TERMINATE)`, or written as a number;
- `OpenProcess` under another name (an alias, a function value, `NtOpenProcess`), or the end of
  its argument text when a parenthesis inside a string or a comment unbalances it;
- other ways to end a process by PID or name: .NET `Process.GetProcessById(..).Kill()`, the
  PowerShell aliases `kill` and `spps`, `wmic`, a CIM `Terminate` call, or a command name
  assembled at run time;
- `kill(2)` by PID on macOS and Linux;
- files that are not tracked `.rs` files: untracked ones, and scripts or fixtures in other
  languages.
"""

import argparse
import bisect
import os
from pathlib import Path
import re
import stat
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
OPEN_PROCESS = re.compile(r"\bOpenProcess\s*\(")
TERMINATE_ACCESS = re.compile(r"\bPROCESS_(?:TERMINATE|ALL_ACCESS)\b")
COMMAND = re.compile(r"taskkill|stop-process", re.IGNORECASE)
PARENTHESIS = re.compile(r"[()]")
MARKER = re.compile(r"//[ \t]*allow-end-by-pid:(.*)$")
OPEN_PROCESS_FINDING = ("opens a process by PID with the right to end it "
                        "(`OpenProcess` with `PROCESS_TERMINATE` or `PROCESS_ALL_ACCESS`)")
COMMAND_FINDING = "ends a process by PID or name (`{}`)"
REMEDY = ("; end it through a handle from its creation, or mark the line with "
          "`// allow-end-by-pid: <reason>`")


class CheckError(Exception):
    pass


def tracked_rust_files(root):
    """The tracked `.rs` paths of the work tree whose top is `root`."""
    if not root.is_dir():
        raise CheckError(f"{root} is not a directory")
    try:
        top = subprocess.run(["git", "rev-parse", "--show-toplevel"], cwd=root, check=True,
                             stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        listing = subprocess.run(["git", "ls-files", "-z", "--", "*.rs"], cwd=root, check=True,
                                 stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        top, listing = top.stdout.decode("utf-8").strip(), listing.stdout.decode("utf-8")
        same = os.path.samefile(top, root)
    except subprocess.CalledProcessError as error:
        detail = error.stderr.decode("utf-8", "replace").strip()
        raise CheckError(f"git failed in {root}: {detail or error}") from error
    except (OSError, UnicodeDecodeError) as error:
        raise CheckError(f"cannot list the tracked files of {root}: {error}") from error
    if not same:
        raise CheckError(f"{root} is not the top of a Git work tree")
    names = [name for name in listing.split("\0") if name]
    if not names:
        raise CheckError(f"no tracked .rs file in {root}")
    return names


def read(root, name):
    """The text of a tracked file, or the reason it cannot be read as one."""
    path = root / name
    real_root = os.path.normcase(os.path.realpath(root))
    if os.path.normcase(os.path.realpath(path)) != os.path.normcase(
            os.path.join(real_root, *name.split("/"))):
        return None, "is a symbolic link or lies under one"
    try:
        mode = os.lstat(path).st_mode
    except OSError as error:
        return None, f"cannot be read: {error}"
    if not stat.S_ISREG(mode):
        return None, "is not a regular file"
    try:
        return path.read_bytes().decode("utf-8"), None
    except OSError as error:
        return None, f"cannot be read: {error}"
    except UnicodeDecodeError:
        return None, "is not UTF-8"


def findings(text):
    """(offset, message) of each rejected form in the text."""
    closing, open_at = {}, []
    for parenthesis in PARENTHESIS.finditer(text):
        if parenthesis.group() == "(":
            open_at.append(parenthesis.start())
        elif open_at:
            closing[open_at.pop()] = parenthesis.start()
    access = [match.start() for match in TERMINATE_ACCESS.finditer(text)]
    for call in OPEN_PROCESS.finditer(text):
        start = call.end() - 1
        end = closing.get(start, len(text))
        index = bisect.bisect_left(access, start)
        if index < len(access) and access[index] < end:
            yield call.start(), OPEN_PROCESS_FINDING
    for command in COMMAND.finditer(text):
        yield command.start(), COMMAND_FINDING.format(command.group())


def check_text(name, text):
    """Error lines for one file's text."""
    lines = text.split("\n")
    newlines = [match.start() for match in re.finditer("\n", text)]
    markers, own_line = {}, {}
    for number, line in enumerate(lines, 1):
        marker = MARKER.search(line)
        if marker:
            markers[number] = marker.group(1).strip()
            own_line[number] = line.strip().startswith("//")
    errors, used = [], set()
    for offset, message in findings(text):
        line = bisect.bisect_left(newlines, offset) + 1
        if markers.get(line):
            used.add(line)
        elif markers.get(line - 1) and own_line[line - 1]:
            used.add(line - 1)
        else:
            errors.append((line, message + REMEDY))
    for line, reason in markers.items():
        if not reason:
            errors.append((line, "exemption marker without a reason"))
        elif line not in used:
            errors.append((line, "exemption marker exempts nothing"))
    return [(name, line, message) for line, message in errors]


def check(root):
    errors = []
    names = tracked_rust_files(root)
    for name in names:
        text, problem = read(root, name)
        if problem:
            errors.append((name, 0, problem))
        else:
            errors.extend(check_text(name, text))
    return len(names), [f"{name}:{line}: {message}" if line else f"{name}: {message}"
                        for name, line, message in sorted(errors)]


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--root", type=Path, default=ROOT,
                        help="top of the Git work tree (default: this checkout)")
    args = parser.parse_args()
    try:
        checked, errors = check(args.root.resolve())
    except CheckError as error:
        print(f"Test process handles: {error}", file=sys.stderr)
        return 1
    if errors:
        print("\n".join(errors), file=sys.stderr)
        print(f"Test process handles: FAIL ({len(errors)} findings)", file=sys.stderr)
        return 1
    print(f"Test process handles: OK ({checked} tracked Rust files read)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
