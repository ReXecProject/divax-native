#!/usr/bin/env python3
"""Compare divax-codegen's Thumb decoding against Capstone, instruction by instruction.

The analyser already agrees with a reference implementation on *which* functions exist; this
checks the next layer down — whether our decoder and an independent disassembler agree on how many
bytes each instruction occupies. A size mismatch almost always means we misread an encoding field,
which is exactly the class of bug that silently corrupts recompiled code.

Usage:

    divaxctl dump --file eboot.elf --out words.tsv
    python3 tools/compare_decode.py words.tsv [--show 10]

`dump` writes `address<TAB>low<TAB>high<TAB>our_size` for every instruction the analyser reaches.
Capstone is given the same two halfwords at the same address, so both sides see the instruction
stream from the same starting point.

Requires `capstone` (pip install capstone).
"""

import argparse
import collections
import struct
import sys

try:
    import capstone
except ImportError:  # pragma: no cover - environment detail
    sys.exit("capstone gerekli: pip install capstone")


def group_key(low: int, high: int) -> str:
    """The ARMv7-A encoding group (`op1:op2`) a 32-bit word belongs to."""
    return f"{(low >> 11) & 3:02b}:{(high >> 12) & 7:03b}"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("words", help="divaxctl dump çıktısı (TSV)")
    parser.add_argument("--show", type=int, default=10, help="kaç uyuşmazlık grubu gösterilsin")
    args = parser.parse_args()

    md = capstone.Cs(capstone.CS_ARCH_ARM, capstone.CS_MODE_THUMB)

    agree = 0
    mismatch = collections.Counter()
    examples = {}
    unknown = 0
    rows = 0

    with open(args.words, encoding="utf-8") as handle:
        for line in handle:
            address, low, high, our_size = line.split()[:4]
            address, low, high, our_size = (
                int(address, 16),
                int(low, 16),
                int(high, 16),
                int(our_size),
            )
            rows += 1

            packed = struct.pack("<HH", low, high)
            decoded = list(md.disasm(packed, address))
            if not decoded:
                unknown += 1
                continue
            theirs = decoded[0].size
            if theirs == our_size:
                agree += 1
                continue

            key = group_key(low, high)
            mismatch[key] += 1
            if key not in examples:
                examples[key] = (f"0x{low:04x}{high:04x}", our_size, theirs,
                                 decoded[0].mnemonic, decoded[0].op_str)

    total = rows or 1
    print(f"toplam {rows} komut · uyumlu {agree} (%{agree * 100 / total:.1f}) "
          f"· uyuşmazlık {rows - agree - unknown} · capstone tanımadı {unknown}")

    if mismatch:
        print("\nsize uyuşmazlıkları (kodlama grubuna göre):")
        print(f"  {'grup':<8} {'adet':>9}  örnek")
        for key, count in mismatch.most_common(args.show):
            word, ours, theirs, mnemonic, operands = examples[key]
            print(f"  {key:<8} {count:>9}  {word} biz={ours} capstone={theirs} {mnemonic} {operands}")
        return 1

    return 0


if __name__ == "__main__":
    sys.exit(main())
