"""Check the native Windows callback trace against the cold Linux report."""

import json
import sys
from hashlib import sha256
from pathlib import Path


def check(windows: Path, linux: Path) -> None:
    observed = json.loads((windows / "native-copy.log").read_text(encoding="utf-8-sig"))
    cold = json.loads((linux / "native-copy.json").read_text())
    source = (windows / "native-copy-source.bin").read_bytes()
    duplicate = (windows / "native-copy-duplicate-source.bin").read_bytes()
    assert len(source) == cold["size"] == 5123
    assert sha256(source).hexdigest() == cold["payload_sha256"]
    assert duplicate == bytes(byte ^ 0xFF for byte in source)
    events = [
        dict(field.split("=", 1) for field in line.split())
        for line in (windows / "native-copy-trace.txt").read_text().splitlines()
    ]
    identity = {"inode": str(observed["inode"]), "generation": str(observed["generation"])}
    ok = "0x00000000"

    def find(operation, after, **fields):
        for index in range(after + 1, len(events)):
            row = events[index]
            if row["op"] == operation and all(row.get(key) == value for key, value in fields.items()):
                return index
        raise AssertionError(f"Missing {operation} after event {after}: {fields}")

    create = find("create", -1, status=ok, allocation="0", **identity)
    resize = find("resize", create, status=ok, size="5123", allocation="false", **identity)
    write = find(
        "write", resize, status=ok, offset="0", requested="5123", written="5123",
        append="false", constrained="false", **identity
    )
    timestamp = find("timestamp", write, status=ok, mtime="133444737234567891", atime="0", **identity)
    copied = find("CopyFileW", timestamp, win32="0")
    attempt = find("duplicate_begin", copied, destination="copy-probe.bin", fail_if_exists="true")
    refused = find("duplicate_end", attempt, writes="0", flushes="0", failed_flushes="0")
    assert events[refused]["win32"] in ("80", "183")
    assert not any(
        row["op"] in ("create", "resize", "write", "timestamp", "flush") and row.get("status") == ok
        for row in events[attempt + 1:refused]
    )
    alias = find("open", refused, status=ok, alias="true", **identity)
    flush = find("flush", alias, status=ok, file="true", **identity)
    removed = find("drive_removed", flush, status=ok)
    assert find("close", timestamp, status="void", **identity) < removed
    find("finish", removed, status=ok)
    for operation in ("create", "resize", "write"):
        assert sum(row["op"] == operation and row.get("status") == ok for row in events) == 1
    print("Verified native CopyFileW callback order, bound inode generation, source payload and clean release")
    print(f"Verified CopyFileW alias duplicate refusal with Win32 {events[refused]['win32']} and zero device writes or flushes")


if __name__ == "__main__":
    check(Path(sys.argv[1]), Path(sys.argv[2]))
