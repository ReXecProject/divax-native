#!/usr/bin/env python3
"""Count the instructions divax-codegen does not translate yet, by Capstone mnemonic.

`divaxctl census` groups by encoding bits, which is coarse and mixes 16- and 32-bit forms. This
asks Capstone what each untranslated instruction actually is, so the next piece of work can be
picked by how much of the real text it unlocks.

With `--check` it does the opposite: for every instruction that *is* translated, it compares
the IR form the decoder chose (6th dump column) with Capstone's mnemonic. A size check cannot see
a decoder that reads a valid encoding as the wrong instruction of the same size; this can.

Usage:

    divaxctl dump --file eboot.elf --out words.tsv     # 5th column: 1 translated, 0 not
    python3 tools/census_mnemonics.py words.tsv [--top 60]
    python3 tools/census_mnemonics.py words.tsv --check [--show 20]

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


# Capstone mnemonic (without .w/.n and condition) -> IR forms that are a correct reading of it.
DP = lambda op: {f"DataProcImm:{op}", f"DataProcReg:{op}"}
SHIFT = lambda k: {f"Shift:{k}", f"ShiftReg:{k}", "Mov"}
EXPECTED = {
    "add": DP("Add") | {"ComputeAddr"},
    "addw": DP("Add") | {"ComputeAddr"},
    "adr": {"ComputeAddr"} | DP("Add") | DP("Sub"),
    "sub": DP("Sub") | {"ComputeAddr"},
    "subw": DP("Sub") | {"ComputeAddr"},
    "rsb": DP("Rsb"),
    "neg": DP("Rsb"),
    "adc": DP("Adc"),
    "sbc": DP("Sbc"),
    "and": DP("And"),
    "eor": DP("Eor"),
    "orr": DP("Orr"),
    "orn": DP("Orn"),
    "bic": DP("Bic"),
    "mvn": DP("Mvn") | {"Mov"},
    "mov": {"Mov", "Shift:Lsl"} | DP("Mov"),
    "movw": {"Imm16"},
    "movt": {"Imm16"},
    "lsl": SHIFT("Lsl"),
    "lsr": SHIFT("Lsr"),
    "asr": SHIFT("Asr"),
    "ror": SHIFT("Ror"),
    "rrx": SHIFT("Rrx"),
    "cmp": {"Cmp"},
    "cmn": {"Cmn"},
    "tst": {"Tst"},
    "teq": DP("Teq") | {"Tst"},
    "mul": {"Multiply"},
    "mla": {"Multiply"},
    "mls": {"MultiplySub"},
    "umull": {"LongMultiply"},
    "smull": {"LongMultiply"},
    "umlal": {"LongMultiply"},
    "smlal": {"LongMultiply"},
    "sdiv": {"Divide"},
    "udiv": {"Divide"},
    "ldr": {"Load:U32"},
    "ldrt": {"Load:U32"},
    "ldrb": {"Load:U8"},
    "ldrsb": {"Load:S8"},
    "ldrh": {"Load:U16"},
    "ldrsh": {"Load:S16"},
    "str": {"Store:U32"},
    "strb": {"Store:U8"},
    "strh": {"Store:U16"},
    "ldrd": {"LoadDual"},
    "strd": {"StoreDual"},
    "ldm": {"LoadMultiple", "Pop"},
    "ldmia": {"LoadMultiple", "Pop"},
    "ldmdb": {"LoadMultiple"},
    "pop": {"Pop", "LoadMultiple", "Load:U32"},
    "stm": {"StoreMultiple"},
    "stmia": {"StoreMultiple"},
    "stmdb": {"StoreMultiple", "Push"},
    "push": {"Push", "StoreMultiple", "Store:U32"},
    "b": {"B", "BCond"},
    "bl": {"Bl"},
    "blx": {"Blx", "BlxReg"},
    "bx": {"Bx", "Return"},
    "cbz": {"CompareZeroBranch"},
    "cbnz": {"CompareZeroBranch"},
    "tbb": {"Table"},
    "tbh": {"Table"},
    "nop": {"Nop"},
    "yield": {"Yield"},
    "wfe": {"Yield"},
    "wfi": {"Yield"},
    "sev": {"Yield"},
    "sxtb": {"Extend:Sxtb"},
    "sxth": {"Extend:Sxth"},
    "uxtb": {"Extend:Uxtb"},
    "uxth": {"Extend:Uxth"},
    "rev": {"Extend:Rev"},
    "rev16": {"Extend:Rev16"},
    "revsh": {"Extend:RevSh"},
    "rbit": {"Extend:Rbit"},
    "clz": {"Extend:Clz"},
    "sxtab": {"ExtendAdd:Sxtb"},
    "sxtah": {"ExtendAdd:Sxth"},
    "uxtab": {"ExtendAdd:Uxtb"},
    "uxtah": {"ExtendAdd:Uxth"},
    "sel": {"Select"},
    "dmb": {"Barrier"},
    "dsb": {"Barrier"},
    "isb": {"Barrier"},
    "mrc": {"ReadTpidruro"},
    "vcvtb": {"VCvt:HalfToF32", "VCvt:F32ToHalf"},
    "vcvtt": {"VCvt:HalfToF32", "VCvt:F32ToHalf"},
    "sadd8": {"Parallel:Add8:Modulo:s"},
    "sadd16": {"Parallel:Add16:Modulo:s"},
    "sasx": {"Parallel:Asx:Modulo:s"},
    "ssax": {"Parallel:Sax:Modulo:s"},
    "ssub8": {"Parallel:Sub8:Modulo:s"},
    "ssub16": {"Parallel:Sub16:Modulo:s"},
    "qadd8": {"Parallel:Add8:Saturating:s"},
    "qadd16": {"Parallel:Add16:Saturating:s"},
    "qasx": {"Parallel:Asx:Saturating:s"},
    "qsax": {"Parallel:Sax:Saturating:s"},
    "qsub8": {"Parallel:Sub8:Saturating:s"},
    "qsub16": {"Parallel:Sub16:Saturating:s"},
    "shadd8": {"Parallel:Add8:Halving:s"},
    "shadd16": {"Parallel:Add16:Halving:s"},
    "shasx": {"Parallel:Asx:Halving:s"},
    "shsax": {"Parallel:Sax:Halving:s"},
    "shsub8": {"Parallel:Sub8:Halving:s"},
    "shsub16": {"Parallel:Sub16:Halving:s"},
    "uadd8": {"Parallel:Add8:Modulo:u"},
    "uadd16": {"Parallel:Add16:Modulo:u"},
    "uasx": {"Parallel:Asx:Modulo:u"},
    "usax": {"Parallel:Sax:Modulo:u"},
    "usub8": {"Parallel:Sub8:Modulo:u"},
    "usub16": {"Parallel:Sub16:Modulo:u"},
    "uqadd8": {"Parallel:Add8:Saturating:u"},
    "uqadd16": {"Parallel:Add16:Saturating:u"},
    "uqasx": {"Parallel:Asx:Saturating:u"},
    "uqsax": {"Parallel:Sax:Saturating:u"},
    "uqsub8": {"Parallel:Sub8:Saturating:u"},
    "uqsub16": {"Parallel:Sub16:Saturating:u"},
    "uhadd8": {"Parallel:Add8:Halving:u"},
    "uhadd16": {"Parallel:Add16:Halving:u"},
    "uhasx": {"Parallel:Asx:Halving:u"},
    "uhsax": {"Parallel:Sax:Halving:u"},
    "uhsub8": {"Parallel:Sub8:Halving:u"},
    "uhsub16": {"Parallel:Sub16:Halving:u"},
    "bfc": {"BitField"},
    "bfi": {"BitField"},
    "ubfx": {"BitField"},
    "sbfx": {"BitField"},
    "mrs": {"Mrs"},
    "msr": {"Msr"},
    "ldrex": {"LoadExclusive"}, "ldrexb": {"LoadExclusive"}, "ldrexh": {"LoadExclusive"},
    "ldrexd": {"LoadExclusive"}, "strex": {"StoreExclusive"}, "strexb": {"StoreExclusive"},
    "strexh": {"StoreExclusive"}, "strexd": {"StoreExclusive"}, "clrex": {"ClearExclusive"},
    # VFP
    "vldr": {"VLoad"},
    "vstr": {"VStore"},
    "vpush": {"VTransferMultiple"},
    "vpop": {"VTransferMultiple"},
    "vldmia": {"VTransferMultiple"},
    "vldmdb": {"VTransferMultiple"},
    "vstmia": {"VTransferMultiple"},
    "vstmdb": {"VTransferMultiple"},
    "vadd": {"VArith:Add"},
    "vsub": {"VArith:Sub"},
    "vmul": {"VArith:Mul"},
    "vdiv": {"VArith:Div"},
    "vmla": {"VArith:Mla"},
    "vmls": {"VArith:Mls"},
    "vnmla": {"VArith:Nmla"},
    "vnmls": {"VArith:Nmls"},
    "vnmul": {"VArith:Nmul"},
    "vmov": {"VUnary:Mov", "VMovImm", "VMovCore", "VMovCorePair", "VMovLane"},
    "vabs": {"VUnary:Abs"},
    "vneg": {"VUnary:Neg"},
    "vsqrt": {"VUnary:Sqrt"},
    "vcmp": {"VCmp"},
    "vcmpe": {"VCmp"},
    "vcvt": {"VCvt:F32ToF64", "VCvt:F64ToF32", "VCvt:ToInt", "VCvt:FromInt"},
    "vcvtr": {"VCvt:ToInt"},
    "vmrs": {"Vmrs"},
    "vmsr": {"Vmsr"},
}
CONDS = ("eq", "ne", "hs", "cs", "lo", "cc", "mi", "pl", "vs", "vc", "hi", "ls", "ge", "lt",
         "gt", "le", "al")


# NEON: base mnemonic -> (integer forms, single-precision forms) as `Neon:<op>` names.
def _n(*names):
    return set(names)
NEON = {
    "vadd": (_n("Vadd"), _n("Vaddf")), "vsub": (_n("Vsub"), _n("Vsubf")),
    "vmul": (_n("Vmul", "Vmulp", "ScMul"), _n("Vmulf", "ScMulf")),
    "vmla": (_n("Vmla", "ScMla"), _n("Vmlaf", "ScMlaf")),
    "vmls": (_n("Vmls", "ScMls"), _n("Vmlsf", "ScMlsf")),
    "vhadd": (_n("Vhadd"), set()), "vqadd": (_n("Vqadd"), set()), "vrhadd": (_n("Vrhadd"), set()),
    "vhsub": (_n("Vhsub"), set()), "vqsub": (_n("Vqsub"), set()),
    "vcgt": (_n("Vcgt", "VcgtZ"), _n("Vcgtf", "VcgtZf")),
    "vcge": (_n("Vcge", "VcgeZ"), _n("Vcgef", "VcgeZf")),
    "vceq": (_n("Vceq", "VceqZ"), _n("Vceqf", "VceqZf")),
    "vcle": (_n("VcleZ"), _n("VcleZf")), "vclt": (_n("VcltZ"), _n("VcltZf")),
    "vtst": (_n("Vtst"), set()), "vshl": (_n("Vshl", "VshlImm"), set()), "vrshl": (_n("Vrshl"), set()),
    "vmax": (_n("Vmax"), _n("Vmaxf")), "vmin": (_n("Vmin"), _n("Vminf")),
    "vabd": (_n("Vabd"), _n("Vabdf")), "vaba": (_n("Vaba"), set()),
    "vpmax": (_n("Vpmax"), _n("Vpmaxf")), "vpmin": (_n("Vpmin"), _n("Vpminf")),
    "vpadd": (_n("Vpadd"), _n("Vpaddf")), "vqdmulh": (_n("Vqdmulh"), set()),
    "vqrdmulh": (_n("Vqrdmulh"), set()),
    "vand": (_n("Vand"), set()), "vbic": (_n("Vbic", "ImmBic"), set()),
    "vorr": (_n("Vorr", "ImmOrr"), set()), "vorn": (_n("Vorn"), set()), "veor": (_n("Veor"), set()),
    "vbsl": (_n("Vbsl"), set()), "vbit": (_n("Vbit"), set()), "vbif": (_n("Vbif"), set()),
    "vmov": (_n("ImmMov", "LaneMove", "Vorr"), _n("ImmMov")), "vmvn": (_n("ImmMvn", "Vmvn"), set()),
    "vacge": (set(), _n("Vacgef")), "vacgt": (set(), _n("Vacgtf")),
    "vrecps": (set(), _n("Vrecpsf")), "vrsqrts": (set(), _n("Vrsqrtsf")),
    "vrecpe": (_n("Vrecpeu"), _n("Vrecpef")),
    "vshr": (_n("Vshr"), set()), "vsra": (_n("Vsra"), set()), "vrshr": (_n("Vrshr"), set()),
    "vrsra": (_n("Vrsra"), set()), "vsri": (_n("Vsri"), set()), "vsli": (_n("Vsli"), set()),
    "vshrn": (_n("Vshrn"), set()), "vrshrn": (_n("Vrshrn"), set()),
    "vshll": (_n("Vshll", "VshllMax"), set()), "vmovl": (_n("Vshll"), set()),
    "vaddl": (_n("Vaddl"), set()), "vaddw": (_n("Vaddw"), set()), "vsubl": (_n("Vsubl"), set()),
    "vsubw": (_n("Vsubw"), set()), "vaddhn": (_n("Vaddhn"), set()), "vraddhn": (_n("Vraddhn"), set()),
    "vsubhn": (_n("Vsubhn"), set()), "vrsubhn": (_n("Vrsubhn"), set()), "vabal": (_n("Vabal"), set()),
    "vabdl": (_n("Vabdl"), set()), "vmlal": (_n("Vmlal", "ScMlal"), set()),
    "vmlsl": (_n("Vmlsl", "ScMlsl"), set()), "vmull": (_n("Vmull", "Vmullp", "ScMull"), set()),
    "vabs": (_n("Vabs"), _n("Vabsf")), "vneg": (_n("Vneg"), _n("Vnegf")),
    "vrev64": (_n("Vrev64"), set()), "vrev32": (_n("Vrev32"), set()), "vrev16": (_n("Vrev16"), set()),
    "vpaddl": (_n("Vpaddl"), set()), "vpadal": (_n("Vpadal"), set()), "vcls": (_n("Vcls"), set()),
    "vclz": (_n("Vclz"), set()), "vcnt": (_n("Vcnt"), set()), "vqabs": (_n("Vqabs"), set()),
    "vqneg": (_n("Vqneg"), set()), "vswp": (_n("Vswp"), set()), "vtrn": (_n("Vtrn"), set()),
    "vuzp": (_n("Vuzp"), set()), "vzip": (_n("Vzip"), set()), "vmovn": (_n("Vmovn"), set()),
    "vqmovn": (_n("Vqmovn"), set()), "vqmovun": (_n("Vqmovun"), set()),
    "vext": (_n("Ext"), set()), "vtbl": (_n("Tbl"), set()), "vtbx": (_n("Tbl"), set()),
    "vdup": (_n("DupScalar", "DupCore"), set()),
}
CVT = {"f32.s32": "VcvtFs", "f32.u32": "VcvtFu", "s32.f32": "VcvtSf", "u32.f32": "VcvtUf"}


def neon_ok(mnemonic: str, form: str) -> bool:
    """Whether `Neon:<op>[:u]` is a correct reading of a Capstone NEON mnemonic."""
    _, op, *flags = form.split(":")
    unsigned = "u" in flags
    base, _, dt = mnemonic.partition(".")
    if base.startswith(("vld", "vst")):
        is_store = "st" in flags
        return op in ("ElemMultiple", "ElemLane", "ElemAllLanes") and base.startswith("vst") == is_store
    if base == "vcvt":
        return CVT.get(dt) == op
    if base not in NEON:
        return False
    ints, floats = NEON[base]
    if dt.startswith("f"):
        if base == "vmov":
            return op == "ImmMov"
        return op in floats
    if op not in ints | (floats if not dt else set()):
        return False
    if dt.startswith("u") and not unsigned and base not in ("vmov",):
        return op in ("Vadd", "Vsub", "Vmul", "Vmla", "Vmls", "Vceq", "Vtst")  # sign-agnostic
    if dt.startswith("s") and unsigned:
        return False
    return True


def base_mnemonic(mnemonic: str) -> str:
    """`adds.w` -> `add`, `bne` -> `b`, `ittte` -> `it`, keeping names that merely end in `s`."""
    m = mnemonic.split(".")[0]
    if m.startswith("it") and set(m[2:]) <= {"t", "e"}:
        return "it"
    for cond in CONDS:
        if m.endswith(cond) and m[: -len(cond)] in EXPECTED:
            m = m[: -len(cond)]
            break
    if m not in EXPECTED and m.endswith("s") and m[:-1] in EXPECTED:
        m = m[:-1]
    return m


def vfp_operands_agree(ours: str, op_str: str) -> bool:
    """Compare our VFP operand column (`s1,s3,s17|off=220`) with Capstone's operand text."""
    import re
    regs, _, extra = ours.partition("|")
    theirs = re.findall(r"\b([sdq]\d+(?:\[\d*\])?)", op_str)
    if regs.split(",") != theirs:
        return False
    if extra.startswith("off="):
        imm = re.search(r"#(-?0x[0-9a-f]+|-?\d+)\]", op_str)
        return int(extra[4:]) == (int(imm.group(1), 0) if imm else 0)
    if extra.startswith("sh="):
        imm = re.search(r"#(0x[0-9a-f]+|\d+)$", op_str)
        return imm is not None and int(imm.group(1), 0) == int(extra[3:])
    if extra.startswith("imm="):
        imm = re.search(r"#(\S+)$", op_str)
        bits = int(extra[4:], 16)
        value = struct.unpack("<d", struct.pack("<Q", bits))[0] if regs.startswith("d") \
            else struct.unpack("<f", struct.pack("<I", bits))[0]
        return imm is not None and float(imm.group(1)) == value
    return True


