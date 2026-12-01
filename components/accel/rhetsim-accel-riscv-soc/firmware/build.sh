#!/usr/bin/env bash
# Build the inner SoC firmware blob from hetero.c/start.S.
# --check rebuilds to a temporary file and compares it with the committed
# hetero.bin (for CI / drift detection).
set -euo pipefail

DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
CC="${CROSS_COMPILE:-riscv64-linux-gnu-}gcc"
OBJCOPY="${CROSS_COMPILE:-riscv64-linux-gnu-}objcopy"
READELF="${CROSS_COMPILE:-riscv64-linux-gnu-}readelf"
CHECK=0

case "${1:-}" in
    --check) CHECK=1 ;;
    --help|-h)
        echo "usage: $0 [--check]"
        echo "  CROSS_COMPILE defaults to riscv64-linux-gnu-"
        exit 0
        ;;
    "") ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
esac

for tool in "$CC" "$OBJCOPY" "$READELF"; do
    command -v "$tool" >/dev/null 2>&1 || {
        echo "missing required tool: $tool" >&2
        exit 1
    }
done

tmp="$(mktemp -d "${TMPDIR:-/tmp}/hetero-firmware.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT
elf="$tmp/hetero.elf"
bin="$tmp/hetero.bin"

"$CC" \
    -march=rv64ima -mabi=lp64 -O2 \
    -ffreestanding -fno-builtin -fno-common -fno-stack-protector \
    -fno-pie -no-pie -mcmodel=medany \
    -fno-asynchronous-unwind-tables -fno-unwind-tables \
    -nostdlib -static -Wall -Wextra -Werror \
    -Wl,--build-id=none \
    -Wl,-T,"$DIR/link.ld" \
    -o "$elf" "$DIR/start.S" "$DIR/hetero.c"

"$OBJCOPY" -O binary "$elf" "$bin"

size="$(stat -c%s "$bin")"
[ "$size" -gt 0 ] || { echo "empty firmware blob" >&2; exit 1; }
[ "$size" -lt 65536 ] || {
    echo "firmware blob is $size bytes; the low-1MiB stack area is too close" >&2
    exit 1
}

"$READELF" -h "$elf" | grep -q 'RISC-V' || {
    echo "firmware ELF is not RISC-V" >&2
    exit 1
}

if [ "$CHECK" -eq 1 ]; then
    if cmp -s "$bin" "$DIR/hetero.bin"; then
        echo "firmware blob matches hetero.bin ($size bytes)"
        exit 0
    fi
    echo "firmware blob differs from the committed hetero.bin; run $0" >&2
    exit 1
fi

install -m 0644 "$bin" "$DIR/hetero.bin"
echo "wrote $DIR/hetero.bin ($size bytes)"
