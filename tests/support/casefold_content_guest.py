"""Record a Linux write and cold readback in the harness guest."""
import errno
import hashlib
import json
import os
import stat
import sys

sys.dont_write_bytecode = True
sys.path.insert(0, "/repo/tests")
from casefold_behavior_guest import flags, outcome

assert os.environ.get("FLTH_GUEST") == "1"
parent = os.fsencode(os.environ["MNT"]) + b"/fold_small"
stored = parent + b"/Copy-Probe.bin"
alias = parent + b"/copy-probe.bin"
names = [b"Caf\xc3\xa9", b"Copy-Probe.bin", b"ReadMe"]
full_payload = bytes((i * 29 + 7) % 256 for i in range(5123))
payload = full_payload[:4096]
mtime_ns = 1_700_000_123_456_789_100
edited_tail = bytes(byte ^ 0xFF for byte in full_payload[4096:])
edited_mtime_ns = mtime_ns + 1_000_000_000


def create_empty(path):
    with open(path, "xb"):
        pass


def set_mtime(fd):
    before = os.fstat(fd)
    assert before.st_mtime_ns != mtime_ns
    os.utime(fd, ns=(before.st_atime_ns, mtime_ns))
    os.fsync(fd)
    after = os.fstat(fd)
    assert (after.st_atime_ns, after.st_mtime_ns) == (before.st_atime_ns, mtime_ns)
    return before.st_atime_ns


def file_report(stream, expected):
    actual = stream.read()
    entry = os.fstat(stream.fileno())
    assert stat.S_ISREG(entry.st_mode) and entry.st_size == len(expected)
    assert actual == expected
    return {"inode": entry.st_ino, "size": entry.st_size,
            "payload_sha256": hashlib.sha256(actual).hexdigest()}


phase, = sys.argv[1:]
if phase == "add-empty-inodes":
    ordinary = os.fsencode(os.environ["MNT"]) + b"/ordinary"
    before = os.stat(ordinary)
    free = os.statvfs(ordinary)
    for index in range(224):
        create_empty(ordinary + f"/occ-{index:04d}".encode())
    after = os.stat(ordinary)
    occupied = os.statvfs(ordinary)
    assert (before.st_size, before.st_blocks) == (after.st_size, after.st_blocks)
    assert free.f_bfree == occupied.f_bfree
    assert free.f_ffree - occupied.f_ffree == 224
    print(json.dumps({"extra_inodes": 224, "extra_blocks": 0}))
elif phase in ("create", "create-grow", "create-grow-write", "create-grow-write-mtime"):
    assert sorted(os.listdir(parent)) == [names[0], names[2]]
    with open(stored, "xb") as stream:
        assert outcome(lambda: create_empty(alias)) == errno.EEXIST
        if phase != "create":
            fd = stream.fileno()
            before = os.fstat(fd)
            assert (before.st_size, before.st_blocks) == (0, 0)
            os.ftruncate(fd, 5123)
            os.fsync(fd)
            after = os.fstat(fd)
            assert (after.st_ino, after.st_size, after.st_blocks) == (before.st_ino, 5123, 0)
            if phase in ("create-grow-write", "create-grow-write-mtime"):
                assert os.pwrite(fd, full_payload, 0) == len(full_payload)
                os.fsync(fd)
                written = os.fstat(fd)
                assert (written.st_ino, written.st_size, written.st_blocks) == (before.st_ino, 5123, 16)
                if phase == "create-grow-write-mtime":
                    print(json.dumps({"atime_ns": set_mtime(fd)}))
elif phase in ("write", "write-full"):
    data, initial_size = (full_payload, 5123) if phase == "write-full" else (payload, 0)
    with open(alias, "r+b", buffering=0) as stream:
        assert os.fstat(stream.fileno()).st_size == initial_size
        assert os.pwrite(stream.fileno(), data, 0) == len(data)
        os.fsync(stream.fileno())
elif phase == "grow":
    with open(alias, "r+b", buffering=0) as stream:
        assert os.fstat(stream.fileno()).st_size == 0
        os.ftruncate(stream.fileno(), 5123)
        os.fsync(stream.fileno())
elif phase == "set-mtime":
    with open(alias, "rb") as stream:
        set_mtime(stream.fileno())
