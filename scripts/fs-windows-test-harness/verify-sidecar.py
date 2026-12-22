#!/usr/bin/env python3
"""verify-sidecar.py SIDECAR -- the --scratch-sidecar JSON records exactly the
changes erofs-sidecar-dismount.ps1 makes, and nothing else.

The expected bytes are written out here, not read back from the driver:
test.txt's first line is the one scripts/build-fixtures.sh gives mkfs.erofs.
"""
import json
import sys
import time

FILE, DIR = 0o100644, 0o040755
EXPECTED = {
    "/created.txt": ("Created", FILE, b"created through the mount\n"),
    "/newdir": ("CreatedDir", DIR, None),
    "/newdir/inner.bin": ("Created", FILE, b"\x00\xff\n\r"),
    "/subdir/nested.txt": ("Deleted", None, None),
    "/test.txt": ("Modified", FILE, b"hello from erofs\nappended\n"),
}


def problems(snapshot):
    paths = [path for path, _ in snapshot]
    if paths != sorted(EXPECTED):
        yield f"paths are {paths}, want {sorted(EXPECTED)}"
    for path, entry in snapshot:
        if path not in EXPECTED:
            continue
        kind, mode, content = EXPECTED[path]
        if kind == "Deleted":
            if entry != "Deleted":
                yield f"{path}: {entry!r}, want 'Deleted'"
            continue
        if not isinstance(entry, dict) or list(entry) != [kind]:
            yield f"{path}: {entry!r}, want {kind}"
            continue
        body = entry[kind]
        fields = {"mode", "mtime"} | ({"content"} if content is not None else set())
        if set(body) != fields:
            yield f"{path}: fields {sorted(body)}, want {sorted(fields)}"
            continue
        if body["mode"] != mode:
            yield f"{path}: mode {body['mode']:o}, want {mode:o}"
        if content is not None and body["content"] != list(content):
            yield f"{path}: content {body['content']}, want {list(content)}"
        # Written by this run: a day allows for a VM whose clock is off.
        if abs(time.time() - body["mtime"]) > 86400:
            yield f"{path}: mtime {body['mtime']} is not the time of the change"


def main():
    if len(sys.argv) != 2:
        sys.exit("verify-sidecar.py: usage: verify-sidecar.py SIDECAR")
    with open(sys.argv[1], encoding="utf-8") as f:
        snapshot = json.load(f)
    found = list(problems(snapshot))
    for problem in found:
        print(f"verify-sidecar.py: {problem}", file=sys.stderr)
    if found:
        sys.exit(1)
    print(f"ok {sys.argv[1]}: {len(snapshot)} changes")


if __name__ == "__main__":
    main()
