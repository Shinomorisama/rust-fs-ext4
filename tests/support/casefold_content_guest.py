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


def create_empty(path):
    with open(path, "xb"):
        pass


phase, = sys.argv[1:]
if phase == "create":
    assert sorted(os.listdir(parent)) == [names[0], names[2]]
    create_empty(stored)
    assert outcome(lambda: create_empty(alias)) == errno.EEXIST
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
else:
    expected, sectors, allocated = {
        "empty": (b"", 0, 0),
        "content": (payload, 8, 1),
        "grown": (bytes(5123), 0, 0),
        "full-content": (full_payload, 16, 2),
    }[phase]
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
    print(json.dumps(report, sort_keys=True))
