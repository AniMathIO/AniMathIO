#!/usr/bin/env python3
"""Fail when Cargo.lock silently demotes windows-family dependency refs.

Why this exists: cargo's partial re-resolution (a Renovate `cargo update -p
vello --precise`, a hand-run `cargo update`, ...) can rewrite the
dependency-list refs of crates that accept a *wide* windows-family range onto
an *older* slot that the lock happens to carry for another crate (sysinfo 0.31
pins `windows 0.57.0` via zed-scap, so a 0.57.0 slot always exists). Renovate
PR #463 demoted gpu-allocator's ref from `windows 0.62.2` to `windows 0.57.0`
this way, and Windows CI then failed compiling `wgpu-hal`'s dx12 backend
(E0308/E0277 in dx12/suballocation.rs): gpu-allocator and wgpu-hal ended up on
different `windows` major slots and their shared types no longer matched.
Linux CI never notices, so the break only surfaces on the slow Windows runner.

The lockfile stays *valid* after such a demotion (the older slot still
satisfies every requirement), so `cargo metadata --locked` and `cargo update
--locked` cannot catch it and `cargo update --precise` cannot repair it. The
repair is to edit the refs back (see docs/dependency-advisories.md).

What is checked (root Cargo.lock only; pure stdlib, well under a second):
  1. Every wgpu-hal must reference the *same* `windows` version as the
     gpu-allocator it uses. Both accept the same wide range in practice, so a
     split means a partial re-resolution bug and broken Windows builds. The
     lock can carry several wgpu-hal versions that share one gpu-allocator.
  2. Every crate listed in MINIMUMS must reference a windows-family slot at
     least as new as the pin recorded here (main's values at the time of
     #463) — but only while the lock still contains a slot that new. When the
     whole lock has genuinely moved past a pin (an intentional upgrade), the
     stale pin is ignored. An intentional *downgrade* below a pin should
     update the table in the same commit, with a comment.

Usage:
  python3 scripts/check-windows-lock.py [path/to/Cargo.lock]
  python3 scripts/check-windows-lock.py --fix [path/to/Cargo.lock]
"""

import argparse
import re
import sys
from collections import deque
from dataclasses import dataclass
from pathlib import Path

# Ref prefixes we care about, as they appear in a dependency list entry
# (e.g. "windows 0.62.2", "windows-sys 0.61.2", "windows-core 0.62.2").
FAMILIES = ("windows", "windows-sys", "windows-core")

# Minimum windows-family slot each crate must keep. These are the values main
# pinned when the demotion bug bit (#463); a crate here is known to accept
# this slot (main's lock proves it), so anything older means a demotion.
# Entries: package name -> (family, minimum version, optional major filter).
# The major filter avoids clashing with an older same-named crate whose own
# requirement legitimately pins a smaller slot (rustix 0.38 -> windows-sys
# 0.59 is genuine and must not trip the check for rustix 1.x).
MINIMUMS = {
    "errno": ("windows-sys", "0.61.2", None),
    "gpu-allocator": ("windows", "0.62.2", None),
    "iana-time-zone": ("windows-core", "0.62.2", None),
    "quinn-udp": ("windows-sys", "0.61.2", None),
    "rustix": ("windows-sys", "0.61.2", 1),
    "rustls-platform-verifier": ("windows-sys", "0.61.2", None),
    "tempfile": ("windows-sys", "0.61.2", None),
    "winapi-util": ("windows-sys", "0.61.2", None),
    "winreg": ("windows-sys", "0.61.2", None),
    "wgpu-hal": ("windows", "0.62.2", None),
}


class FixError(Exception):
    """Raised when --fix cannot safely determine an unambiguous repair."""


@dataclass
class PackageBlock:
    start: int
    end: int
    name: str
    version: str
    source: str | None
    deps: list[tuple[int, str]]  # (line_index, dependency_ref)


def version_tuple(version: str):
    """'0.61.2' -> (0, 61, 2); tolerates pre-release suffixes."""
    return tuple(int(p) for p in re.split(r"[.\-+]", version)[:3] if p.isdigit())


