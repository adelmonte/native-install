# native-install: plan

Parked 2026-12-21. Not started; nothing here is built yet.

## What it is

A bootable ISO that gets someone from bare metal to a working tty, and no further. Close to the Arch ISO
in spirit: boot, partition, install, reboot. After that the user follows the getting-started guide on
their own: run buildbot locally and rebuild everything for their CPU (Gentoo style), become a client of
a build server, or stay on the seed. Pain in the ass or not, that's theirs.

Not a desktop distro. No DE, no opinionated userspace. Their DE is their problem.

## Decisions so far

- **Gentoo-style core, minimal.** The ISO carries just enough to boot, get online and build.
- **Generic seed binaries.** The one exception to "no generic builds": a seed repo of the base set
  only, built generically, replaced by the user's own builds if they rebuild. Like Gentoo's stage3.
- **No public tree.** The build files for the seed set ship on the ISO. buildbot bumps versions on its
  own from upstream; the user's tree drifts from ours after day one, and that's accepted.
- **The installer doesn't pick a build mode.** No buildbot setup during install. The user ends at a tty
  and configures building (local buildbot, client of a server, or nothing) from the guide.
- **init-sv is the base's init.** Everything init-specific in native and buildbot is a setting
  (`never`, `stand_in`, `services`, `service_dirs`, `strip_unserviced_units`), so another init stays
  possible; the defaults are init-sv's.

## The install, as a user sees it

1. Boot the ISO to a root tty.
2. Get online (Ethernet automatic; Wi-Fi with iwd).
3. Partition: guided, or by hand with fdisk/parted (see Partitioning).
4. `native-install /mnt`: installs the seed base into /mnt from the ISO's own repo (offline).
5. Set root password, user, hostname, timezone, locale (prompted, or flags).
6. Reboot into a tty on generic binaries.

## Partitioning

Copy the idea of archinstall's guided disk setup, written our own way (it's Python, and Python isn't
on this system):

- Guided: pick a disk, wipe it, make ESP (1 GiB, vfat) + root (ext4), optional LUKS on root, optional swap file.
- Manual: the user partitions and mounts under /mnt themselves; `native-install` takes what's mounted.

Guided can come after manual works.

## What native-install does

- `native --root /mnt install native-base <kernel> init-sv init-sv-init <network> ...` from the seed repo.
- Writes `/mnt/etc/fstab` from what's mounted (genfstab's job).
- Writes `/mnt/etc/native.toml` pointing at the seed repo copied onto the disk (`file://`), so the
  system can reinstall/repair offline until the user sets up a real repo.
- Copies the bundled build files to a place the guide points at (e.g. `/var/lib/buildbot/tree` ready
  for `buildbot add`, or `/usr/share/native-install/tree`).
- Boot: a UKI on the ESP, made with the existing UKI tooling (ukigen); an EFI boot entry, no bootloader.
- Enables a minimal set of init-sv services: early, getty@tty1, syslog, the network daemon.
- Users, passwords, hostname, locale, timezone.

## The seed

- **Packages (binaries):** native-base, native-base-devel, a generic kernel with all drivers + firmware,
  init-sv, init-sv-init, native, package-build, buildbot, iwd (or the network daemon), and their
  dependencies. Enough to boot, get online and start building.
- **Build files:** the same set plus everything those need to build (the full build closure), so a
  local buildbot can rebuild every seed package.
- **CPU level:** x86-64-v1 or v2 (open). It's replaced anyway if they rebuild.
- **How it's built:** a buildbot `[[target]]` restricted to the seed set, or a one-off run, per ISO release.

## The ISO

- A live root made with `native --root`, packed as squashfs, booted from a UKI.
- Carries: the live tools (native, native-install, partitioning tools, iwd, an editor), the seed repo,
  the seed's build files, and the signing key.

## Milestones (when this starts)

1. `native-install` script; on the build server, install into a disk image and boot it in QEMU to a tty.
2. Seed repo: the base set built generically.
3. First-boot guide: local buildbot rebuilding the seed for this CPU; client setup. (Wiki pages.)
4. ISO: live root + squashfs + UKI; installing offline from it in QEMU.
5. Guided partitioning.

## Open

- Name of the distro (the ISO, the seed repo, the wiki). "native" is the package manager.
- Seed CPU level: v1 or v2.
- Generic kernel: reuse the build server kernel's all-drivers config, or a separate one.
- Network at the tty: iwd alone, or the user's own network daemon.
- Where bundled build files land on the installed system.

## Way down the line, if ever

- A public, syncable tree.
- USE-flag-like options, e.g. automating init configs per package.
- Porting a large existing collection of build files.
- An opinionated layer (the user's own userspace tools) as an optional set.
