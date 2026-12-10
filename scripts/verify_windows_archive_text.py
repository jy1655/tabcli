#!/usr/bin/env python3
"""Check the text members of a Windows release archive against the release commit.

The Windows archive is packaged from a Git checkout that converts LF to CRLF, so its
LICENSE and THIRD_PARTY_NOTICES.md must equal the blobs at the release commit with every
LF replaced by CRLF. Run from a checkout that contains the commit, with Python 3.9 or newer.
The Release workflow and docs/releasing.md both run this script.
"""

import argparse
import re
import subprocess
import sys
import zipfile

MEMBERS = ("LICENSE", "THIRD_PARTY_NOTICES.md")
# A full commit ID, not a tag or branch name, which could move between checks.
COMMIT_ID = re.compile(r"[0-9a-f]{40}")


def git(*arguments):
    return subprocess.run(
        ["git", *arguments], stdout=subprocess.PIPE, stderr=subprocess.PIPE
    )


def tagged_blob(commit, member):
    result = git("cat-file", "blob", f"{commit}:{member}")
    return result.stdout if result.returncode == 0 else None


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
            blob = tagged_blob(commit, member)
            if blob is None:
                found.append(f"{member}: missing at {commit}")
                continue
            matches = [entry for entry in entries if entry.filename == member]
            if len(matches) != 1:
                found.append(f"{member}: appears {len(matches)} times in the archive")
                continue
            try:
                actual = bundle.read(matches[0])
            except (OSError, zipfile.BadZipFile) as error:
                found.append(f"{member}: cannot be read: {error}")
                continue
            if actual != blob.replace(b"\n", b"\r\n"):
                detail = "; it holds the tagged LF bytes unconverted" if actual == blob else ""
                found.append(
                    f"{member}: differs from {commit}:{member} with LF converted to CRLF{detail}"
                )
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