def semver_epoch(version: str):
    """Cargo semver-compatibility epoch for a version string."""
    vt = version_tuple(version)
    while len(vt) < 3:
        vt = (*vt, 0)
    if vt[0] > 0:
        return (vt[0],)
    if vt[1] > 0:
        return (0, vt[1])
    return (0, 0, vt[2])


def parse_lock_lines(lines: list[str]) -> list[PackageBlock]:
    """Parse [[package]] blocks from Cargo.lock lines, keeping line positions."""
    blocks: list[PackageBlock] = []
    start = None
    name = version = source = None
    deps: list[tuple[int, str]] | None = None
    in_deps = False

    def flush(end: int):
        if start is not None and name is not None:
            blocks.append(
                PackageBlock(
                    start=start,
                    end=end,
                    name=name,
                    version=version or "",
                    source=source,
                    deps=deps or [],
                )
            )

    for idx, line in enumerate(lines):
        if line == "[[package]]":
            flush(idx)
            start = idx
            name = version = source = None
            deps = []
            in_deps = False
        elif start is not None:
            if in_deps:
                if line == "]":
                    in_deps = False
                    continue
                m = re.match(r'^ "(.*)"[,]?$', line)
                if m:
                    deps.append((idx, m.group(1)))
                continue
            if line == "dependencies = [":
                in_deps = True
                continue
            m = re.match(r'^name = "(.*)"$', line)
            if m:
                name = m.group(1)
                continue
            m = re.match(r'^version = "(.*)"$', line)
            if m:
                version = m.group(1)
                continue
            m = re.match(r'^source = "(.*)"$', line)
            if m:
                source = m.group(1)
                continue
            if line.startswith("["):
                # Any other section ends the package block.
                flush(idx)
                start = name = version = source = None
                deps = None
                in_deps = False
    flush(len(lines))
    return blocks


def parse_lock(path: Path):
    """Yield (name, version, [dependency refs]) for every [[package]] block."""
    lines = path.read_text(encoding="utf-8").splitlines()
    for blk in parse_lock_lines(lines):
        yield blk.name, blk.version, [ref for _, ref in blk.deps]


def family_of(ref: str):
    """'windows-sys 0.61.2' -> ('windows-sys', '0.61.2'); None if not ours."""
    for family in FAMILIES:
        if ref.startswith(family + " "):
            return family, ref.split(" ", 1)[1]
    return None


def allocator_groups(packages) -> list[list[int]]:
    """Group each gpu-allocator with the wgpu-hal packages that use it.

    Returns lists of indices into `packages`, the gpu-allocator first. With one
    gpu-allocator in the lock every wgpu-hal uses it; with more, Cargo writes
    the version into the ref ("gpu-allocator 0.28.0").
    """
    groups = []
    single = sum(name == "gpu-allocator" for name, _version, _deps in packages) == 1
    for a_idx, (name, version, _deps) in enumerate(packages):
        if name != "gpu-allocator":
            continue
        groups.append([a_idx] + [
            idx for idx, (other, _version, deps) in enumerate(packages)
            if other == "wgpu-hal" and (single or f"{name} {version}" in deps)
        ])
    return groups


