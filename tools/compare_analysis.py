#!/usr/bin/env python3
"""Compare two function-discovery results for the same executable.

Our analyser (`divaxctl analyze --json out.json`) and the reference one in `nativ/recompiler`
(`analyze.py elf out.data.json`) both write functions by name, body ranges and an ARM entry list;
ours also writes the import stubs and the calls it could not resolve. This script answers the only
question that matters for M2: do the two agree on what is a function, and where do they not?

usage: compare_analysis.py <reference.json> <ours.json> [--samples N]
"""
import json
import sys


def load(path):
    with open(path) as handle:
        return json.load(handle)


def number(value):
    """The reference writes plain integers, ours writes `"0x…"` strings."""
    return int(value, 16) if isinstance(value, str) else int(value)


def addresses(mapping):
    return {number(value) & ~1 for value in mapping.values()}


def ranges_of(body_list):
    out = []
    for entry in body_list:
        # Ours: [start, end]; the reference: [first byte, last byte, function entry].
        if isinstance(entry, list) and len(entry) >= 2:
            out.append((number(entry[0]) & ~1, number(entry[1])))
    return out


def merge(ranges):
    """Sorted, merged (start, end) intervals: byte coverage without double counting."""
    merged = []
    for start, end in sorted(ranges):
        if merged and start <= merged[-1][1] + 1:
            merged[-1] = (merged[-1][0], max(merged[-1][1], end))
        else:
            merged.append((start, end))
    return merged


def covers(merged, address):
    low, high = 0, len(merged) - 1
    while low <= high:
        middle = (low + high) // 2
        start, end = merged[middle]
        if address < start:
            high = middle - 1
        elif address > end:
            low = middle + 1
        else:
            return True
    return False


def bytes_of(merged):
    return sum(end - start + 1 for start, end in merged)


def main():
    if len(sys.argv) < 3:
        sys.exit(__doc__)
    samples = 10
    if "--samples" in sys.argv:
        samples = int(sys.argv[sys.argv.index("--samples") + 1])
    reference = load(sys.argv[1])
    ours = load(sys.argv[2])

    stubs = {number(value) & ~1 for value in ours.get("stubs", [])}
    theirs = addresses(reference["functions"]) - stubs
    mine = addresses(ours["functions"])
    mine_arm = {number(value) & ~1 for value in ours.get("arm", [])}

    shared = theirs & mine
    only_theirs = theirs - mine
    only_mine = mine - theirs

    theirs_bodies = merge(ranges_of(reference.get("bodies", [])))
    mine_bodies = merge(ranges_of(ours.get("bodies", [])))

    print(f"module            {reference.get('module')} / {ours.get('module')}")
    print(f"reference entries {len(theirs)}   ours {len(mine)}   shared {len(shared)}")
    print(f"only reference    {len(only_theirs)}")
    print(f"only ours         {len(only_mine)}  ({len(only_mine & mine_arm)} of them ARM)")
    print(
        f"text covered       reference {bytes_of(theirs_bodies)} B in {len(theirs_bodies)} ranges, "
        f"ours {bytes_of(mine_bodies)} B in {len(mine_bodies)} ranges"
    )

    # An entry one side has and the other does not is one of two very different things: the other
    # side claimed the code as part of a neighbour (a boundary difference), or it never saw it.
    inside_ours = [a for a in only_theirs if covers(mine_bodies, a)]
    missing = [a for a in only_theirs if not covers(mine_bodies, a)]
    print(f"  reference-only inside one of our bodies: {len(inside_ours)}; not in our text at all: {len(missing)}")
    inside_theirs = [a for a in only_mine if covers(theirs_bodies, a)]
    print(
        f"  ours-only inside a reference body:       {len(inside_theirs)}; "
        f"elsewhere: {len(only_mine) - len(inside_theirs)}"
    )

    if missing:
        print("  reference-only, absent from our analysis (first %d):" % samples)
        for address in sorted(missing)[:samples]:
            print(f"    {address:#010x}")
    extra = sorted(a for a in only_mine if not covers(theirs_bodies, a))
    if extra:
        print("  ours-only, outside every reference body (first %d):" % samples)
        for address in extra[:samples]:
            print(f"    {address:#010x}{' arm' if address in mine_arm else ''}")

    unresolved = [number(value) & ~1 for value in ours.get("unresolved", [])]
    print(f"our unresolved targets {len(unresolved)}")
    for address in unresolved:
        print(
            f"  {address:#010x}  reference entry: {'yes' if address in theirs else 'no'}"
            f"  inside reference body: {'yes' if covers(theirs_bodies, address) else 'no'}"
            f"  inside ours: {'yes' if covers(mine_bodies, address) else 'no'}"
        )


if __name__ == "__main__":
    main()
