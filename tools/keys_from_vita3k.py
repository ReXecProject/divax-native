#!/usr/bin/env python3
"""Write a DivaX key file from a local Vita3K source checkout.

    python3 tools/keys_from_vita3k.py /path/to/Vita3K ~/Library/Application\\ Support/DivaXNative/keys.txt

Reads the retail PKG keys from vita3k/packages/include/packages/pkg.h and the retail SELF metadata
and NPDRM keys from vita3k/packages/src/sce_utils.cpp. The output stays on the user's machine; it is
never part of this repository.
"""
import re
import sys
from pathlib import Path

SELF_TYPES = {"NONE": 0, "KERNEL": 7, "APP": 8, "BOOT": 9, "SECURE": 0xB, "USER": 0xD}


def main(src: Path, out: Path) -> int:
    pkg_h = (src / "vita3k/packages/include/packages/pkg.h").read_text()
    utils = (src / "vita3k/packages/src/sce_utils.cpp").read_text()
    lines = ["# DivaX key file, generated from a local Vita3K checkout. Keep it private."]
    for rev, body in re.findall(r"pkg_vita_(\d)\[\]\s*=\s*\{([^}]*)\}", pkg_h):
        key = "".join(f"{int(b, 16):02x}" for b in re.findall(r"0x([0-9a-fA-F]{2})", body))
        lines.append(f"pkg_rev{rev} = {key}")
    retail = utils.split("case 1:")[0]
    calls = re.findall(r"register_keys\((.*?)\);", retail, re.S)
    count = 0
    for call in calls:
        args = [a.strip().strip('"') for a in call.split(",")]
        if len(args) < 8 or args[1] != "SceType::SELF":
            continue
        kind, rev, key, iv = args[0], int(args[2]), args[3], args[4]
        lo, hi = args[5], args[6]
        selftype = SELF_TYPES[args[7].split("::")[1]]
        if kind == "KeyType::NPDRM":
            lines.append(f"npdrm_rev{rev} = {key.lower()}")
        else:
            lines.append(f"self.{selftype:#x}.{rev}.{lo}.{hi} = {key.lower()}:{iv.lower()}")
            count += 1
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text("\n".join(lines) + "\n")
    out.chmod(0o600)
    print(f"{out}: {len(lines) - 1} anahtar ({count} SELF)")
    return 0


if __name__ == "__main__":
    if len(sys.argv) != 3:
        print(__doc__)
        sys.exit(2)
    sys.exit(main(Path(sys.argv[1]), Path(sys.argv[2]).expanduser()))
