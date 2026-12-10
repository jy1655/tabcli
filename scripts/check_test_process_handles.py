#!/usr/bin/env python3
"""Reject Rust code that opens a process by its PID in order to end it.

Windows gives a PID to another process once the last handle to the process that had it is
closed, so code that ends a process it opened by PID can end an unrelated process. A test ends
only a process it holds by a handle from where it created the process: the handle of a
`std::process::Child`, or one duplicated from it.

The check reads every tracked `.rs` file (`git ls-files`) as plain text, test and production
code alike, and reports the file and line where each of these starts:

- a call spelled `OpenProcess(` whose argument text, up to the matching parenthesis and across
  lines, names `PROCESS_TERMINATE` or `PROCESS_ALL_ACCESS`;
- `taskkill` or `stop-process` anywhere in a file, in any case, comments and markers included:
  both end processes by PID or by image name, and no marker exempts them.

An `OpenProcess(` finding is exempted by the comment `// allow-end-by-pid: <reason>`: alone on
the line directly above it (only indentation before it), or ending the line where the finding
starts, after the finding. A marker starts at the first `// allow-end-by-pid:` on its line, and
the rest of the line is its reason. A marker without a reason fails the check, and so does a
marker that exempts nothing. The reason must be true: it names the identity check the line
relies on or, where there is none yet, the issue that tracks one.

The check also fails when the root is not the top of a Git work tree, Git fails, no `.rs` file
is tracked, or a tracked `.rs` path is a symbolic link in the Git index or in the work tree, lies
under one, is not a regular file, cannot be read or is not UTF-8. Git runs without the variables
that select another repository or index, so a run from a Git hook reads this work tree's own.

It does not see:

- an access mask held in a variable or a constant, passed through another function such as
  `open_observed_process(pid, PROCESS_TERMINATE)`, or written as a number;
- `OpenProcess` under another spelling or name (`OpenProcess::<>(`, an alias, a function value,
  `NtOpenProcess`), or the end of its argument text when a parenthesis inside a string or a
  comment unbalances it;
- marker text inside a string, which counts as a marker comment to the end of its line: after an
  `OpenProcess(` finding on that line it exempts the finding;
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
MARKER = re.compile(r"//[ \t]*allow-end-by-pid:")
# The variables with which Git would read another repository, index or object store.
REPOSITORY_VARIABLES = {"GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY",
                        "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_COMMON_DIR", "GIT_NAMESPACE",
                        "GIT_PREFIX"}
SYMBOLIC_LINK_MODE = "120000"
OPEN_PROCESS_FINDING = ("opens a process by PID with the right to end it "
                        "(`OpenProcess` with `PROCESS_TERMINATE` or `PROCESS_ALL_ACCESS`)")
COMMAND_FINDING = ("ends a process by PID or name (`{}`); end it through a handle from its "
                   "creation (no marker exempts this name)")
REMEDY = ("; end it through a handle from its creation, or mark the line with "
          "`// allow-end-by-pid: <reason>`")


class CheckError(Exception):
    pass


def git_environment():
    """This process's environment without the variables that select another repository."""
    return {name: value for name, value in os.environ.items()
            if name.upper() not in REPOSITORY_VARIABLES}


def git(root, *arguments):
    return subprocess.run(["git", *arguments], cwd=root, env=git_environment(), check=True,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE).stdout


def tracked_rust_files(root):
    """Each tracked `.rs` path of the work tree whose top is `root`, with its index mode."""
    if not root.is_dir():
        raise CheckError(f"{root} is not a directory")
    try:
        top = git(root, "rev-parse", "--show-toplevel").decode("utf-8").removesuffix("\n")
        listing = git(root, "ls-files", "--stage", "-z", "--", "*.rs").decode("utf-8")
        same = os.path.samefile(top, root)
    except subprocess.CalledProcessError as error:
        detail = error.stderr.decode("utf-8", "replace").strip()
        raise CheckError(f"git failed in {root}: {detail or error}") from error
    except (OSError, UnicodeDecodeError) as error:
        raise CheckError(f"cannot list the tracked files of {root}: {error}") from error
    if not same:
        raise CheckError(f"{root} is not the top of a Git work tree")
    modes = {}
    for entry in filter(None, listing.split("\0")):
        stage, name = entry.split("\t", 1)
        modes.setdefault(name, set()).add(stage.split(" ", 1)[0])
    if not modes:
        raise CheckError(f"no tracked .rs file in {root}")
    return sorted(modes.items())


def read(root, name, modes):
    """The text of a tracked file, or the reason it cannot be read as one."""
    if SYMBOLIC_LINK_MODE in modes:
        return None, "is a symbolic link in the Git index"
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
    """(offset, message, whether a marker can exempt it) of each rejected form in the text."""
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
            yield call.start(), OPEN_PROCESS_FINDING + REMEDY, True
    for command in COMMAND.finditer(text):
        yield command.start(), COMMAND_FINDING.format(command.group()), False


def markers(lines):
    """Line number to (column, reason, alone) of the marker comment on that line: it starts at
    the line's first marker prefix, and the rest of the line is its reason."""
    found = {}
    for number, line in enumerate(lines, 1):
        marker = MARKER.search(line)
        if marker:
            found[number] = (marker.start(), line[marker.end():].strip(),
                             not line[:marker.start()].strip())
    return found


def check_text(name, text):
    """Error lines for one file's text."""
    lines = text.split("\n")
    starts = [0] + [match.end() for match in re.finditer("\n", text)]
    marked = markers(lines)
    errors, used = [], set()
    for offset, message, exemptible in findings(text):
        line = bisect.bisect_right(starts, offset)
        column = offset - starts[line - 1]
        here, above = marked.get(line), marked.get(line - 1)
        if exemptible and here and here[1] and column < here[0]:
            used.add(line)
        elif exemptible and above and above[1] and above[2]:
            used.add(line - 1)
        else:
            errors.append((line, message))
    for line, (_, reason, _) in marked.items():
        if not reason:
            errors.append((line, "exemption marker without a reason"))
        elif line not in used:
            errors.append((line, "exemption marker exempts nothing"))
    return [(name, line, message) for line, message in errors]


def check(root):
    errors = []
    tracked = tracked_rust_files(root)
    for name, modes in tracked:
        text, problem = read(root, name, modes)
        if problem:
            errors.append((name, 0, problem))
        else:
            errors.extend(check_text(name, text))
    return len(tracked), [f"{name}:{line}: {message}" if line else f"{name}: {message}"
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