def find_problems(packages) -> list[str]:
    """Return human-readable descriptions of any demoted windows-family refs."""
    problems = []

    # Newest slot of each family present in the lock, for the stale-pin rule.
    newest = {}
    for name, version, _deps in packages:
        if name in FAMILIES and version:
            family = name  # the package *is* the family (windows-sys, ...)
            newest[family] = max(newest.get(family, "0"), version,
                                 key=version_tuple)

    # Rule 1: gpu-allocator and its wgpu-hal users must agree on `windows`.
    for group in allocator_groups(packages):
        slots = {}
        for idx in group:
            name, version, deps = packages[idx]
            for ref in deps:
                parsed = family_of(ref)
                if parsed and parsed[0] == "windows":
                    slots[f"{name} {version}"] = parsed[1]
        if len(set(slots.values())) > 1:
            listed = ", ".join(f"{label}: {slot}" for label, slot in slots.items())
            problems.append(
                f"gpu-allocator and wgpu-hal reference different windows slots ({listed}); "
                "they share types through that crate, so Windows builds break in "
                "wgpu-hal's dx12 backend. Edit the refs to the same (highest) "
                "version in Cargo.lock.")

    # Rule 2: minimum pins, ignored once the lock genuinely moved past them.
    for name, version, deps in packages:
        rule = MINIMUMS.get(name)
        if not rule:
            continue
        family, minimum, major = rule
        if major is not None and version_tuple(version)[0] != major:
            continue  # e.g. rustix 0.38 legitimately pins windows-sys 0.59
        if version_tuple(newest.get(family, "0")) < version_tuple(minimum):
            continue  # whole lock moved past this pin (intentional upgrade)
        for ref in deps:
            parsed = family_of(ref)
            if parsed and parsed[0] == family and \
                    version_tuple(parsed[1]) < version_tuple(minimum):
                problems.append(
                    f"{name} {version} references {family} {parsed[1]} but "
                    f"{minimum}+ is pinned on main and a slot that new is "
                    "still in the lock (cargo's partial re-resolution demoted "
                    f"it). Edit the ref in Cargo.lock back to {family} "
                    f"{minimum} (or newer); `cargo update --precise` cannot "
                    "repair this.")

    return problems


def _ref_key(ref: str, name_versions: dict[str, list[str]]) -> list[tuple[str, str]]:
    """Resolve a dependency ref string to target (name, version) package key(s)."""
    parts = ref.split()
    if not parts:
        return []
    if len(parts) == 1:
        return [(parts[0], v) for v in name_versions.get(parts[0], [])]
    return [(parts[0], parts[1])]


