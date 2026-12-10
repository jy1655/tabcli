#!/usr/bin/env python3
"""Check the text members of a Windows release archive against the release commit.

The Windows archive is packaged from a Git checkout that converts LF to CRLF, so its
LICENSE and THIRD_PARTY_NOTICES.md must equal the blobs at the release commit with every
LF replaced by CRLF. Run from a checkout that contains the commit, with Python 3.9 or newer.
The Release workflow and docs/releasing.md both run this script. It checks archives that
workflow built or official release assets; it is not a general scanner for hostile archives.
"""

import argparse
import re
import stat
import subprocess
import sys
import zipfile

MEMBERS = ("LICENSE", "THIRD_PARTY_NOTICES.md")
# A full commit ID, not a tag or branch name, which could move between checks.
COMMIT_ID = re.compile(r"[0-9a-f]{40}")
# MS-DOS attributes of a volume label, directory, device or reparse point (a Windows link).
NOT_A_FILE = 0x08 | 0x10 | 0x40 | 0x400
CHUNK = 1 << 16


def git(*arguments):
    return subprocess.run(
        ["git", *arguments], stdout=subprocess.PIPE, stderr=subprocess.PIPE
    )


def tagged_blob(commit, member):
    result = git("cat-file", "blob", f"{commit}:{member}")
    return result.stdout if result.returncode == 0 else None


def is_regular_file(entry):
    # A Unix mode may leave the file type unset; any type it does set must be a regular file.
    kind = stat.S_IFMT(entry.external_attr >> 16)
    return not entry.external_attr & NOT_A_FILE and kind in (0, stat.S_IFREG)


def same_bytes(stream, expected):
    """Read the member in bounded chunks and compare it with the expected bytes."""
    position = 0
    while True:
        block = stream.read(CHUNK)
        if not block:
            return position == len(expected)
        if block != expected[position:position + len(block)]:
            return False
        position += len(block)


def member_problem(bundle, entries, commit, member):
    blob = tagged_blob(commit, member)
    if blob is None:
        return f"missing at {commit}"
    # The stored name: ZipInfo.filename stops at a NUL byte.
    matches = [entry for entry in entries if entry.orig_filename == member]
    if len(matches) != 1:
        return f"appears {len(matches)} times in the archive"
    entry = matches[0]
    if not is_regular_file(entry):
        return f"is not a regular file (attributes {entry.external_attr:#x})"
    expected = blob.replace(b"\n", b"\r\n")
    differs = f"differs from {commit}:{member} with LF converted to CRLF"
    # A size that fits neither text is rejected before anything is decompressed.
    if entry.file_size not in (len(expected), len(blob)):
        return f"{differs}; it declares {entry.file_size} bytes, not {len(expected)}"
    target = expected if entry.file_size == len(expected) else blob
    try:
        with bundle.open(entry) as stream:
            same = same_bytes(stream, target)
    except Exception as error:  # Encrypted, unsupported or damaged: this member is unreadable.
        return f"cannot be read: {type(error).__name__}: {error}"
    if not same:
        return differs
    if target is not expected:
        return f"{differs}; it holds the tagged LF bytes unconverted"
    return None


def problems(commit, archive, members):
    """Return one message per text member that does not hold the expected bytes."""
    resolved = git("rev-parse", "--verify", "--quiet", f"{commit}^{{commit}}")
    if resolved.returncode != 0 or resolved.stdout.decode("ascii", "replace").strip() != commit:
        return [f"{commit} is not a commit in this repository"]
    try:
        bundle = zipfile.ZipFile(archive)
    except (OSError, zipfile.BadZipFile) as error:
        return [f"cannot read {archive}: {error}"]
    found = []
    with bundle:
        entries = bundle.infolist()
        for member in members:
            problem = member_problem(bundle, entries, commit, member)
            if problem:
                found.append(f"{member}: {problem}")
    return found


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("commit", help="full ID of the release commit")
    parser.add_argument("archive", help="path of the Windows release ZIP")
    parser.add_argument(
        "members", nargs="*", metavar="member",
        help="text members to check (default: %s); archives before 0.2.0 hold only LICENSE"
        % " ".join(MEMBERS),
    )
    arguments = parser.parse_args(argv)
    if not COMMIT_ID.fullmatch(arguments.commit):
        parser.error(f"commit must be a full lowercase commit ID: {arguments.commit!r}")
    members = arguments.members or list(MEMBERS)
    if not set(members) <= set(MEMBERS) or len(set(members)) != len(members):
        parser.error(f"members must be distinct names from: {' '.join(MEMBERS)}")
    found = problems(arguments.commit, arguments.archive, members)
    for problem in found:
        print(f"{arguments.archive}: {problem}", file=sys.stderr)
    if found:
        return 1
    print(
        f"{arguments.archive}: text members match {arguments.commit} "
        f"with LF converted to CRLF: {', '.join(members)}"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
