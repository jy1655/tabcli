#!/usr/bin/env python3
"""Reject test code that opens a process by its PID in order to end it.

Windows gives a PID to another process once the last handle to the process that had it is
closed, so a test that ends a process it opened by PID can end an unrelated process. A test
ends only a process it holds by a handle from where it created the process: the handle of a
`std::process::Child`, or one duplicated from it.

The check rejects these forms in test code and reports the file and line of each:

- a call to `OpenProcess` whose arguments name `PROCESS_TERMINATE` or `PROCESS_ALL_ACCESS`
  (the line of `OpenProcess`);
- a string literal that names `taskkill` or `Stop-Process`, in any case: both end processes
  by PID or by image name.

Test code is what only a test build compiles. Every `.rs` file under `tests/` is test code.
In `src/`, module declarations are followed from `src/lib.rs` and `src/main.rs`, through
`#[path]` as `tests/process_env_policy.rs` follows them. Test code there is each item or
module under `#[test]` or under a `#[cfg]` that requires `test` (`test` itself, `all` with
such a member, or `any` whose members all require it), with the files of those modules and
their submodules. A file's name confers nothing. A module declaration that resolves to no
file fails the check, so that no module goes unread.

A line that needs a rejected form for a stated reason is exempted in place by a line comment
that starts with `allow-end-by-pid:` followed by the reason, on that line or among the comment
lines directly above it. A marker without a reason fails the check, and so does a marker that
exempts nothing.

The check does not see:

- an access mask held in a variable or constant or written as a number, or `OpenProcess`
  reached through an alias or used as a function value;
- a PID passed to a function outside test code that opens the process and ends it, such as
  a production close path that a test calls;
- other ways to end a process by PID or name: `NtOpenProcess`, .NET
  `Process.GetProcessById(..).Kill()`, the PowerShell aliases `kill` and `spps`, `wmic`, a
  CIM `Terminate` call, or a command name assembled at run time;
- `kill(2)` by PID on macOS and Linux;
- files other than Rust sources, and Rust files that no module declaration reaches;
- the rest of a `#[cfg(test)]` statement, expression or field after its first block, or after
  a comma outside brackets: the check takes either as its end, and reads what follows as
  production code.
"""

import argparse
import bisect
import os
from pathlib import Path
import re
import sys

ROOT = Path(__file__).resolve().parents[1]
CRATE_ROOTS = ("src/lib.rs", "src/main.rs")

TOKEN = re.compile(r"""
    (?P<line>//[^\n]*)
  | (?P<block>/\*)
  | (?P<raw>(?<![A-Za-z0-9_])(?:br|cr|r)(?P<hashes>\#*)")
  | (?P<string>(?:(?<![A-Za-z0-9_])[bc])?")
  | (?P<char>(?:(?<![A-Za-z0-9_])b)?'
        (?:\\(?:u\{[0-9A-Fa-f_]{1,8}\}|x[0-9A-Fa-f]{2}|.)|[^\\'\n\r])')
""", re.VERBOSE)
STRING_REST = re.compile(r'[^"\\]*(?:\\.[^"\\]*)*"', re.DOTALL)
BLOCK_PART = re.compile(r"/\*|\*/")
NOT_NEWLINE = re.compile(r"[^\n]")
BRACKET = re.compile(r"[()\[\]{}]")
DELIMITER = re.compile(r"[()\[\]{};,]")
SPACE = re.compile(r"\s*")
WORD = re.compile(r"[A-Za-z_][A-Za-z0-9_]*")
ATTRIBUTE = re.compile(r"#\s*(!?)\s*\[")
OUTER_ATTRIBUTE = re.compile(r"#\s*\[")
CFG = re.compile(r"\s*cfg\s*\((.*)\)\s*", re.DOTALL)
CFG_TOKEN = re.compile(r"[A-Za-z_][A-Za-z0-9_]*|[(),=]")
PATH_ATTRIBUTE = re.compile(r'\s*path\s*=\s*"([^"]*)"\s*')
MODULE = re.compile(r"\bmod\s+(?:r#)?([A-Za-z_][A-Za-z0-9_]*)\s*([;{])")
VISIBILITY = re.compile(r"\bpub\s*(?:\([^()]*\))?\s*$")
MARKER = re.compile(r"//[/!]?\s*allow-end-by-pid:(.*)")
OPEN_PROCESS = re.compile(r"\bOpenProcess\s*\(")
TERMINATE_ACCESS = re.compile(r"\bPROCESS_(?:TERMINATE|ALL_ACCESS)\b")
COMMAND = re.compile(r"\b(?:taskkill|stop-process)\b", re.IGNORECASE)
# Items whose header can hold commas outside brackets (generic parameters, a typed `let`).
ITEM_KEYWORDS = {"pub", "fn", "mod", "impl", "struct", "enum", "union", "trait", "type",
                 "const", "static", "use", "extern", "let", "unsafe", "async", "macro_rules"}
OPEN_PROCESS_FINDING = ("test code opens a process by PID with the right to end it "
                        "(`OpenProcess` with `PROCESS_TERMINATE` or `PROCESS_ALL_ACCESS`)")