elif phase == "edit-ordinary-partition":
    path = os.path.join(os.environ["MNT"], "ordinary-write.bin")
    with open(path, "r+b", buffering=0) as stream:
        before = file_report(stream, full_payload)
        assert os.pwrite(stream.fileno(), edited_tail, len(payload)) == len(edited_tail)
        os.fsync(stream.fileno())
        stream.seek(0)
        after = file_report(stream, payload + edited_tail)
    assert before["inode"] == after["inode"]
    print(json.dumps({"before": before, "after": after}, sort_keys=True))
elif phase in ("ordinary-partition-write", "ordinary-partition-edited"):
    root = os.environ["MNT"]
    listed = sorted(os.listdir(root))
    assert listed == ["lost+found", "ordinary-marker.txt", "ordinary-write.bin"]
    files = {}
    for name, expected in [
        ("ordinary-marker.txt", b"Ordinary GPT partition one\n"),
        ("ordinary-write.bin", full_payload if phase == "ordinary-partition-write" else payload + edited_tail),
    ]:
        with open(os.path.join(root, name), "rb") as stream:
            files[name] = file_report(stream, expected)
    print(json.dumps({"files": files, "names": listed}, sort_keys=True))
elif phase == "ordinary-siblings":
    directory = os.fsencode(os.environ["MNT"]) + b"/ordinary"
    files = {}
    for name, expected in [
        (b"ReadMe", b"ordinary mixed case\n"),
        (b"README", b"ordinary uppercase\n"),
    ]:
        with open(directory + b"/" + name, "rb") as stream:
            actual = stream.read()
            entry = os.fstat(stream.fileno())
        assert stat.S_ISREG(entry.st_mode) and entry.st_size == len(expected)
        assert actual == expected
        files[name.decode()] = {
            "inode": entry.st_ino,
            "size": entry.st_size,
            "payload_sha256": hashlib.sha256(actual).hexdigest(),
        }
    assert files["ReadMe"]["inode"] != files["README"]["inode"]
    listed = sorted(os.listdir(directory))
    assert listed == [b"README", b"ReadMe"]
    assert "F" not in flags(directory)
    assert outcome(lambda: os.stat(directory + b"/readme")) == errno.ENOENT
    print(json.dumps({
        "parent": "ordinary",
        "opened_before_listing": list(files),
        "names": [name.decode() for name in listed],
        "files": files,
        "lowercase_absent": True,
    }, sort_keys=True))
elif phase in ("unicode-alias", "unicode-alias-indexed"):
    indexed = phase == "unicode-alias-indexed"
    expected_names = names
    if indexed:
        parent = os.fsencode(os.environ["MNT"]) + b"/fold_indexed"
        expected_names = sorted([b"Caf\xc3\xa9", b"ReadMe"] + [
            f"File_{number:04d}_casefold_payload.txt".encode() for number in range(1000)
        ])
    unicode_alias = b"CAFE\xcc\x81"
    unicode_stored = b"Caf\xc3\xa9"
    with open(parent + b"/" + unicode_alias, "rb") as stream:
        actual = stream.read()
        through_alias = os.fstat(stream.fileno())
    with open(parent + b"/" + unicode_stored, "rb") as stream:
        exact = os.fstat(stream.fileno())
        assert stream.read() == actual == b"casefold composed Unicode payload\n"
    assert stat.S_ISREG(exact.st_mode) and exact.st_nlink == 1
    assert through_alias.st_ino == exact.st_ino
    assert through_alias.st_size == exact.st_size == len(actual)
    listed = sorted(os.listdir(parent))
    assert listed == expected_names
    assert outcome(lambda: os.stat(parent + b"/CAFE")) == errno.ENOENT
    report = {
        "alias_opened_first": unicode_alias.decode(),
        "stored_name": unicode_stored.decode(),
        "names": [name.decode() for name in listed],
        "inode": exact.st_ino,
        "alias_inode": through_alias.st_ino,
        "size": exact.st_size,
        "payload_sha256": hashlib.sha256(actual).hexdigest(),
        "unaccented_absent": True,
    }
    if indexed:
        attributes = flags(parent)
        directory = os.stat(parent)
        assert "F" in attributes and "I" in attributes and directory.st_size > 4096
        report.update(parent="fold_indexed", directory_indexed=True)
    print(json.dumps(report, sort_keys=True))
