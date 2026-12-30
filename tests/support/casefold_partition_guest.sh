#!/usr/bin/env bash
# Wrap the checked non-strict fixture in a GPT disk and read the mapped partition.
set -euo pipefail
test "${FLTH_GUEST:-}" = 1
evidence=$1
source="$evidence/fixture.img"
work="$(mktemp -d /var/tmp/casefold-partition.XXXXXX)"
disk="$work/disk.img"
mnt="$work/mnt"
loop=
cleanup() {
    if mountpoint -q "$mnt"; then umount "$mnt" || return; fi
    if [[ -n "$loop" ]]; then losetup -d "$loop" || return; fi
    rm -rf "$work"
}
trap cleanup EXIT
mkdir "$mnt"

test "$(stat -c %s "$source")" -eq $((64 * 1024 * 1024))
truncate -s 68M "$disk"
printf 'label: gpt\nlabel-id: E4F1C0DE-0000-4000-8000-00000000CF01\nstart=2048, size=131072, type=L, uuid=E4F1C0DE-0000-4000-8000-00000000CF02\n' |
    sfdisk --quiet "$disk"
sfdisk --verify "$disk" > "$evidence/partition-verify.log"
sfdisk --json "$disk" > "$evidence/partition-table.json"
read -r start sectors sector_size < <(python3 - "$evidence/partition-table.json" <<'PY'
import json
from pathlib import Path
import sys

table = json.loads(Path(sys.argv[1]).read_text())["partitiontable"]
partition, = table["partitions"]
assert table["label"] == "gpt" and table["unit"] == "sectors" and table["sectorsize"] == 512
assert partition["type"].upper() == "0FC63DAF-8483-4772-8E79-3D69D8477DE4"
assert (partition["start"], partition["size"]) == (2048, 131072)
assert table["firstlba"] <= partition["start"]
assert partition["start"] + partition["size"] - 1 <= table["lastlba"]
print(partition["start"], partition["size"], table["sectorsize"])
PY
)
dd if="$source" of="$disk" bs=1M seek="$((start * sector_size / 1048576))" conv=notrunc,fsync status=none
before="$(sha256sum "$disk")"
loop="$(losetup --find --show --read-only --offset "$((start * sector_size))" \
    --sizelimit "$((sectors * sector_size))" "$disk")"
test "$(blockdev --getsize64 "$loop")" -eq "$((sectors * sector_size))"
test "$(blockdev --getro "$loop")" -eq 1
cmp "$source" "$loop"
mount -t ext4 -o ro "$loop" "$mnt"
MNT="$mnt" IMG="$loop" python3 /repo/tests/support/casefold_content_guest.py unicode-alias-indexed \
    > "$evidence/partition-alias.json"
cmp "$evidence/unicode-alias-indexed.json" "$evidence/partition-alias.json"
umount "$mnt"
cmp "$source" "$loop"
losetup -d "$loop"
loop=
test "$(sha256sum "$disk")" = "$before"
test ! -e "$evidence/disk.img"
cp --sparse=always "$disk" "$evidence/disk.img"
cmp "$disk" "$evidence/disk.img"
(cd "$evidence" && sha256sum disk.img partition-table.json partition-alias.json > partition.sha256)