COMMAND_FINDING = "test code ends a process by PID or name (`{}`)"
REMEDY = ("; end it through the handle from its creation, or exempt the line with "
          "`// allow-end-by-pid: <reason>`")


def blank(text):
    return NOT_NEWLINE.sub(" ", text)


def block_end(text, start):
    depth, position = 0, start
    while True:
        part = BLOCK_PART.search(text, position)
        if part is None:
            return len(text)
        depth += 1 if part.group() == "/*" else -1
        position = part.end()
        if depth == 0:
            return position


def split(text):
    """Code and literal views of Rust source with the offsets of the text, and line comments.

    The code view blanks comments and literals; the literal view keeps only literals.
    """
    code, literals, comments = [], [], []
    position = 0
    while True:
        token = TOKEN.search(text, position)
        if token is None:
            break
        start, literal = token.start(), True
        if token.group("line") is not None:
            end, literal = token.end(), False
            comments.append((start, token.group("line")))
        elif token.group("block") is not None:
            end, literal = block_end(text, start), False
        elif token.group("raw") is not None:
            hashes = token.group("hashes")
            close = text.find('"' + hashes, token.end())
            end = len(text) if close < 0 else close + 1 + len(hashes)
        elif token.group("string") is not None:
            rest = STRING_REST.match(text, token.end())
            end = len(text) if rest is None else rest.end()
        else:
            end = token.end()
        gap, piece = text[position:start], text[start:end]
        code += [gap, blank(piece)]
        literals += [blank(gap), piece if literal else blank(piece)]
        position = end
    code.append(text[position:])
    literals.append(blank(text[position:]))
    return "".join(code), "".join(literals), comments


def requires_test(predicate):
    """Whether a `cfg` predicate holds only in a test build, as tests/process_env_policy.rs decides."""
    tokens = CFG_TOKEN.findall(predicate)

    def parse(index):
        name = tokens[index]
        index += 1
        if index < len(tokens) and tokens[index] == "=":
            return False, index + 1  # A `key = "value"` option; its string is blanked.
        if index < len(tokens) and tokens[index] == "(":
            index += 1
            members = []
            while index < len(tokens) and tokens[index] != ")":
                member, index = parse(index)
                members.append(member)
                if index < len(tokens) and tokens[index] == ",":
                    index += 1
            index += 1
            if name == "all":
                return any(members), index
            if name == "any":
                return bool(members) and all(members), index
            return False, index
        return name == "test", index

    try:
        return bool(tokens) and parse(0)[0]
    except IndexError:
        return False


def test_attribute(content):
    if content.strip() == "test":
        return True
    cfg = CFG.fullmatch(content)
    return cfg is not None and requires_test(cfg.group(1))


class Module:
    def __init__(self, offset, name, path, body):
        self.offset, self.name, self.path, self.body = offset, name, path, body


