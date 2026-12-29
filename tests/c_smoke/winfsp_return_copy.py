"""Read Linux-verified files on fresh Windows WinFsp mounts."""

import argparse
import ctypes
import json
import os
from hashlib import sha256 as hash_bytes
from pathlib import Path

from winfsp_checked import COPY_PAYLOAD, DRIVE, TRACE_MTIME_NS, mounted, require, sha256

UNICODE_ALIAS = "CAFE\u0301"
UNICODE_STORED = "Caf\u00e9"
UNICODE_PAYLOAD = b"casefold composed Unicode payload\n"


def checked_inputs(executable: Path, comparison: Path, source: str, linux_edit: bool = False):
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
    payload = COPY_PAYLOAD
    if linux_edit:
        original_digest = image_digest
        image = comparison / "linux-edited-copy.img"
        report = comparison / "linux-edited-copy.json"
        checker = comparison / "linux-edited-copy.e2fsck.txt"
        require(image.stat().st_size == 64 * 1024 * 1024, "Unexpected Linux-edited image length")
        image_digest = sha256(image)
        require(image_digest != original_digest, "Linux edit has the original image digest")
        manifest = dict(
            line.split()[::-1]
            for line in (comparison / "linux-edited-copy.sha256").read_text(encoding="utf-8").splitlines()
        )
        require(
            manifest == {image.name: image_digest, report.name: sha256(report), checker.name: sha256(checker)},
            "Linux-edited image or report digest mismatch",
        )
        payload = COPY_PAYLOAD[:4096] + bytes(byte ^ 0xFF for byte in COPY_PAYLOAD[4096:])
        edited = json.loads(report.read_text(encoding="utf-8"))
        require(
            edited == dict(expected, payload_sha256=hash_bytes(payload).hexdigest(),
                           mtime_ns=TRACE_MTIME_NS + 1_000_000_000),
            "Linux edit differs from the expected payload, modification time or unchanged metadata",
        )
        expected = edited
    return image, image_digest, executable_digest, expected, payload


def checked_unicode_inputs(comparison: Path, image_digest: str, names: list[str], case: str = "unicode-alias"):
    report = comparison / f"{case}.json"
    manifest = dict(
        line.split()[::-1]
        for line in (comparison / f"{case}.sha256").read_text(encoding="utf-8").splitlines()
    )
    require(
        manifest == {"native-copy.img": image_digest, report.name: sha256(report)},
        "Unicode report or Linux-verified image digest mismatch",
    )
    expected = json.loads(report.read_text(encoding="utf-8"))
    if case == "unicode-alias-indexed":
        names = sorted([UNICODE_STORED, "ReadMe"] + [
            f"File_{number:04d}_casefold_payload.txt" for number in range(1000)
        ])
        require(
            expected["parent"] == "fold_indexed" and expected["directory_indexed"] is True,
            "Linux did not verify the populated index",
        )
    require(
        expected["alias_opened_first"] == UNICODE_ALIAS
        and expected["stored_name"] == UNICODE_STORED
        and expected["names"] == names
        and UNICODE_STORED in names
        and UNICODE_ALIAS not in names
        and expected["size"] == len(UNICODE_PAYLOAD)
        and expected["payload_sha256"] == hash_bytes(UNICODE_PAYLOAD).hexdigest()
        and expected["inode"] == expected["alias_inode"]
        and expected["unaccented_absent"] is True,
        "Linux Unicode alias report does not match the reference entry",
    )
    return expected


def return_copy(
    executable: Path, comparison: Path, output: Path, source: str, linux_edit: bool, unicode_case: str | None
) -> None:
    image, image_digest, executable_digest, expected, expected_payload = checked_inputs(
        executable, comparison, source, linux_edit
    )
    alias_name, stored_name = "copy-probe.bin", "Copy-Probe.bin"
    parent_name = "fold_small"
    if unicode_case:
        expected = checked_unicode_inputs(comparison, image_digest, expected["names"], unicode_case)
        expected_payload = UNICODE_PAYLOAD
        alias_name, stored_name = UNICODE_ALIAS, UNICODE_STORED
        if unicode_case == "unicode-alias-indexed":
            parent_name = expected["parent"]
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    command = [str(executable), "mount", str(image), "--drive", DRIVE, "--ro"]
    with mounted(kernel, command, "RO", output / "mount.log") as root:
        parent = root / parent_name
        with (parent / alias_name).open("rb") as alias:
            payload = alias.read()
            observed = os.fstat(alias.fileno())
        require(payload == expected_payload, "Windows alias readback differs from the expected bytes")
        if "mtime_ns" in expected:
            require(observed.st_mtime_ns == expected["mtime_ns"], "Windows modification time differs")
        names = sorted(entry.name for entry in parent.iterdir())
        require(names == expected["names"], f"Windows stored directory names differ: {names}")
        with (parent / stored_name).open("rb") as stored:
            require(os.fstat(stored.fileno()).st_ino == observed.st_ino == expected["inode"],
                    "Windows alias or stored spelling resolved to a different inode")
            require(stored.read() == payload, "Windows stored spelling returned different bytes")
        if unicode_case:
            try:
                (parent / "CAFE").stat()
            except FileNotFoundError:
                pass
            else:
                raise RuntimeError("Windows resolved the unaccented name")
    released_digest = sha256(image)
    require(released_digest == image_digest, "Windows read-only release changed the Linux-verified image")
    (output / "alias.bin").write_bytes(payload)
    report = {
        "source": source,
        "executable_sha256": executable_digest,
        "image_sha256": image_digest,
        "released_sha256": released_digest,
        "drive_removed": True,
        "alias_opened_first": alias_name,
        "names": names,
        "inode": observed.st_ino,
        "size": observed.st_size,
        "mtime_ns": observed.st_mtime_ns,
        "payload_sha256": hash_bytes(payload).hexdigest(),
    }
    if unicode_case:
        report.update(stored_name=stored_name, alias_inode=observed.st_ino, unaccented_absent=True)
        if unicode_case == "unicode-alias-indexed":
            report["parent"] = parent_name
    (output / "return.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print("Verified alias-first Windows readback and byte-identical read-only release")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("executable", type=Path)
    parser.add_argument("comparison", type=Path)
    parser.add_argument("output", type=Path)
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument("--linux-edit", action="store_true")
    modes.add_argument("--unicode-alias", dest="unicode_case", action="store_const", const="unicode-alias")
    modes.add_argument("--unicode-alias-indexed", dest="unicode_case", action="store_const", const="unicode-alias-indexed")
    args = parser.parse_args()
    return_copy(args.executable.resolve(strict=True), args.comparison.resolve(strict=True),
                args.output.resolve(strict=True), os.environ["GITHUB_SHA"], args.linux_edit, args.unicode_case)