def apply_fixes(lines: list[str], lock: Path) -> tuple[list[str], list[str]]:
    """Return (new_lines, change_descriptions) or raise FixError without modifying disk."""
    blocks = parse_lock_lines(lines)
    slots_by_family: dict[str, list[str]] = {}
    for blk in blocks:
        if blk.name in FAMILIES and blk.version:
            slots_by_family.setdefault(blk.name, []).append(blk.version)
    newest = {
        family: max(versions, key=version_tuple)
        for family, versions in slots_by_family.items()
    }

    # line_idx -> (family, orig_ver, new_ver, pkg_label)
    line_edits: dict[int, tuple[str, str, str, str]] = {}

    # Rule 2 fixes: crates in MINIMUMS.
    for blk in blocks:
        rule = MINIMUMS.get(blk.name)
        if not rule:
            continue
        family, minimum, major = rule
        if major is not None and version_tuple(blk.version)[0] != major:
            continue
        if version_tuple(newest.get(family, "0")) < version_tuple(minimum):
            continue
        family_deps = [
            (line_idx, parsed[1])
            for line_idx, ref in blk.deps
            if (parsed := family_of(ref)) and parsed[0] == family
        ]
        if not any(version_tuple(ver) < version_tuple(minimum)
                   for _, ver in family_deps):
            continue
        if len(family_deps) > 1:
            raise FixError(
                f"cannot fix {blk.name} {blk.version}: multiple {family} "
                "references make the repair ambiguous")
        min_vt = version_tuple(minimum)
        min_epoch = semver_epoch(minimum)
        candidates = [
            v for v in slots_by_family.get(family, [])
            if semver_epoch(v) == min_epoch and version_tuple(v) >= min_vt
        ]
        if not candidates:
            raise FixError(
                f"cannot fix {blk.name} {blk.version}: no {family} slot "
                f"compatible with {minimum} exists in {lock}")
        if len(candidates) > 1:
            raise FixError(
                f"cannot fix {blk.name} {blk.version}: ambiguous {family} "
                f"slots for {minimum} in {lock}: {', '.join(candidates)}")
        target = candidates[0]
        line_idx, orig_ver = family_deps[0]
        line_edits[line_idx] = (family, orig_ver, target, f"{blk.name} {blk.version}")

    # Rule 1 fixes: gpu-allocator and its wgpu-hal users must agree on `windows`.
    packages = [(b.name, b.version, [r for _, r in b.deps]) for b in blocks]
    for group in allocator_groups(packages):
        members: list[tuple[int, str, str, str]] = []  # (line, orig, effective, label)
        for blk in (blocks[idx] for idx in group):
            win_deps = [
                (line_idx, parsed[1])
                for line_idx, ref in blk.deps
                if (parsed := family_of(ref)) and parsed[0] == "windows"
            ]
            if not win_deps:
                continue
            if len(win_deps) > 1:
                raise FixError(
                    f"cannot align {blk.name} {blk.version}: multiple windows "
                    "references make the repair ambiguous")
            line_idx, orig_ver = win_deps[0]
            eff_ver = line_edits[line_idx][2] if line_idx in line_edits else orig_ver
            members.append((line_idx, orig_ver, eff_ver, f"{blk.name} {blk.version}"))
        if len({eff for _, _, eff, _ in members}) < 2:
            continue
        higher = max((eff for _, _, eff, _ in members), key=version_tuple)
        matches = slots_by_family.get("windows", []).count(higher)
        if matches != 1:
            state = "slot does not exist" if matches == 0 else "slot is ambiguous"
            listed = ", ".join(f"{label}: {eff}" for _, _, eff, label in members)
            raise FixError(
                f"cannot align gpu-allocator and wgpu-hal ({listed}): "
                f"windows {higher} {state} in {lock}")
        for line_idx, orig_ver, eff_ver, label in members:
            if eff_ver != higher:
                line_edits[line_idx] = ("windows", orig_ver, higher, label)

    # Drop any no-op edits where final version equals original version.
    line_edits = {
        idx: edit for idx, edit in line_edits.items() if edit[1] != edit[2]
    }

    if not line_edits:
        # No edits planned; verify the lockfile passes as-is.
        packages = [(b.name, b.version, [r for _, r in b.deps]) for b in blocks]
        remaining = find_problems(packages)
        if remaining:
            raise FixError(
                "remaining windows-family lock problems could not be repaired:\n  - "
                + "\n  - ".join(remaining))
        return list(lines), []

    # Build effective ref map and check for orphaned old slots.
    ref_replacements: dict[int, str] = {
        idx: f"{fam} {new_ver}" for idx, (fam, _, new_ver, _) in line_edits.items()
    }
    changed_old_slots = {(fam, orig_ver) for fam, orig_ver, _, _ in line_edits.values()}

    name_counts_before: dict[str, int] = {}
    name_versions: dict[str, list[str]] = {}
    key_to_blocks: dict[tuple[str, str], list[int]] = {}
    for b_idx, blk in enumerate(blocks):
        name_counts_before[blk.name] = name_counts_before.get(blk.name, 0) + 1
        if blk.version:
            name_versions.setdefault(blk.name, []).append(blk.version)
            key_to_blocks.setdefault((blk.name, blk.version), []).append(b_idx)

    removed_blocks: set[int] = set()
    queue = deque(changed_old_slots)
    while queue:
        key = queue.popleft()
        candidates = [i for i in key_to_blocks.get(key, []) if i not in removed_blocks]
        if len(candidates) != 1:
            continue
        b_idx = candidates[0]
        blk = blocks[b_idx]
        if blk.source is None and key not in changed_old_slots:
            continue

        # Count incoming references across all remaining packages.
        referenced = False
        for o_idx, other in enumerate(blocks):
            if o_idx in removed_blocks:
                continue
            for l_idx, raw_ref in other.deps:
                eff_ref = ref_replacements.get(l_idx, raw_ref)
                if key in _ref_key(eff_ref, name_versions):
                    referenced = True
                    break
            if referenced:
                break
        if referenced:
            continue

        removed_blocks.add(b_idx)
        for _, dep_ref in blk.deps:
            for target_key in _ref_key(dep_ref, name_versions):
                queue.append(target_key)

    # If pruning reduced a package name from >1 versions to 1, drop version
    # suffixes on refs to it to match Cargo's canonical Cargo.lock format.
    if removed_blocks:
        name_counts_after: dict[str, int] = {}
        for b_idx, blk in enumerate(blocks):
            if b_idx not in removed_blocks:
                name_counts_after[blk.name] = name_counts_after.get(blk.name, 0) + 1
        collapsed_names = {
            name for name, count in name_counts_after.items()
            if count == 1 and name_counts_before.get(name, 0) > 1
        }
        if collapsed_names:
            for b_idx, blk in enumerate(blocks):
                if b_idx in removed_blocks:
                    continue
                for l_idx, raw_ref in blk.deps:
                    eff_ref = ref_replacements.get(l_idx, raw_ref)
                    parts = eff_ref.split()
                    if len(parts) >= 2 and parts[0] in collapsed_names:
                        ref_replacements[l_idx] = parts[0]

    # Render updated lines preserving original formatting and order.
    drop_lines: set[int] = set()
    for b_idx in removed_blocks:
        drop_lines.update(range(blocks[b_idx].start, blocks[b_idx].end))

    new_lines: list[str] = []
    for idx, line in enumerate(lines):
        if idx in drop_lines:
            continue
        if idx in ref_replacements:
            suffix = "," if line.endswith(",") else ""
            new_lines.append(f' "{ref_replacements[idx]}"{suffix}')
        else:
            new_lines.append(line)

    if removed_blocks:
        while new_lines and new_lines[-1] == "":
            new_lines.pop()

    # Re-check the resulting lockfile before accepting it.
    new_blocks = parse_lock_lines(new_lines)
    new_packages = [(b.name, b.version, [r for _, r in b.deps]) for b in new_blocks]
    remaining = find_problems(new_packages)
    if remaining:
        raise FixError(
            "re-check failed after applying fixes:\n  - "
            + "\n  - ".join(remaining))

    changes = [
        f"{label}: {fam} {orig} -> {new}"
        for _, (fam, orig, new, label) in sorted(line_edits.items())
    ]
    for b_idx in sorted(removed_blocks):
        blk = blocks[b_idx]
        changes.append(f"removed orphaned package {blk.name} {blk.version}")
    return new_lines, changes


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(
        description="Check (and optionally repair) windows-family refs in Cargo.lock."
    )
    parser.add_argument(
        "--fix",
        action="store_true",
        help="Repair demoted refs back to the matching slot in Cargo.lock.",
    )
    parser.add_argument(
        "lock",
        nargs="?",
        default=None,
        help="Path to Cargo.lock (defaults to repo root Cargo.lock).",
    )
    args = parser.parse_args(argv)
    lock = Path(args.lock) if args.lock is not None else \
        Path(__file__).resolve().parents[1] / "Cargo.lock"

    if not args.fix:
        packages = list(parse_lock(lock))
        problems = find_problems(packages)
        if problems:
            print(f"check-windows-lock: {lock} has demoted windows-family refs:",
                  file=sys.stderr)
            for problem in problems:
                print(f"  - {problem}", file=sys.stderr)
            return 1
        print(f"check-windows-lock: {lock} ok "
              f"({len(packages)} packages, windows slots coherent)")
        return 0

    raw_text = lock.read_text(encoding="utf-8")
    newline = "\r\n" if "\r\n" in raw_text else "\n"
    had_trailing_nl = raw_text.endswith(("\n", "\r"))
    lines = raw_text.splitlines()

    try:
        new_lines, changes = apply_fixes(lines, lock)
    except FixError as exc:
        print(f"check-windows-lock: {exc}", file=sys.stderr)
        return 1

    if changes:
        out_text = newline.join(new_lines)
        if had_trailing_nl and new_lines:
            out_text += newline
        lock.write_text(out_text, encoding="utf-8")
        print(f"check-windows-lock: fixed {lock}:")
        for change in changes:
            print(f"  - {change}")
    else:
        packages = list(parse_lock(lock))
        print(f"check-windows-lock: {lock} ok "
              f"({len(packages)} packages, windows slots coherent)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
