"""Read a Linux-verified native copy on a fresh Windows WinFsp mount."""

import argparse
import ctypes
import json
import os
from hashlib import sha256 as hash_bytes
from pathlib import Path

from winfsp_checked import COPY_PAYLOAD, DRIVE, TRACE_MTIME_NS, mounted, require, sha256


def checked_inputs(executable: Path, comparison: Path, source: str):
    build = executable.parent
    require(
        (comparison / "source-commit.txt").read_text(encoding="utf-8").strip() == source
        and f"Casefold ext4 {source}" in (build / "source.txt").read_text(encoding="utf-8").splitlines(),
        "Windows build and Linux comparison have different source revisions",
    )
    executable_digest = sha256(executable)
    require(
        (build / "exe.sha256").read_text(encoding="utf-8").split() == [executable_digest, "ext4.exe"],
        "Windows executable digest mismatch",
    )
    image = comparison / "native-copy.img"
    require(image.stat().st_size == 64 * 1024 * 1024, "Unexpected native-copy image length")
    image_digest = sha256(image)
    sidecar = comparison / "native-copy-before.json"
    manifest = dict(
        line.split()[::-1] for line in (comparison / "native-copy.sha256").read_text(encoding="utf-8").splitlines()
    )
    require(
        manifest == {"native-copy.img": image_digest, sidecar.name: sha256(sidecar)},
        "Linux-verified image or timestamp sidecar digest mismatch",
    )
    expected = json.loads((comparison / "native-copy.json").read_text(encoding="utf-8"))
    require(
        (expected["size"], expected["payload_sha256"], expected["mtime_ns"])
        == (len(COPY_PAYLOAD), hash_bytes(COPY_PAYLOAD).hexdigest(), TRACE_MTIME_NS),
        "Linux readback differs from the reference copy",
    )
    return image, image_digest, executable_digest, expected


def return_copy(executable: Path, comparison: Path, output: Path, source: str) -> None:
    image, image_digest, executable_digest, expected = checked_inputs(executable, comparison, source)
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    command = [str(executable), "mount", str(image), "--drive", DRIVE, "--ro"]
    with mounted(kernel, command, "RO", output / "mount.log") as root:
        parent = root / "fold_small"
        with (parent / "copy-probe.bin").open("rb") as alias:
            payload = alias.read()
            observed = os.fstat(alias.fileno())
        require(payload == COPY_PAYLOAD, "Windows alias readback differs from the source bytes")
        require(observed.st_mtime_ns == expected["mtime_ns"], "Windows modification time differs")
        names = sorted(entry.name for entry in parent.iterdir())
        require(names == expected["names"], f"Windows stored directory names differ: {names}")
        with (parent / "Copy-Probe.bin").open("rb") as stored:
            require(os.fstat(stored.fileno()).st_ino == observed.st_ino == expected["inode"],
                    "Windows alias or stored spelling resolved to a different inode")
    released_digest = sha256(image)
    require(released_digest == image_digest, "Windows read-only release changed the Linux-verified image")
    (output / "alias.bin").write_bytes(payload)
    report = {
        "source": source,
        "executable_sha256": executable_digest,
        "image_sha256": image_digest,
        "released_sha256": released_digest,
        "drive_removed": True,
        "alias_opened_first": "copy-probe.bin",
        "names": names,
        "inode": observed.st_ino,
        "size": observed.st_size,
        "mtime_ns": observed.st_mtime_ns,
        "payload_sha256": hash_bytes(payload).hexdigest(),
    }
    (output / "return.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print("Verified alias-first Windows readback and byte-identical read-only release")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("executable", type=Path)
    parser.add_argument("comparison", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    return_copy(args.executable.resolve(strict=True), args.comparison.resolve(strict=True),
                args.output.resolve(strict=True), os.environ["GITHUB_SHA"])