elif phase == "edit-native-copy":
    with open(alias, "r+b", opener=lambda path, flags: os.open(path, flags | os.O_NOATIME)) as stream:
        fd = stream.fileno()
        before = os.fstat(fd)
        assert before.st_mtime_ns == mtime_ns
        assert os.pread(fd, len(full_payload) + 1, 0) == full_payload
        assert os.pwrite(fd, edited_tail, 4096) == len(edited_tail)
        os.utime(fd, ns=(before.st_atime_ns, edited_mtime_ns))
        os.fsync(fd)
        after = os.fstat(fd)
        assert (after.st_ino, after.st_size, after.st_blocks) == (before.st_ino, before.st_size, before.st_blocks)
        assert (after.st_atime_ns, after.st_mtime_ns) == (before.st_atime_ns, edited_mtime_ns)
else:
    content_phase = "full-content" if phase in ("timestamp-input", "timestamp", "copy-timestamp") else phase
    expected, sectors, allocated = {
        "empty": (b"", 0, 0),
        "content": (payload, 8, 1),
        "grown": (bytes(5123), 0, 0),
        "full-content": (full_payload, 16, 2),
        "linux-edited-copy": (payload + edited_tail, 16, 2),
    }[content_phase]
    # Open the alias first, before enumerating the directory or opening its stored name.
    with open(alias, "rb") as stream:
        actual = stream.read()
        through_alias = os.fstat(stream.fileno())
    with open(stored, "rb") as stream:
        exact = os.fstat(stream.fileno())
        assert stream.read() == actual == expected
    assert stat.S_ISREG(exact.st_mode)
    assert exact.st_ino == through_alias.st_ino
    assert (exact.st_nlink, exact.st_size, exact.st_blocks) == (1, len(expected), sectors)
    assert "F" in flags(parent) and "I" not in flags(parent)
    assert sorted(os.listdir(parent)) == names
    directory = os.stat(parent)
    assert (directory.st_size, directory.st_blocks) == (4096, 8)
    free = os.statvfs(parent)
    report = {
        "inode": exact.st_ino, "alias_inode": through_alias.st_ino,
        "names": [name.decode() for name in names],
        "parent_inode": directory.st_ino, "parent_size": directory.st_size,
        "links": exact.st_nlink, "mode": stat.S_IMODE(exact.st_mode),
        "size": exact.st_size, "sectors": exact.st_blocks,
        "payload_sha256": hashlib.sha256(actual).hexdigest(),
        "free_inodes": free.f_ffree, "free_blocks": free.f_bfree,
    }
    if phase != "empty":
        with open(os.path.join(os.path.dirname(os.environ["IMG"]), "empty.json")) as stream:
            empty = json.load(stream)
        empty.update(size=len(expected), sectors=sectors,
                     payload_sha256=hashlib.sha256(expected).hexdigest(),
                     free_blocks=empty["free_blocks"] - allocated)
        assert report == empty, (report, empty)
    if phase in ("timestamp-input", "timestamp"):
        assert (through_alias.st_atime_ns, through_alias.st_mtime_ns) == (exact.st_atime_ns, exact.st_mtime_ns)
        report.update(atime_ns=exact.st_atime_ns, mtime_ns=exact.st_mtime_ns)
    if phase == "timestamp":
        with open(os.path.join(os.path.dirname(os.environ["IMG"]), "timestamp-input.json")) as stream:
            before = json.load(stream)
        assert report == dict(before, mtime_ns=mtime_ns), (report, before)
    if phase in ("copy-timestamp", "linux-edited-copy"):
        stem, _ = os.path.splitext(os.environ["IMG"])
        expected_mtime = mtime_ns
        if phase == "linux-edited-copy":
            stem = os.path.join(os.path.dirname(stem), "native-copy")
            expected_mtime = edited_mtime_ns
        with open(f"{stem}-before.json") as stream:
            before = json.load(stream)
        assert (exact.st_atime_ns, exact.st_mtime_ns) == (before["atime_ns"], expected_mtime)
        assert (through_alias.st_atime_ns, through_alias.st_mtime_ns) == (exact.st_atime_ns, exact.st_mtime_ns)
        report.update(atime_preserved=True, mtime_ns=exact.st_mtime_ns)
    print(json.dumps(report, sort_keys=True))
