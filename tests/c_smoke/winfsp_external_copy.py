"""Drive the private WinFsp fixture from a separate Windows process."""

import ctypes
import json
import os
from pathlib import Path
import subprocess
import time

from winfsp_checked import COPY_PAYLOAD, DRIVE, DRIVE_MASK, TRACE_MTIME_NS, require, sha256


def wait_for(host, transcript, marker):
    deadline = time.monotonic() + 45
    while time.monotonic() < deadline:
        require(host.poll() is None, f"WinFsp host exited before {marker} ({host.returncode})")
        if marker in transcript.read_text(encoding="utf-8", errors="replace").splitlines():
            return
        time.sleep(0.25)
    raise RuntimeError(f"WinFsp host did not report {marker}")


def send(host, request):
    host.stdin.write(request + "\n")
    host.stdin.flush()


def external_copy(evidence, fixture):
    root = Path(f"{DRIVE}/") / "fold_small"
    executable = evidence / "ext4.exe"
    source = evidence / "external-copy-source.bin"
    duplicate = evidence / "external-copy-duplicate-source.bin"
    image = evidence / "external-copy.img"
    transcript = evidence / "external-copy.log"
    fixture_digest = sha256(fixture)
    require((evidence / "fixture.sha256").read_text().split() == [fixture_digest, fixture.name],
            "External host fixture digest differs from the verified Linux input")
    require(not image.exists(), "External host output image already exists")
    source.write_bytes(COPY_PAYLOAD)
    duplicate.write_bytes(bytes(byte ^ 0xFF for byte in COPY_PAYLOAD))
    for path, mtime in ((source, TRACE_MTIME_NS), (duplicate, TRACE_MTIME_NS + 1_000_000_000)):
        os.utime(path, ns=(mtime, mtime))
        require(path.stat().st_mtime_ns == mtime, "Unexpected Windows source modification time")

    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    copy = kernel.CopyFileW
    copy.argtypes = (ctypes.c_wchar_p, ctypes.c_wchar_p, ctypes.c_int)
    copy.restype = ctypes.c_int
    drives = kernel.GetLogicalDrives()
    require(drives != 0 and drives & DRIVE_MASK == 0, f"Could not confirm {DRIVE} is free")
    with transcript.open("wb") as log:
        host = subprocess.Popen(
            [str(executable), "--casefold-probe-external-copy"], stdin=subprocess.PIPE,
            stdout=log, stderr=subprocess.STDOUT, text=True, encoding="utf-8",
        )
        try:
            wait_for(host, transcript, f"casefold probe ready pid={host.pid}")
            require(host.pid != os.getpid() and kernel.GetLogicalDrives() & DRIVE_MASK,
                    "Expected a mounted drive owned by a separate process")
            if not copy(str(source), str(root / "Copy-Probe.bin"), True):
                raise ctypes.WinError(ctypes.get_last_error())
            send(host, "duplicate")
            wait_for(host, transcript, "casefold probe duplicate ready")
            alias = root / "copy-probe.bin"
            copied = copy(str(duplicate), str(alias), True)
            duplicate_error = ctypes.get_last_error() if not copied else 0
            require(duplicate_error in (80, 183), f"Duplicate CopyFileW returned Win32 {duplicate_error}")
            send(host, f"flush {duplicate_error}")
            wait_for(host, transcript, "casefold probe flush ready")
            with alias.open("r+b") as stream:
                file = os.fstat(stream.fileno())
                require((file.st_size, file.st_mtime_ns) == (len(COPY_PAYLOAD), TRACE_MTIME_NS),
                        "Alias metadata differs after CopyFileW")
                os.fsync(stream.fileno())
            require(host.poll() is None and kernel.GetLogicalDrives() & DRIVE_MASK,
                    "Host released the drive before the explicit request")
            send(host, "release")
            require(host.wait(timeout=30) == 0, f"WinFsp checked release failed ({host.returncode})")
        finally:
            try:
                host.stdin.close()
                if host.poll() is None:
                    try:
                        host.wait(timeout=10)
                    except subprocess.TimeoutExpired:
                        host.kill()
                        host.wait(timeout=10)
            finally:
                print(transcript.read_text(encoding="utf-8", errors="replace"), end="", flush=True)

    drives = kernel.GetLogicalDrives()
    require(drives != 0 and drives & DRIVE_MASK == 0, "WinFsp drive is still mounted after checked release")
    require(sha256(fixture) == fixture_digest, "External mount changed the original fixture")
    released = sha256(image)
    require(released != fixture_digest, "Released image did not change")
    receipt = {
        "source": os.environ["GITHUB_SHA"], "host_pid": host.pid, "client_pid": os.getpid(),
        "executable_sha256": sha256(executable), "fixture_sha256": fixture_digest,
        "copy_win32": 0, "duplicate_win32": duplicate_error, "alias_inode": file.st_ino,
        "size": file.st_size, "mtime_ns": file.st_mtime_ns, "explicit_release": True,
        "drive_removed": True, "released_sha256": released,
    }
    (evidence / "external-copy-client.json").write_text(json.dumps(receipt, indent=2) + "\n", encoding="utf-8")


if __name__ == "__main__":
    temp = Path(os.environ["RUNNER_TEMP"])
    external_copy(temp / "winfsp-probe-build", temp / "winfsp-probe-fixture" / "fixture.img")
