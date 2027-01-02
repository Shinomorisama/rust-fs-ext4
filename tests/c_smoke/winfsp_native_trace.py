"""Check the native Windows callback trace against the cold Linux report."""

import json
import sys
from hashlib import sha256
from pathlib import Path


def copy_report(log: Path):
    receipt, = (line for line in log.read_text(encoding="utf-8-sig").splitlines() if line.startswith("{"))
    return json.loads(receipt)


def check(windows: Path, linux: Path, phase: str = "native-copy") -> None:
    observed = copy_report(windows / f"{phase}.log")
    cold = json.loads((linux / f"{phase}.json").read_text())
    source = (windows / f"{phase}-source.bin").read_bytes()
    duplicate = (windows / f"{phase}-duplicate-source.bin").read_bytes()
    assert len(source) == cold["size"] == 5123
    assert sha256(source).hexdigest() == cold["payload_sha256"]
    assert duplicate == bytes(byte ^ 0xFF for byte in source)
    events = [
        dict(field.split("=", 1) for field in line.split())
        for line in (windows / f"{phase}-trace.txt").read_text().splitlines()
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

    if phase == "external-copy":
        client = json.loads((windows / "external-copy-client.json").read_text())
        ready = find("mount_ready", -1, status=ok, pid=str(client["host_pid"]))
        requested = find("release_requested", flush, status=ok, writes="0", flushes="1")
        stopped = find("host_stopped", requested, status=ok)
        assert ready < create and stopped < removed
        assert 0 < client["host_pid"] != client["client_pid"] > 0
        assert client["explicit_release"] and client["drive_removed"]
        assert client["copy_win32"] == 0 and str(client["duplicate_win32"]) == events[refused]["win32"]
        assert (client["alias_inode"], client["size"], client["mtime_ns"]) == (
            cold["alias_inode"], cold["size"], cold["mtime_ns"],
        )
        assert client["source"] == (linux / "source-commit.txt").read_text().strip()
        assert (windows / "exe.sha256").read_text().split() == [client["executable_sha256"], "ext4.exe"]
        assert (windows / "fixture.sha256").read_text().split() == [client["fixture_sha256"], "fixture.img"]
        assert client["released_sha256"] == sha256((linux / "external-copy.img").read_bytes()).hexdigest()
        print("Verified distinct Windows processes, explicit release request, host shutdown and checked finish")


if __name__ == "__main__":
    check(Path(sys.argv[1]), Path(sys.argv[2]), *sys.argv[3:])
