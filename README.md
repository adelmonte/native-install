# native-install

Installs native from its ISO, and the two helpers an install and a repair need:

| Program | Does |
|---|---|
| `native-install` | A menu, or `--config install.toml`: partitions, formats, installs and makes the system bootable |
| `native-chroot <root> [command]` | A shell or a command inside an installed system, with `/proc`, `/sys`, `/dev`, `/run`, `/tmp`, the EFI partition and the EFI variables there |
| `native-boot` | A boot image and a rescue image per kernel (with ukigen), and a firmware boot entry for each. A boot loader is optional |

```sh
native-install                                  # the menu
native-install --config install.toml            # asks for the disk's name and the passwords
native-install --config install.toml --dry-run  # prints every step, runs none, needs no root
native-install --config install.toml --yes      # asks nothing: see examples/vm.toml
```

The menu starts with what `/etc/native-install.toml` says, when that file is there (`--start` names another): a config or part of one, without its passwords. The desktop ISO brings one that picks its desktop. Everything in it can be changed in the menu.

## How it stays safe

The choices are turned into a list of steps before anything runs: commands with their arguments, and files with their text. `--dry-run` prints that list, and an install runs the same one.

- Nothing is written until the disk's name is typed, or `--yes` is given with `--config`.
- A disk is refused when anything on it is mounted, used as swap or held by LUKS, LVM or RAID, when it holds the native ISO, when it's read-only, and when it's too small.
- The disk is read again right before the first write: another size, serial, model or partition list stops the install. New partitions are checked to be where they should be before one is formatted.
- "Use free space" only adds partitions. An EFI partition already there is mounted, never formatted; one under 512 MiB is left alone and a new one is made.
- A package the ISO's repo doesn't have, or a command that's missing, stops the install before it starts.
- The first step that fails ends the install, is named, and what was mounted is unmounted.
- Passwords and the LUKS passphrase only go to a command's stdin. They aren't in arguments, the log, `--dry-run` or a saved config.
- No command goes through a shell.

## Keys for unattended installs

Besides the documented keys: `passphrase_file` under `[disk]`, and `root_password_hash` or `lock_root = true` under `[system]`. `--yes` refuses to start when a password or the passphrase is missing.

## Tested

- Unit tests (`cargo test --release`), which run whole plans against a stand-in for the machine.
- `--dry-run` of several configs against made-up disks.
- The sfdisk scripts of both layouts, and the mkfs.fat, mkfs.ext4 and mkswap commands, on image files.
- The menu in a terminal, with `--dry-run`: drawn and left. Its choices are unit-tested.
- native-chroot in an unprivileged user namespace.
- ukigen with the settings native-boot writes.

- An unattended install from the console ISO in a virtual machine (native-iso's `vm/test`: Base, init-sv, ext4, whole disk, UEFI), and the first start of the result up to its login prompt.
- The menu, from the desktop ISO in a virtual machine (native-iso's `vm/desktop --install`): its own start choices, ext4, whole disk, UEFI, once plain and once on LUKS; then a login that starts the desktop.

Not tested yet: an install on a real machine, LUKS, btrfs, xfs, "use free space" on a real disk, any install with an init other than init-sv, and the build server choices. The boot files of dinit, OpenRC, runit and s6 (init-boot, in native-iso) have been started and shut down as process 1 of a container only.

## On an installed system

`native-install desktop` lists the desktops there are profiles for, and `sudo native-install desktop NAME` sets one up on a system that's installed already: its packages, its login screen or the lines that start it on tty1, its services, and elogind or the build of libseat that the init needs. `--dry-run` prints the steps. A file of yours that's in the way stays, or is kept as `.bak` where the desktop can't do without its own.

## Boot loaders

None is needed: the firmware starts the boot images itself. `boot_loader` under `[system]` (Boot loader in the menu) installs Limine, GRUB, rEFInd or systemd-boot. On an installed system, install its package, name it in `/etc/native-boot.toml` and run `sudo native-boot`:

```toml
loader = "limine"   # none, limine, grub, refind or systemd-boot
timeout = 5         # seconds the menu waits
```

native-boot puts the loader on the EFI partition, first in the boot order, and writes its menu from the installed kernels, again after every kernel update. A menu file of your own, one without native-boot's first line, is left alone. The entries that start the images directly stay in the firmware's menu.

## The build server

With the build server on "this machine", the installer names its repo and trusts its key, so `native update` takes what buildbot builds. `now = true` under `[build]` ("This machine, now" in the menu) rebuilds everything before the first boot.

`tree = "https://…"` under `[build]` is the git address of a tree of build files for that buildbot to follow, and `add = ["@multimedia", "hexyl"]` names packages and bundles from it to build. A desktop that isn't on the ISO is added the same way. Both need the network during the install.

`index = "https://…/index.toml"` under `[build]` is the list of build files native's search and install read on the new system (`tree_index` in `/etc/native.toml`). Unset, it is the official tree's; `index = ""` leaves it out. The hub's user submissions are offered as a second list, commented out.

## Building

`cargo build --release`. `packaging/package.build` makes one package per program.

GPL-3.0-or-later.