class Source:
    def __init__(self, text):
        self.text = text
        self.code, self.literals, comments = split(text)
        self.newlines = [match.start() for match in re.finditer("\n", text)]
        self.comments = {self.line(offset): comment for offset, comment in comments}
        self.code_lines = self.code.split("\n")
        self.close_of = {}
        stack = []
        for bracket in BRACKET.finditer(self.code):
            if bracket.group() in "([{":
                stack.append(bracket.start())
            elif stack:
                self.close_of[stack.pop()] = bracket.start()
        self.regions = []
        self.attributes_at = {}
        for attribute in ATTRIBUTE.finditer(self.code):
            opening = attribute.end() - 1
            close = self.close_of.get(opening)
            if close is None:
                continue
            if not attribute.group(1):
                self.attributes_at.setdefault(self.item_start(close + 1), []).append(
                    self.text[opening + 1:close])
            if test_attribute(self.code[opening + 1:close]):
                if attribute.group(1):
                    self.regions.append(self.enclosing(attribute.start()))
                else:
                    self.regions.append((attribute.start(), self.item_end(close + 1)))

    def line(self, offset):
        return bisect.bisect_left(self.newlines, offset) + 1

    def in_test(self, offset):
        return any(start <= offset < end for start, end in self.regions)

    def item_start(self, position):
        """The first offset after `position` that is neither space nor an outer attribute."""
        while True:
            position = SPACE.match(self.code, position).end()
            attribute = OUTER_ATTRIBUTE.match(self.code, position)
            close = attribute and self.close_of.get(attribute.end() - 1)
            if close is None:
                return position
            position = close + 1

    def item_end(self, position):
        """The end of the item, statement, expression or field that starts at `position`."""
        position = self.item_start(position)
        word = WORD.match(self.code, position)
        item = word is not None and word.group() in ITEM_KEYWORDS
        while True:
            delimiter = DELIMITER.search(self.code, position)
            if delimiter is None:
                return len(self.code)
            character, at = delimiter.group(), delimiter.start()
            if character in "([":
                position = self.close_of.get(at, len(self.code)) + 1
            elif character == "{":
                return self.close_of.get(at, len(self.code)) + 1
            elif character == ";":
                return at + 1
            elif character in ")]}" or not item:
                return at  # The enclosing group closes, or a comma ends a field or an arm.
            else:
                position = at + 1

    def enclosing(self, offset):
        start, end = 0, len(self.code)
        for opening, close in self.close_of.items():
            if self.code[opening] == "{" and start < opening < offset < close:
                start, end = opening, close
        return start, end

    def modules(self):
        for module in MODULE.finditer(self.code):
            visibility = VISIBILITY.search(self.code, max(0, module.start() - 100),
                                           module.start())
            start = module.start() if visibility is None else visibility.start()
            path = None
            for attribute in self.attributes_at.get(start, []):
                explicit = PATH_ATTRIBUTE.fullmatch(attribute)
                if explicit:
                    path = explicit.group(1)
            body = None
            if module.group(2) == "{":
                opening = module.end() - 1
                body = (opening, self.close_of.get(opening, len(self.code)))
            yield Module(module.start(), module.group(1), path, body)

    def external_modules(self, file):
        """Each `mod name;` declaration with the file it names, resolved as rustc does."""
        modules = list(self.modules())
        inline = [module for module in modules if module.body is not None]
        parent = file.parent
        own = parent if file.name in ("main.rs", "lib.rs", "mod.rs") else parent / file.stem
        for module in modules:
            if module.body is not None:
                continue
            module_directory, path_directory = own, parent
            for outer in sorted((outer for outer in inline
                                 if outer.body[0] < module.offset < outer.body[1]),
                                key=lambda outer: outer.body[0]):
                directory = (path_directory / outer.path if outer.path
                             else module_directory / outer.name)
                module_directory = path_directory = directory
            if module.path:
                target = path_directory / module.path
            else:
                target = module_directory / (module.name + ".rs")
                if not target.is_file():
                    target = module_directory / module.name / "mod.rs"
            yield module, Path(os.path.normpath(target))

    def findings(self):
        for call in OPEN_PROCESS.finditer(self.code):
            opening = call.end() - 1
            close = self.close_of.get(opening, len(self.code))
            if TERMINATE_ACCESS.search(self.code, opening, close):
                yield call.start(), OPEN_PROCESS_FINDING
        for command in COMMAND.finditer(self.literals):
            yield command.start(), COMMAND_FINDING.format(command.group())

    def markers(self):
        markers = {}
        for line, comment in self.comments.items():
            marker = MARKER.match(comment)
            if marker:
                markers[line] = marker.group(1).strip()
        return markers

    def exemption(self, line, markers):
        """The line of the marker that exempts `line`, if there is one."""
        candidate = line
        while True:
            if markers.get(candidate):
                return candidate
            candidate -= 1
            if (candidate < 1 or candidate not in self.comments
                    or self.code_lines[candidate - 1].strip()):
                return None


def relative(root, path):
    return path.relative_to(root).as_posix()


def check(root):
    sources, test_files, errors = {}, {}, []

    def load(path):
        if path not in sources:
            sources[path] = Source(path.read_text(encoding="utf-8"))
        return sources[path]

    tests = root / "tests"
    for path in sorted(tests.rglob("*.rs")) if tests.is_dir() else []:
        test_files[Path(os.path.normpath(path))] = True
    pending = [(Path(os.path.normpath(root / name)), False)
               for name in CRATE_ROOTS if (root / name).is_file()]
    while pending:
        path, test = pending.pop()
        if path in test_files and (not test_files[path] or test):
            continue
        test_files[path] = test
        source = load(path)
        for module, target in source.external_modules(path):
            if not target.is_file():
                errors.append((relative(root, path), source.line(module.offset),
                               f"module `{module.name}` resolves to no file"))
                continue
            pending.append((target, test or source.in_test(module.offset)))

    checked = 0
    for path, whole in sorted(test_files.items()):
        source = load(path)
        name = relative(root, path)
        in_test = (lambda offset: True) if whole else source.in_test
        if whole or source.regions:
            checked += 1
        markers = source.markers()
        used = set()
        for offset, finding in source.findings():
            if not in_test(offset):
                continue
            line = source.line(offset)
            marker = source.exemption(line, markers)
            if marker is None:
                errors.append((name, line, finding + REMEDY))
            else:
                used.add(marker)
        for line, reason in markers.items():
            if not reason:
                errors.append((name, line, "exemption marker without a reason"))
            elif line not in used:
                errors.append((name, line, "exemption marker exempts nothing"))
    return checked, [f"{name}:{line}: {message}" for name, line, message in sorted(errors)]


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--root", type=Path, default=ROOT,
                        help="repository root (default: this checkout)")
    args = parser.parse_args()
    try:
        checked, errors = check(args.root.resolve())
    except (OSError, UnicodeError, ValueError) as error:
        print(f"Test process handles: {error}", file=sys.stderr)
        return 1
    if errors:
        print("\n".join(errors), file=sys.stderr)
        print(f"Test process handles: FAIL ({len(errors)} findings)", file=sys.stderr)
        return 1
    print(f"Test process handles: OK ({checked} files with test code checked)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
