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
  1. gpu-allocator and wgpu-hal must reference the *same* `windows` version.
     Both accept the same wide range in practice, so a split means a partial
     re-resolution bug and broken Windows builds.
  2. Every crate listed in MINIMUMS must reference a windows-family slot at
     least as new as the pin recorded here (main's values at the time of
     #463) — but only while the lock still contains a slot that new. When the
     whole lock has genuinely moved past a pin (an intentional upgrade), the
     stale pin is ignored. An intentional *downgrade* below a pin should
     update the table in the same commit, with a comment.

Usage: python3 scripts/check-windows-lock.py [path/to/Cargo.lock]
"""

import re
import sys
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


def version_tuple(version: str):
    """'0.61.2' -> (0, 61, 2); tolerates pre-release suffixes."""
    return tuple(int(p) for p in re.split(r"[.\-+]", version)[:3] if p.isdigit())


def parse_lock(path: Path):
    """Yield (name, version, [dependency refs]) for every [[package]] block."""
    name = version = None
    deps = None
    for line in path.read_text(encoding="utf-8").splitlines():
        if line == "[[package]]":
            if name is not None:
                yield name, version, deps
            name, version, deps = None, None, []
        elif deps is not None:
            m = re.match(r'^name = "(.*)"$', line)
            if m:
                name = m.group(1)
                continue
            m = re.match(r'^version = "(.*)"$', line)
            if m:
                version = m.group(1)
                continue
            m = re.match(r'^ "(.*)"[,]?$', line)
            if m:
                deps.append(m.group(1))
                continue
            if line.startswith("["):
                # Any other section ends the package block.
                if name is not None:
                    yield name, version, deps
                name, version, deps = None, None, None
    if name is not None:
        yield name, version, deps


def family_of(ref: str):
    """'windows-sys 0.61.2' -> ('windows-sys', '0.61.2'); None if not ours."""
    for family in FAMILIES:
        if ref.startswith(family + " "):
            return family, ref.split(" ", 1)[1]
    return None


def main() -> int:
    lock = Path(sys.argv[1] if len(sys.argv) > 1 else
                Path(__file__).resolve().parents[1] / "Cargo.lock")
    packages = list(parse_lock(lock))
    problems = []

    # Newest slot of each family present in the lock, for the stale-pin rule.
    newest = {}
    for name, version, deps in packages:
        if name in FAMILIES and version:
            family = name  # the package *is* the family (windows-sys, ...)
            newest[family] = max(newest.get(family, "0"), version,
                                 key=version_tuple)

    # Rule 1: gpu-allocator and wgpu-hal must agree on their `windows` slot.
    windows_refs = {}
    for name, version, deps in packages:
        if name in ("gpu-allocator", "wgpu-hal"):
            for ref in deps:
                parsed = family_of(ref)
                if parsed and parsed[0] == "windows":
                    windows_refs[name] = parsed[1]
    if len(windows_refs) == 2 and windows_refs["gpu-allocator"] != windows_refs["wgpu-hal"]:
        problems.append(
            "gpu-allocator and wgpu-hal reference different windows slots "
            f"({windows_refs['gpu-allocator']} vs {windows_refs['wgpu-hal']}); "
            "they share types through that crate, so Windows builds break in "
            "wgpu-hal's dx12 backend. Edit both refs to the same (higher) "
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

    if problems:
        print(f"check-windows-lock: {lock} has demoted windows-family refs:",
              file=sys.stderr)
        for problem in problems:
            print(f"  - {problem}", file=sys.stderr)
        return 1
    print(f"check-windows-lock: {lock} ok "
          f"({len(packages)} packages, windows slots coherent)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