def check(path: str, show: int) -> int:
    md = capstone.Cs(capstone.CS_ARCH_ARM, capstone.CS_MODE_THUMB)
    wrong = collections.Counter()
    unmapped = collections.Counter()
    examples = {}
    checked = 0
    with open(path) as f:
        for line in f:
            parts = line.split()
            if len(parts) < 6:
                sys.exit("dump çıktısında IR sütunu yok; divaxctl dump'ı yeniden çalıştırın")
            if parts[4] != "1":
                continue
            addr, low, high = int(parts[0], 16), int(parts[1], 16), int(parts[2], 16)
            form = parts[5]
            insn = next(md.disasm(struct.pack("<HH", low, high), addr, 1), None)
            if insn is None:
                key = ("<capstone: invalid>", form)
                wrong[key] += 1
                examples.setdefault(key, f"{addr:08x}: {low:04x} {high:04x}")
                continue
            if form.startswith("Neon:"):
                ok = neon_ok(insn.mnemonic, form)
                if ok and len(parts) > 6 and parts[6] != "-":
                    ours = parts[6]
                    if insn.mnemonic.startswith("vext."):
                        # Capstone shows VEXT's byte offset in elements of the data type.
                        regs, _, sh = ours.partition("|sh=")
                        ours = f"{regs}|sh={int(sh) * 8 // int(insn.mnemonic.split('.')[1])}"
                    ok = vfp_operands_agree(ours, insn.op_str)
                    if not ok:
                        form = form + " " + parts[6]
                checked += 1
                if not ok:
                    key = (insn.mnemonic, form)
                    wrong[key] += 1
                    examples.setdefault(key, f"{addr:08x}: {low:04x} {high:04x}  {insn.mnemonic} {insn.op_str}")
                continue
            base = base_mnemonic(insn.mnemonic)
            if base == "it":
                ok = form == "It"
            elif base not in EXPECTED:
                unmapped[(insn.mnemonic, form)] += 1
                examples.setdefault((insn.mnemonic, form), f"{addr:08x}: {insn.mnemonic} {insn.op_str}")
                continue
            else:
                ok = form in EXPECTED[base]
                if ok and len(parts) > 6 and parts[6] != "-":
                    ok = vfp_operands_agree(parts[6], insn.op_str)
                    if not ok:
                        key = (insn.mnemonic + " (operand)", f"{form} {parts[6]}")
                        wrong[key] += 1
                        examples.setdefault(key, f"{addr:08x}: {low:04x} {high:04x}  {insn.mnemonic} {insn.op_str}")
                        checked += 1
                        continue
            checked += 1
            if not ok:
                key = (insn.mnemonic, form)
                wrong[key] += 1
                examples.setdefault(key, f"{addr:08x}: {low:04x} {high:04x}  {insn.mnemonic} {insn.op_str}")
    bad = sum(wrong.values())
    print(f"kontrol edilen {checked} çevrilmiş komut · Capstone ile çelişen {bad} · "
          f"eşlemesi olmayan {sum(unmapped.values())}\n")
    for title, table in (("ÇELİŞKİLER (capstone → IR)", wrong), ("EŞLEMESİ OLMAYAN", unmapped)):
        if not table:
            continue
        print(title)
        for (mnem, form), n in table.most_common(show):
            print(f"  {n:>8}  {mnem:<10} → {form:<22} {examples[(mnem, form)]}")
        print()
    return 1 if bad else 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("words", help="divaxctl dump çıktısı (TSV, 5 sütun)")
    parser.add_argument("--top", type=int, default=60)
    parser.add_argument("--check", action="store_true", help="çevrilmiş komutların IR biçimini Capstone ile karşılaştır")
    parser.add_argument("--show", type=int, default=20)
    args = parser.parse_args()
    if args.check:
        return check(args.words, args.show)

    md = capstone.Cs(capstone.CS_ARCH_ARM, capstone.CS_MODE_THUMB)
    counts = collections.Counter()
    sizes = collections.Counter()
    examples = {}
    total = missing = 0
    with open(args.words) as f:
        for line in f:
            parts = line.split()
            if len(parts) < 5:  # noqa: PLR2004
                sys.exit("dump çıktısında 'ok' sütunu yok; divaxctl dump'ı yeniden çalıştırın")
            total += 1
            if parts[4] == "1":
                continue
            missing += 1
            addr, low, high = int(parts[0], 16), int(parts[1], 16), int(parts[2], 16)
            code = struct.pack("<HH", low, high)
            insn = next(md.disasm(code, addr, 1), None)
            if insn is None:
                key = "<capstone: invalid>"
                size = 2
            else:
                key = insn.mnemonic.split(".")[0]
                size = insn.size
            counts[key] += 1
            sizes[size] += 1
            examples.setdefault(key, f"{low:04x} {high:04x}  {insn.mnemonic} {insn.op_str}" if insn else f"{low:04x} {high:04x}")

    print(f"toplam {total} · çevrilmeyen {missing} (%{missing * 100 / max(total, 1):.1f}) · "
          f"16-bit {sizes[2]} · 32-bit {sizes[4]}\n")
    print(f"{'mnemonic':<14}{'adet':>9}{'pay':>8}  örnek")
    for key, n in counts.most_common(args.top):
        print(f"{key:<14}{n:>9}{n * 100 / max(missing, 1):>7.1f}%  {examples[key]}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
