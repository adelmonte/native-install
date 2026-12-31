//! The whole install as a list of steps, made from the choices before
//! anything runs. --dry-run prints the list; an install runs the same one.
//! A plan holds no secret: a command that reads one names which.

use crate::config::{Config, Filesystem, Init, Layout, Loader, Server, Swap};
use crate::disks::{self, Disk, GIB, MIB, Placement, Slot, human};
use crate::machine::Machine;
use crate::profile::Profile;
use anyhow::{Context, Result, bail};
use std::collections::BTreeMap;

pub const ROOT: &str = "/mnt";
const SEED: &str = "/var/lib/native/seed";
/// The official tree's list of build files: what native's search and install read unless told otherwise.
const OFFICIAL_INDEX: &str = "https://git.nativelinux.io/native/tree/raw/master/index.toml";
/// The hub's user submissions, as a list of build files: offered, commented out.
const SUBMISSIONS_INDEX: &str = "https://nativelinux.io/packages/submissions/index.toml";
/// Where buildbot publishes, and the keys native trusts: the ISO's, and those with buildbot's own.
const LOCAL_REPO: &str = "/var/lib/buildbot/repo";
const KEYRING: &str = "/etc/native/keys/buildbot.gpg";
const LOCAL_KEYRING: &str = "/etc/native/keys/local.gpg";
/// The smallest root for a console system, and for a desktop.
const MIN_BASE: u64 = 8 * GIB;
const MIN_DESKTOP: u64 = 20 * GIB;
/// Room the boot images need on an ESP that was already there.
const ESP_FREE_MIB: u64 = 400;

#[derive(Debug, Clone, PartialEq)]
pub enum SecretRef {
    Luks,
    Root,
    /// Its place in [[users]].
    User(usize),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Input {
    None,
    /// Shown by --dry-run and the log.
    Text(String),
    /// The passphrase as it is, or "name:password" for chpasswd.
    Secret(SecretRef),
}

/// A piece of a file's text.
#[derive(Debug, Clone, PartialEq)]
pub enum Piece {
    Text(String),
    /// The UUID blkid reads from this device when the file is written.
    Uuid(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Read the disk again: stop unless it's still the one the plan was made
    /// for, unchanged and not in use.
    CheckDisk(Box<Disk>),
    /// Stop unless this partition is where the plan put it.
    CheckPart(Slot),
    CheckFree { path: String, mib: u64 },
    Run { argv: Vec<String>, input: Input, may_fail: bool },
    Write { path: String, text: Vec<Piece>, mode: u32, append: bool },
    /// Give buildbot the build file of every installed package (name to
    /// build file's name): what's installed is only known then.
    AddBuildFiles(BTreeMap<String, String>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    pub title: &'static str,
    pub detail: String,
    pub actions: Vec<Action>,
}

#[derive(Debug, Clone)]
pub struct Plan {
    pub steps: Vec<Step>,
    /// Undoes the mounts, when a step fails and when the user leaves.
    pub unmount: Vec<Vec<String>>,
    /// The disk it changes; none for the manual layout.
    pub disk: Option<Disk>,
    /// What the user types to go ahead.
    pub confirm: String,
    pub warning: Vec<String>,
    /// Told at the end.
    pub notes: Vec<String>,
}

fn args<S: AsRef<str>>(a: &[S]) -> Vec<String> {
    a.iter().map(|s| s.as_ref().to_string()).collect()
}

fn run<S: AsRef<str>>(argv: &[S]) -> Action {
    Action::Run { argv: args(argv), input: Input::None, may_fail: false }
}

/// A command whose failure is told at the end, and doesn't stop the install.
fn try_run<S: AsRef<str>>(argv: &[S]) -> Action {
    Action::Run { argv: args(argv), input: Input::None, may_fail: true }
}

fn feed<S: AsRef<str>>(argv: &[S], input: Input) -> Action {
    Action::Run { argv: args(argv), input, may_fail: false }
}

fn chroot(argv: &[&str]) -> Vec<String> {
    let mut v = args(&["native-chroot", ROOT]);
    v.extend(args(argv));
    v
}

fn write(path: &str, text: impl Into<String>) -> Action {
    Action::Write { path: format!("{ROOT}{path}"), text: vec![Piece::Text(text.into())], mode: 0o644, append: false }
}

fn uuid_text(path: &str, text: Vec<Piece>) -> Action {
    Action::Write { path: format!("{ROOT}{path}"), text, mode: 0o644, append: false }
}

/// The system's filesystems once they're made.
struct Target {
    esp: String,
    /// The filesystem's device: the partition, or /dev/mapper/<name>.
    root: String,
    fstype: String,
    subvol: Option<String>,
    /// The encrypted partition, and the name it opens under.
    luks: Option<(String, String)>,
    /// fstab's lines past root and /boot.
    more: Vec<crate::machine::Mount>,
}

const SUBVOLUMES: [(&str, &str); 4] = [("@", "/"), ("@home", "/home"), ("@log", "/var/log"), ("@cache", "/var/cache")];

/// init-sv's own boot services, from the examples its package ships. Not its
/// examples for daemons: those name programs native has its own of.
const BOOT_SERVICES: [&str; 25] = [
    "binfmt", "console-font", "crypttab", "device-nodes", "early", "filesystems", "fsck-root", "getty@", "hardware-clock", "hostname", "iwd", "kernel-filesystems", "kernel-modules", "keymap",
    "login-records", "loopback", "random-seed", "rc-local", "root-rw", "swap", "sysctl", "sysusers", "tmpfiles", "udev-settle", "udev-trigger",
];

// With zswap on too, everything would be compressed twice.
const ZRAM_ON: &str = "[ ! -e /sys/module/zswap/parameters/enabled ] || echo N > /sys/module/zswap/parameters/enabled
modprobe zram num_devices=1
echo zstd > /sys/block/zram0/comp_algorithm
echo $(( $(awk '/MemTotal/ {print $2}' /proc/meminfo) / 2 ))K > /sys/block/zram0/disksize
mkswap -L zram0 /dev/zram0
swapon -p 100 /dev/zram0
# Swap in RAM is cheap: use it sooner, and a page at a time.
echo 180 > /proc/sys/vm/swappiness
echo 0 > /proc/sys/vm/page-cluster
";

fn base(profiles: &[Profile]) -> &Profile {
    &profiles[0]
}

pub fn profile<'a>(c: &Config, profiles: &'a [Profile]) -> Result<&'a Profile> {
    profiles.iter().find(|p| p.id == c.install.profile).with_context(|| {
        let ids: Vec<&str> = profiles.iter().map(|p| p.id.as_str()).collect();
        format!("no profile {:?}; there is {}", c.install.profile, ids.join(", "))
    })
}

fn push(list: &mut Vec<String>, items: &[String]) {
    for i in items {
        if !list.contains(i) {
            list.push(i.clone());
        }
    }
}

/// The profile's own packages this ISO doesn't have: a build server builds
/// them after the install.
pub fn queued(c: &Config, m: &Machine, profiles: &[Profile]) -> Result<Vec<String>> {
    let p = profile(c, profiles)?;
    if p.id == "base" || m.repo.is_none() {
        return Ok(vec![]);
    }
    if p.packages.iter().all(|n| m.has(n)) { Ok(vec![]) } else { Ok(p.packages.clone()) }
}

fn init_packages(init: Init) -> Vec<String> {
    args(match init {
        Init::InitSv => &["init-sv", "init-sv-init", "session-daemon"][..],
        Init::Systemd => &["systemd", "systemd-sysvcompat", "dbus"],
        Init::Dinit => &["dinit", "dinit-init", "session-daemon"],
        Init::Openrc => &["openrc", "openrc-init", "session-daemon"],
        Init::Runit => &["runit", "runit-init", "session-daemon"],
        Init::S6 => &["s6", "s6-rc", "s6-linux-init", "s6-init", "session-daemon"],
    })
}

/// What a profile needs to be given the screen, and to suspend and shut down.
pub fn seat_packages(init: Init, p: &Profile) -> Vec<String> {
    let mut out = vec![];
    if init != Init::Systemd && p.logind {
        out.extend(args(&["elogind", "polkit-elogind", "pambase-elogind"]));
    }
    if p.libseat && init == Init::Systemd {
        out.push("seatd-systemd".into());
    } else if p.libseat && p.logind {
        out.push("seatd-elogind".into());
    }
    out
}

/// What starts at boot. `early` is for init-sv: the others' boot has it already; systemd brings its own
/// message bus and session daemon.
pub fn services(c: &Config, m: &Machine, profiles: &[Profile]) -> Result<Vec<String>> {
    let init = c.system.init;
    let mut s = base(profiles).services.clone();
    if queued(c, m, profiles)?.is_empty() {
        let p = profile(c, profiles)?;
        s.retain(|n| !p.replaces.contains(n));
        push(&mut s, &p.services);
        if init != Init::Systemd && p.logind {
            push(&mut s, &args(&["elogind"]));
        }
    }
    if init != Init::Systemd && !s.iter().any(|n| n == "elogind") {
        push(&mut s, &args(&["session-daemon"]));
    }
    if c.disk.swap == Swap::Zram {
        push(&mut s, &args(&["zram"]));
    }
    if c.build.server == Server::Local {
        push(&mut s, &args(&["buildbot"]));
    }
    s.retain(|n| !((n == "early" || n == "dns-daemon") && init != Init::InitSv || n == "bus-daemon" && init == Init::Systemd));
    push(&mut s, &c.install.services_add);
    s.retain(|n| !c.install.services_remove.contains(n));
    Ok(s)
}

pub fn packages(c: &Config, m: &Machine, profiles: &[Profile]) -> Result<Vec<String>> {
    let b = base(profiles);
    let mut p = b.packages.clone();
    if b.microcode {
        push(&mut p, m.microcode.as_slice());
    }
    // Named, since a repo may hold the other init's too: who makes users and temporary files, and whose libudev.
    if c.system.init == Init::Systemd {
        p.retain(|n| n != "bus-daemon" && n != "udev");
        push(&mut p, &args(&["systemd-libs"]));
    } else {
        push(&mut p, &args(&["system-files", "libudev"]));
    }
    push(&mut p, &init_packages(c.system.init));
    if c.system.boot_loader != Loader::None {
        push(&mut p, &args(&[c.system.boot_loader.name()]));
    }
    let fs = match (c.disk.layout, c.disk.filesystem) {
        (Layout::Manual, _) => m.mounts.iter().find(|x| x.at == "/").map_or("ext4", |x| x.fstype.as_str()),
        (_, f) => f.name(),
    };
    push(&mut p, &args(&["dosfstools", match fs {
        "btrfs" => "btrfs-progs",
        "xfs" => "xfsprogs",
        _ => "e2fsprogs",
    }]));
    if c.disk.encrypt || c.disk.layout == Layout::Manual && m.unlocked.is_some() {
        push(&mut p, &args(&["cryptsetup"]));
    }
    if queued(c, m, profiles)?.is_empty() {
        let own = profile(c, profiles)?;
        push(&mut p, &own.packages);
        if own.id != "base" {
            let drivers: Vec<String> = m.vulkan.iter().filter(|d| m.has(d)).cloned().collect();
            push(&mut p, &drivers);
        }
        let seat = seat_packages(c.system.init, own);
        if seat.iter().any(|n| n == "elogind") {
            p.retain(|n| n != "session-daemon");
        }
        push(&mut p, &seat);
    } else if m.has("native-install") {
        push(&mut p, &args(&["native-install"]));
    }
    if c.build.server != Server::Later {
        push(&mut p, &args(&["buildbot"]));
    }
    if c.build.server == Server::Local {
        push(&mut p, &args(&["native-base-devel"]));
    }
    // dns-daemon has a service for init-sv only.
    if c.system.init != Init::InitSv {
        p.retain(|n| n != "dns-daemon");
    }
    push(&mut p, &c.install.packages);
    Ok(p)
}

fn table(pairs: Vec<(&str, toml::Value)>) -> toml::Table {
    pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

fn strings(v: &[&str]) -> toml::Value {
    toml::Value::Array(v.iter().map(|s| toml::Value::String(s.to_string())).collect())
}

fn native_toml(c: &Config, seed: &str, client: bool) -> String {
    let repo = |name: &str, server: &str| toml::Value::Table(table(vec![("name", name.into()), ("server", server.into())]));
    let mut t = toml::Table::new();
    let mut repos = vec![];
    if c.system.init != Init::InitSv {
        t.insert("services".into(), strings(&[]));
        t.insert("protect".into(), strings(&["glibc", "bash", "native", c.system.init.name()]));
    }
    // Where several packages would do, in a repo that has more than the ISO's.
    let mut prefer = vec!["noto-fonts", "noto-fonts-emoji", "pipewire-jack", "wireplumber", "mesa", "ffmpeg"];
    prefer.extend(match c.system.init {
        Init::Systemd => &["systemd-libs", "polkit-systemd", "seatd-systemd", "dbus"][..],
        _ => &["libudev", "udev", "system-files", "seatd", "polkit-elogind", "libdbus"],
    });
    t.insert("prefer".into(), strings(&prefer));
    let index = c.build.index.as_deref().unwrap_or(OFFICIAL_INDEX);
    t.insert("tree_index".into(), strings(&[index][..usize::from(!index.is_empty())]));
    if let (true, Server::Client, Some(url), Some(name), Some(ssh)) = (client, c.build.server, &c.build.repo, c.repo_name(), &c.build.ssh) {
        repos.push(repo(name, url));
        t.insert("buildbot".into(), toml::Value::Table(table(vec![("server", ssh.as_str().into()), ("remote_command", "sudo buildbot".into())])));
    }
    repos.push(repo("native", &format!("file://{seed}")));
    t.insert("repos".into(), toml::Value::Array(repos));
    with_submissions(format!("# native's settings: where packages come from and how they're installed.\n# The repo named native is the seed: the ISO's packages, which never change.\n\n{}", toml::to_string(&t).unwrap_or_default()))
}

/// After the official tree's list, the submissions' list as a choice to make:
/// build files anyone shared, each shown in full before it's built.
fn with_submissions(toml: String) -> String {
    let line = format!("tree_index = [\"{OFFICIAL_INDEX}\"]\n");
    let note = format!("# Also list what people share on the packages site (user submissions, not reviewed by native):\n# tree_index = [\"{OFFICIAL_INDEX}\", \"{SUBMISSIONS_INDEX}\"]\n");
    toml.replacen(&line, &format!("{line}{note}"), 1)
}

fn step(title: &'static str, detail: impl Into<String>, actions: Vec<Action>) -> Step {
    Step { title, detail: detail.into(), actions }
}

fn find_disk<'a>(c: &Config, m: &'a Machine) -> Result<&'a Disk> {
    // A /dev/disk/by-id name is resolved here, once: every step uses the kernel's name.
    let path = std::fs::canonicalize(&c.disk.device).ok().and_then(|p| p.to_str().map(String::from)).unwrap_or_else(|| c.disk.device.clone());
    m.disks.iter().find(|d| d.path == path).with_context(|| {
        let names: Vec<&str> = m.disks.iter().map(|d| d.path.as_str()).collect();
        match m.disks.iter().find(|d| d.parts.iter().any(|p| p.path == path)) {
            Some(d) => format!("{path} is a partition; name the whole disk, {}", d.path),
            None => format!("there is no disk {path}; there is {}", names.join(", ")),
        }
    })
}

/// Partition, encrypt, format and mount.
fn disk_steps(c: &Config, disk: &Disk, at: &Placement) -> (Vec<Step>, Target) {
    let mut steps = vec![];
    let part = |s: &Slot| if s.new { human(s.size) } else { format!("{}, kept", human(s.size)) };
    steps.push(step(
        "partition",
        format!("{}: ESP {}, root {}", disk.path, part(&at.esp), part(&at.root)),
        vec![
            Action::CheckDisk(Box::new(disk.clone())),
            feed(&at.sfdisk, Input::Text(at.script.clone())),
            run(&["udevadm", "settle"]),
            Action::CheckPart(at.esp.clone()),
            Action::CheckPart(at.root.clone()),
        ],
    ));
    let mut root = at.root.path.clone();
    let mut luks = None;
    if c.disk.encrypt {
        // --key-file - reads the passphrase from stdin, to its end.
        steps.push(step(
            "encrypt",
            format!("LUKS2 on {root}"),
            vec![
                feed(&["cryptsetup", "luksFormat", "--type", "luks2", "--batch-mode", "--key-file", "-", &root], Input::Secret(SecretRef::Luks)),
                feed(&["cryptsetup", "open", "--key-file", "-", &root, "root"], Input::Secret(SecretRef::Luks)),
            ],
        ));
        luks = Some((root, "root".to_string()));
        root = "/dev/mapper/root".into();
    }
    let fs = c.disk.filesystem;
    let mut format = vec![];
    if at.esp.new {
        format.push(run(&["mkfs.fat", "-F", "32", &at.esp.path]));
    }
    format.push(run(&[&format!("mkfs.{}", fs.name()), &root]));
    let esp = if at.esp.new { format!("vfat {}, ", at.esp.path) } else { String::new() };
    steps.push(step("format", format!("{esp}{} {root}", fs.name()), format));

    let mut mount = vec![];
    if fs == Filesystem::Btrfs {
        mount.push(run(&["mount", &root, ROOT]));
        for (name, _) in SUBVOLUMES {
            mount.push(run(&["btrfs", "subvolume", "create", &format!("{ROOT}/{name}")]));
        }
        mount.push(run(&["umount", ROOT]));
        for (name, at) in SUBVOLUMES {
            mount.push(run(&["mount", "--mkdir", "-o", &format!("subvol={name},{BTRFS_OPTIONS}"), &root, format!("{ROOT}{at}").trim_end_matches('/')]));
        }
    } else {
        mount.push(run(&["mount", &root, ROOT]));
    }
    mount.push(run(&["mount", "--mkdir", "-o", "fmask=0077,dmask=0077", &at.esp.path, &format!("{ROOT}/boot")]));
    if !at.esp.new {
        mount.push(Action::CheckFree { path: format!("{ROOT}/boot"), mib: ESP_FREE_MIB });
    }
    steps.push(step("mount", format!("{ROOT}, {ROOT}/boot"), mount));
    let btrfs = fs == Filesystem::Btrfs;
    let more = if btrfs { SUBVOLUMES[1..].iter().map(|(n, at)| crate::machine::Mount { at: at.to_string(), device: root.clone(), fstype: "btrfs".into(), subvol: Some(n.to_string()) }).collect() } else { vec![] };
    (steps, Target { esp: at.esp.path.clone(), root, fstype: fs.name().into(), subvol: btrfs.then(|| "@".to_string()), luks, more })
}

const BTRFS_OPTIONS: &str = "compress=zstd:1,noatime";

fn manual_target(m: &Machine) -> Result<Target> {
    let at = |p: &str| m.mounts.iter().find(|x| x.at == p);
    let root = at("/").with_context(|| format!("nothing is mounted at {ROOT}: mount the new system's filesystems there first"))?;
    let esp = at("/boot").with_context(|| format!("nothing is mounted at {ROOT}/boot: mount the EFI system partition there"))?;
    if esp.fstype != "vfat" {
        bail!("{ROOT}/boot is {}, not the EFI system partition (vfat)", esp.fstype);
    }
    if !["ext4", "btrfs", "xfs"].contains(&root.fstype.as_str()) {
        bail!("{ROOT} is {}: root has to be ext4, btrfs or xfs", root.fstype);
    }
    Ok(Target {
        esp: esp.device.clone(),
        root: root.device.clone(),
        fstype: root.fstype.clone(),
        subvol: root.subvol.clone(),
        luks: m.unlocked.clone(),
        more: m.mounts.iter().filter(|x| x.at != "/" && x.at != "/boot").cloned().collect(),
    })
}

fn fstab(c: &Config, t: &Target) -> Vec<Piece> {
    let mut out = vec![Piece::Text("# <device>  <mount>  <type>  <options>  <dump> <pass>\n".into())];
    let mut line = |device: &str, at: &str, fstype: &str, options: String, pass: u8| {
        let at = at.replace('\\', "\\134").replace(' ', "\\040").replace('\t', "\\011").replace('\n', "\\012");
        out.push(Piece::Text("UUID=".into()));
        out.push(Piece::Uuid(device.into()));
        out.push(Piece::Text(format!("  {at}  {fstype}  {options}  0 {pass}\n")));
    };
    let options = |fstype: &str, subvol: &Option<String>| match (fstype, subvol) {
        ("btrfs", Some(s)) => format!("rw,subvol={s},{BTRFS_OPTIONS}"),
        ("btrfs", None) => format!("rw,{BTRFS_OPTIONS}"),
        _ => "rw,relatime".to_string(),
    };
    // Only ext4 and vfat have a boot-time check.
    let pass = |fstype: &str, n: u8| if ["ext4", "vfat"].contains(&fstype) { n } else { 0 };
    line(&t.root, "/", &t.fstype, options(&t.fstype, &t.subvol), pass(&t.fstype, 1));
    line(&t.esp, "/boot", "vfat", "rw,relatime,fmask=0077,dmask=0077".into(), 2);
    for m in &t.more {
        line(&m.device, &m.at, &m.fstype, options(&m.fstype, &m.subvol), pass(&m.fstype, 2));
    }
    if c.disk.swap == Swap::File {
        out.push(Piece::Text("/swapfile  none  swap  defaults  0 0\n".into()));
    }
    out
}

fn cmdline(t: &Target) -> Vec<Piece> {
    let mut out = vec![];
    match &t.luks {
        Some((part, name)) => {
            out.push(Piece::Text("rd.luks.name=".into()));
            out.push(Piece::Uuid(part.clone()));
            out.push(Piece::Text(format!("={name} root=/dev/mapper/{name}")));
        }
        None => {
            out.push(Piece::Text("root=UUID=".into()));
            out.push(Piece::Uuid(t.root.clone()));
        }
    }
    if let Some(s) = &t.subvol {
        out.push(Piece::Text(format!(" rootflags=subvol={s}")));
    }
    out.push(Piece::Text(" ro quiet\n".into()));
    out
}

fn install_step(c: &Config, m: &Machine, packages: &[String]) -> Step {
    let iso = m.repo.as_ref().map_or(crate::machine::ISO_REPO.to_string(), |r| r.dir.display().to_string());
    let mask = format!("{ROOT}/etc/native/hooks/90-ukigen-install.toml");
    let mut install = args(&["native", "--root", ROOT, "install", "--yes", "--needed", "--overwrite", "etc/native/*"]);
    install.extend(packages.iter().cloned());
    step(
        "install",
        format!("{} packages and what they need, from the ISO", packages.len()),
        vec![
            run(&["mkdir", "-p", &format!("{ROOT}/etc/native/hooks"), &format!("{ROOT}/var/lib/native")]),
            run(&["cp", "-a", "/etc/native/keys", &format!("{ROOT}/etc/native/")]),
            run(&["cp", "-aT", &iso, &format!("{ROOT}{SEED}")]),
            write("/etc/native.toml", native_toml(c, &iso, false)),
            // ukigen can't make an image before the command line is written: native-boot does it, last.
            run(&["ln", "-sfn", "/dev/null", &mask]),
            Action::Run { argv: install, input: Input::None, may_fail: false },
            run(&["rm", &mask]),
            write("/etc/native.toml", native_toml(c, SEED, true)),
        ],
    )
}

pub fn enable(init: Init, service: &str) -> Vec<Action> {
    // Without these the machine doesn't boot to a login; the rest can be fixed from one.
    let needed = service == "early" || service.starts_with("getty@");
    let go = |argv: Vec<String>| Action::Run { argv, input: Input::None, may_fail: !needed };
    match init {
        Init::InitSv => vec![go(chroot(&["svctrl", "enable", service]))],
        Init::Systemd => vec![go(chroot(&["systemctl", "enable", service]))],
        Init::Dinit => vec![go(chroot(&["dinit-services", "enable", service]))],
        // OpenRC has a link to the template for each of its services.
        Init::Openrc => {
            let link = service.split_once('@').map(|(t, _)| run(&["ln", "-sfn", &format!("{t}@"), &format!("{ROOT}/etc/init.d/{service}")]));
            link.into_iter().chain([go(chroot(&["rc-update", "add", service, "default"]))]).collect()
        }
        Init::Runit => vec![go(chroot(&["runit-services", "enable", service]))],
        Init::S6 => vec![go(chroot(&["s6-services", "enable", service]))],
    }
}

fn zram(init: Init) -> Vec<Action> {
    if init == Init::InitSv {
        return vec![write(
            "/etc/supervisor/zram.toml",
            format!("description = \"Compressed swap in RAM\"\ntype = \"oneshot\"\nrun = [\"sh\", \"-c\", '''\n{ZRAM_ON}''']\nstop = \"swapoff /dev/zram0\"\nneeds = [\"kernel-modules\"]\n"),
        )];
    }
    let script = |path: &str, text: String| Action::Write { path: format!("{ROOT}{path}"), text: vec![Piece::Text(text)], mode: 0o755, append: false };
    let on = "/usr/local/bin/zram-swap";
    let mut out = vec![script(on, format!("#!/bin/sh\n# Compressed swap in RAM, half its size.\nset -e\n{ZRAM_ON}"))];
    let last = match init {
        Init::Systemd => write(
            "/etc/systemd/system/zram.service",
            format!("[Unit]\nDescription=Compressed swap in RAM\n\n[Service]\nType=oneshot\nRemainAfterExit=yes\nExecStart={on}\nExecStop=swapoff /dev/zram0\n\n[Install]\nWantedBy=multi-user.target\n"),
        ),
        Init::Dinit => write("/etc/dinit.d/zram", format!("type = scripted\ncommand = {on}\nstop-command = swapoff /dev/zram0\n")),
        // The command is done at once, and runit wants something that stays.
        Init::Runit => {
            out.push(run(&["mkdir", "-p", &format!("{ROOT}/etc/sv/zram")]));
            out.push(script("/etc/sv/zram/finish", "#!/bin/sh\nswapoff /dev/zram0\n".into()));
            script("/etc/sv/zram/run", format!("#!/bin/sh\n{on} || exit\nexec sleep infinity\n"))
        }
        Init::S6 => {
            out.push(run(&["mkdir", "-p", &format!("{ROOT}/etc/s6-rc/sources/zram")]));
            out.push(write("/etc/s6-rc/sources/zram/type", "oneshot\n"));
            out.push(write("/etc/s6-rc/sources/zram/down", "swapoff /dev/zram0\n"));
            write("/etc/s6-rc/sources/zram/up", format!("{on}\n"))
        }
        _ => script("/etc/init.d/zram", format!("#!/usr/bin/openrc-run\ndescription=\"Compressed swap in RAM\"\nstart() {{ {on}; }}\nstop() {{ swapoff /dev/zram0; }}\n")),
    };
    out.push(last);
    out
}

/// The lines that start a compositor at login, and with init-sv the user's own services.
/// `new`: the user was just made, so no settings of theirs can be in the way.
pub fn user_setup(init: Init, p: &Profile, user: &str, new: bool) -> Result<Vec<Action>> {
    let Some(sess) = &p.session else { return Ok(vec![]) };
    let mut a = vec![];
    let file = format!("/home/{user}/.bash_profile");
    let program = sess.run.split_whitespace().find(|w| *w != "bus" && *w != "run").unwrap_or(&sess.run);
    let run_line = if init == Init::Systemd { sess.run.trim_start_matches("bus run ") } else { &sess.run };
    a.push(Action::Write {
        path: format!("{ROOT}{file}"),
        text: vec![Piece::Text(format!(
            "\n# Start {name} at login on the first console.\nif [ \"$(tty)\" = /dev/tty1 ] && command -v {program} >/dev/null; then\n    export XDG_SESSION_TYPE=wayland XDG_CURRENT_DESKTOP={d} XDG_SESSION_DESKTOP={d}\n    exec {run_line}\nfi\n",
            name = p.name,
            d = sess.desktop
        ))],
        mode: 0o644,
        append: true,
    });
    a.push(Action::Run { argv: chroot(&["chown", &format!("{user}:"), &file]), input: Input::None, may_fail: false });
    if init == Init::InitSv && !p.user_services.is_empty() {
        let home = format!("/home/{user}/.config");
        for (name, service) in &p.user_services {
            a.push(write(&format!("{home}/supervisor/{name}.toml"), toml::to_string(service)?));
            a.push(write(&format!("{home}/supervisor/enabled/{name}"), String::new()));
        }
        if new && sess.config.is_none() {
            a.push(Action::Run { argv: chroot(&["chown", "-R", &format!("{user}:"), &home]), input: Input::None, may_fail: false });
        }
    }
    if let Some((file, text)) = &sess.config
        && (text.starts_with("#!") || init == Init::InitSv && !p.user_services.is_empty())
    {
        let file = format!("/home/{user}/{file}");
        if let Some(base) = &sess.config_base {
            a.push(Action::Run { argv: chroot(&["install", "-Dm644", base, &file]), input: Input::None, may_fail: false });
        }
        a.push(Action::Write {
            path: format!("{ROOT}{file}"),
            text: vec![Piece::Text(text.clone())],
            mode: if text.starts_with("#!") { 0o755 } else { 0o644 },
            append: sess.config_base.is_some(),
        });
        if new {
            a.push(Action::Run { argv: chroot(&["chown", "-R", &format!("{user}:"), &format!("/home/{user}/.config")]), input: Input::None, may_fail: false });
        }
    }
    Ok(a)
}

fn configure_step(c: &Config, m: &Machine, profiles: &[Profile]) -> Result<Step> {
    let s = &c.system;
    let charset = m.charset.as_deref().unwrap_or("UTF-8");
    let mut a = vec![
        run(&["ln", "-sfn", &format!("/usr/share/zoneinfo/{}", s.timezone), &format!("{ROOT}/etc/localtime")]),
        try_run(&["hwclock", "--systohc", "--utc"]),
        Action::Write { path: format!("{ROOT}/etc/locale.gen"), text: vec![Piece::Text(format!("{} {charset}\n", s.locale))], mode: 0o644, append: true },
        Action::Run { argv: chroot(&["locale-gen"]), input: Input::None, may_fail: false },
        write("/etc/locale.conf", format!("LANG={}\n", s.locale)),
        write("/etc/vconsole.conf", format!("KEYMAP={}\n", s.keymap)),
        write("/etc/hostname", format!("{}\n", s.hostname)),
    ];
    // The machine's own resolver where one is installed; else the name servers the ISO was given.
    if services(c, m, profiles)?.iter().any(|n| n == "dns-daemon") {
        a.push(write("/etc/resolv.conf", "nameserver 127.0.0.1\n".to_string()));
    } else if let Some(r) = &m.resolv {
        a.push(write("/etc/resolv.conf", r.clone()));
    }
    for d in &m.networks {
        a.push(run(&["mkdir", "-p", "-m", "700", &format!("{ROOT}{d}")]));
        a.push(run(&["cp", "-aT", d, &format!("{ROOT}{d}")]));
    }
    let password = |hashed: bool, who| Action::Run { argv: chroot(if hashed { &["chpasswd", "-e"] } else { &["chpasswd"] }), input: Input::Secret(who), may_fail: false };
    let p = profile(c, profiles)?;
    // Only who's listed may start a compositor. systemd has logind for that.
    if services(c, m, profiles)?.iter().any(|n| n == "session-daemon") && !c.users.is_empty() {
        let names: Vec<String> = c.users.iter().map(|u| format!("{:?}", u.name)).collect();
        a.push(Action::Run { argv: chroot(&["sed", "-i", &format!("s/^users = .*/users = [{}]/", names.join(", ")), "/etc/session-daemon.toml"]), input: Input::None, may_fail: false });
    }
    for (i, u) in c.users.iter().enumerate() {
        let mut add = vec!["useradd", "-m"];
        let groups = u.groups.join(",");
        if !groups.is_empty() {
            add.extend(["-G", &groups]);
        }
        add.push(&u.name);
        a.push(Action::Run { argv: chroot(&add), input: Input::None, may_fail: false });
        a.push(password(u.password_hash.is_some(), SecretRef::User(i)));
        a.extend(user_setup(s.init, p, &u.name, true)?);
    }
    if queued(c, m, profiles)?.is_empty() {
        a.extend(p.files.iter().map(|(path, text)| write(path, text.clone())));
    }
    a.push(if s.lock_root { Action::Run { argv: chroot(&["passwd", "--lock", "root"]), input: Input::None, may_fail: false } } else { password(s.root_password_hash.is_some(), SecretRef::Root) });
    a.push(run(&["mkdir", "-p", "-m", "750", &format!("{ROOT}/etc/sudoers.d")]));
    a.push(Action::Write { path: format!("{ROOT}/etc/sudoers.d/wheel"), text: vec![Piece::Text("%wheel ALL=(ALL:ALL) ALL\n".into())], mode: 0o440, append: false });

    if s.init == Init::InitSv {
        a.push(run(&["mkdir", "-p", &format!("{ROOT}/etc/supervisor/enabled")]));
        let mut cp = args(&["cp", "--update=none", "-t", &format!("{ROOT}/etc/supervisor")]);
        cp.extend(BOOT_SERVICES.iter().chain(&["udevd"]).map(|s| format!("{ROOT}/usr/share/init-sv/examples/system/{s}.toml")));
        a.push(run(&cp));
    }
    if c.disk.swap == Swap::Zram {
        a.extend(zram(s.init));
    }
    // buildbot is enabled once it's set up.
    let services = services(c, m, profiles)?;
    a.extend(services.iter().filter(|s| *s != "buildbot").flat_map(|n| enable(s.init, n)));
    let users: Vec<&str> = c.users.iter().map(|u| u.name.as_str()).collect();
    Ok(step("configure", format!("{}, {}, {}, {} services", s.hostname, users.join(", "), s.locale, services.len()), a))
}

fn build_step(c: &Config, m: &Machine, profiles: &[Profile]) -> Result<Option<Step>> {
    if c.build.server != Server::Local {
        return Ok(None);
    }
    let march = m.march.as_deref().context("[build] server = \"local\" needs gcc on the ISO, to ask it this processor's name")?;
    // The first label: a repo's name is a file name too.
    let repo = format!("buildbot-{}", c.system.hostname.split('.').next().unwrap_or("native"));
    let mut t = table(vec![("repo_name", repo.as_str().into()), ("march", march.into()), ("host_can_run_target", true.into())]);
    if c.system.init != Init::InitSv {
        t.insert("service_dirs".into(), strings(&[]));
        // Packages carry init-sv's service files; this init's are made from them.
        t.insert("service_inits".into(), strings(&[c.system.init.name()]));
    }
    if let Some(tree) = &c.build.tree {
        t.insert("tree_upstream".into(), tree.as_str().into());
    }
    let bases = m.repo.iter().flat_map(|r| &r.packages).map(|(n, p)| (n.clone(), p.base.clone())).collect();
    let mut a = vec![
        write("/etc/buildbot.toml", format!("# buildbot's settings; every other one has a default.\n\n{}", toml::to_string(&t)?)),
        Action::Run { argv: chroot(&["buildbot", "init"]), input: Input::None, may_fail: false },
        Action::AddBuildFiles(bases),
    ];
    if c.build.tree.is_some() {
        // The profile's packages that aren't on the ISO, and what was asked for.
        let mut add = queued(c, m, profiles)?;
        push(&mut add, &c.build.add);
        if !add.is_empty() {
            let mut argv = args(&["buildbot", "add"]);
            argv.extend(add);
            a.push(Action::Run { argv: chroot(&argv.iter().map(String::as_str).collect::<Vec<_>>()), input: Input::None, may_fail: true });
        }
    }
    a.extend(enable(c.system.init, "buildbot"));
    // Its packages come before the ISO's once it has built them: trust its key, and name its repo first.
    let key = format!("{LOCAL_REPO}/{repo}/{repo}.asc");
    a.push(Action::Run { argv: chroot(&["sh", "-c", &format!("gpg --dearmor < {key} | cat {KEYRING} - > {LOCAL_KEYRING}")]), input: Input::None, may_fail: false });
    let mut t: toml::Table = native_toml(c, SEED, true).parse()?;
    t.insert("keyring".into(), LOCAL_KEYRING.into());
    if let Some(toml::Value::Array(repos)) = t.get_mut("repos") {
        repos.insert(0, toml::Value::Table(table(vec![("name", repo.as_str().into()), ("server", format!("file://{LOCAL_REPO}/{repo}").into())])));
    }
    a.push(write("/etc/native.toml", with_submissions(format!("# native's settings: where packages come from and how they're installed.\n# {repo} is what buildbot builds here; native is the ISO's packages, which never change.\n\n{}", toml::to_string(&t)?))));
    if c.build.now {
        // What isn't built when one of these stops, buildbot goes on with after the first boot.
        a.push(Action::Run { argv: chroot(&["buildbot", "cycle"]), input: Input::None, may_fail: true });
        a.push(Action::Run { argv: chroot(&["native", "update", "-y"]), input: Input::None, may_fail: true });
    }
    let when = if c.build.now { "rebuilds everything for this processor now; this takes hours" } else { "rebuilds everything for this processor after the first boot" };
    Ok(Some(step("buildbot", format!("{when} ({march})"), a)))
}

/// The steps that install `c` on `m`. Only what makes a plan impossible is
/// an error; `problems` lists what an install would be refused for.
pub fn make(c: &Config, m: &Machine, profiles: &[Profile]) -> Result<Plan> {
    c.check()?;
    let p = profile(c, profiles)?;
    let packages = packages(c, m, profiles)?;
    let mut warning = vec![];
    let (mut steps, target, disk) = match c.disk.layout {
        Layout::Manual => {
            let t = manual_target(m)?;
            warning.push(format!("This will install on the filesystems mounted at {ROOT} ({} on {}).", t.fstype, t.root));
            warning.push("Nothing is partitioned or formatted.".into());
            (vec![], t, None)
        }
        layout => {
            let d = find_disk(c, m)?;
            let at = if layout == Layout::Wipe { disks::wipe(d)? } else { disks::free_space(d)? };
            if layout == Layout::Wipe {
                warning.push(format!("This will ERASE {}:", d.describe()));
                warning.extend(d.parts.iter().map(|p| format!("  {:<12} {:>10}  {:<12} {}", p.name, human(p.size), p.fstype, p.label)));
                if d.parts.is_empty() {
                    warning.push("  (no partitions on it)".into());
                }
            } else {
                warning.push(format!("This will make new partitions in the free space of {}:", d.describe()));
                warning.extend([&at.esp, &at.root].into_iter().filter(|s| s.new).map(|s| format!("  {:<16} {:>10}", s.path, human(s.size))));
                warning.push("The partitions already there are kept.".into());
            }
            let (steps, t) = disk_steps(c, d, &at);
            (steps, t, Some(d.clone()))
        }
    };
    if c.disk.swap == Swap::File {
        let size = (c.swap_bytes() / MIB).to_string() + "M";
        let file = format!("{ROOT}/swapfile");
        let make = if target.fstype == "btrfs" { run(&["btrfs", "filesystem", "mkswapfile", "--size", &size, &file]) } else { run(&["mkswap", "-U", "clear", "--size", &size, "--file", &file]) };
        steps.push(step("swap", format!("{file}, {}", human(c.swap_bytes())), vec![make]));
    }
    steps.push(install_step(c, m, &packages));
    steps.push(step("fstab", format!("{ROOT}/etc/fstab"), vec![uuid_text("/etc/fstab", fstab(c, &target))]));
    steps.push(configure_step(c, m, profiles)?);
    steps.extend(build_step(c, m, profiles)?);
    let mut boot = vec![run(&["mkdir", "-p", &format!("{ROOT}/etc/kernel")]), uuid_text("/etc/kernel/cmdline", cmdline(&target))];
    let detail = if c.system.boot_loader == Loader::None {
        "the boot images and the firmware's entries for them".to_string()
    } else {
        boot.push(write("/etc/native-boot.toml", format!("# native-boot's settings. Run native-boot after a change.\n# none, limine, grub, refind or systemd-boot; its package has to be installed.\nloader = \"{}\"\n# Seconds the menu waits.\ntimeout = 5\n", c.system.boot_loader.name())));
        format!("the boot images, and {} to start them", c.system.boot_loader.name())
    };
    boot.push(Action::Run { argv: chroot(&["native-boot", "--fallback"]), input: Input::None, may_fail: false });
    steps.push(step("boot", detail, boot));
    steps.push(step("save", format!("{ROOT}/var/log/native-install.toml"), vec![Action::Write { path: format!("{ROOT}/var/log/native-install.toml"), text: vec![Piece::Text(c.to_toml())], mode: 0o600, append: false }]));

    let mut notes = vec![];
    if c.disk.encrypt && c.system.keymap != "us" {
        let w = "The boot image asks for the LUKS passphrase with the US keyboard layout: ukigen is built without its vconsole feature.";
        warning.push(w.into());
        notes.push(w.into());
    }
    let queued = queued(c, m, profiles)?;
    if !queued.is_empty() {
        let first = if c.build.server == Server::Later { "Set up buildbot after the first boot (the wiki: Converting to your CPU). Once it has built" } else { "Once your build server has built" };
        let mut all = queued.clone();
        push(&mut all, &seat_packages(c.system.init, p));
        notes.push(format!("{} isn't on this ISO: this is Base. {first} its packages, run: sudo native-install desktop {}", p.name, p.id));
        notes.push(format!("Its packages: {}", all.join(" ")));
    }
    if !c.build.add.is_empty() {
        notes.push(format!("Once your build server has built them, install what you want of: {}", c.build.add.join(" ")));
    }
    if c.system.kernel.iter().any(|k| k == "linux-native") {
        notes.push("linux-native is built by your build server: kernel-tailor makes its build file.".into());
    }
    if c.build.server == Server::Client {
        notes.push("Trust the build server's key before the first native update, then run buildbot track.".into());
    }
    let mut unmount = vec![];
    if disk.is_some() {
        unmount.push(args(&["umount", "-R", ROOT]));
        if c.disk.encrypt {
            unmount.push(args(&["cryptsetup", "close", "root"]));
        }
    }
    let confirm = disk.as_ref().map_or_else(|| target.root.rsplit('/').next().unwrap_or("mnt").to_string(), |d| d.name.clone());
    Ok(Plan { steps, unmount, disk, confirm, warning, notes })
}

/// Every reason to refuse this install before it starts.
pub fn problems(c: &Config, m: &Machine, profiles: &[Profile], plan: &Plan) -> Vec<String> {
    let mut out = vec![];
    if let Some(d) = &plan.disk {
        if let Some(b) = &d.busy {
            out.push(format!("{} can't be installed to: {b}", d.path));
        }
        if d.read_only {
            out.push(format!("{} is read-only", d.path));
        }
        let root = plan.steps[0].actions.iter().filter_map(|a| if let Action::CheckPart(s) = a { Some(s.size) } else { None }).last().unwrap_or(0);
        let desktop = !["base", "other"].contains(&c.install.profile.as_str());
        let need = if desktop { MIN_DESKTOP } else { MIN_BASE } + c.swap_bytes();
        if root < need {
            out.push(format!("{} is too small: root would get {}, and needs {}", d.describe(), human(root), human(need)));
        }
        if !m.mounts.is_empty() {
            out.push(format!("something is mounted at {ROOT}: unmount it (umount -R {ROOT}), or use layout = \"manual\""));
        }
        if c.disk.encrypt && m.mapper_root {
            out.push("/dev/mapper/root is open already: close it (cryptsetup close root)".into());
        }
    }
    if !m.efi {
        out.push("this machine wasn't started with UEFI, so the install couldn't boot".into());
    }
    if m.charset.is_none() {
        out.push(format!("glibc has no locale {}", c.system.locale));
    }
    if !std::path::Path::new("/usr/share/zoneinfo").join(&c.system.timezone).is_file() {
        out.push(format!("there is no time zone {}", c.system.timezone));
    }
    if let Ok(p) = profile(c, profiles)
        && p.systemd
        && c.system.init != Init::Systemd
    {
        out.push(format!("{} only works with systemd as the init", p.name));
    }
    if let Ok(p) = profile(c, profiles)
        && p.not_systemd
        && c.system.init == Init::Systemd
    {
        out.push(format!("native-install doesn't set up {} with systemd as the init", p.name));
    }
    match &m.repo {
        None => out.push(format!("no package repo at {}: is this the native ISO?", crate::machine::ISO_REPO)),
        Some(_) => {
            let missing: Vec<String> = packages(c, m, profiles).unwrap_or_default().into_iter().filter(|p| !m.has(p)).collect();
            if !missing.is_empty() {
                out.push(format!("not in the ISO's repo: {}", missing.join(", ")));
            }
        }
    }
    let mut tools: Vec<&str> = vec!["blkid", "lsblk"];
    for a in plan.steps.iter().flat_map(|s| &s.actions) {
        if let Action::Run { argv, .. } = a
            && !tools.contains(&argv[0].as_str())
        {
            tools.push(&argv[0]);
        }
    }
    let path = std::env::var("PATH").unwrap_or_default();
    let missing: Vec<&str> = tools.into_iter().filter(|t| !path.split(':').any(|d| std::path::Path::new(d).join(t).is_file())).collect();
    if !missing.is_empty() {
        out.push(format!("commands this system doesn't have: {}", missing.join(", ")));
    }
    out
}

/// An argument as a shell would need it, for reading only: nothing goes through a shell.
fn quote(a: &str) -> String {
    if !a.is_empty() && a.chars().all(|c| c.is_ascii_alphanumeric() || "/._:+@=-,%".contains(c)) { a.to_string() } else { format!("'{}'", a.replace('\'', "'\\''")) }
}

pub fn shown(argv: &[String]) -> String {
    argv.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" ")
}

impl Action {
    /// As --dry-run prints it and the log records it.
    pub fn show(&self) -> String {
        match self {
            Action::CheckDisk(d) => format!("check: {} is still that disk (serial {:?}), unchanged and not in use", d.describe(), d.serial),
            Action::CheckPart(s) => format!("check: {} starts at byte {} and is {} bytes", s.path, s.start, s.size),
            Action::CheckFree { path, mib } => format!("check: {path} has {mib} MiB free"),
            Action::Run { argv, input, may_fail } => {
                let mut t = format!("# {}", shown(argv));
                if *may_fail {
                    t += "    (carries on if it fails)";
                }
                match input {
                    Input::None => {}
                    Input::Text(s) => s.lines().for_each(|l| t += &format!("\n    < {l}")),
                    Input::Secret(SecretRef::Luks) => t += "\n    < (the LUKS passphrase)",
                    Input::Secret(SecretRef::Root) => t += "\n    < (root's password)",
                    Input::Secret(SecretRef::User(_)) => t += "\n    < (the user's password)",
                }
                t
            }
            Action::Write { path, text, mode, append } => {
                let body: String = text
                    .iter()
                    .map(|p| match p {
                        Piece::Text(t) => t.clone(),
                        Piece::Uuid(d) => format!("<UUID of {d}>"),
                    })
                    .collect();
                let mut t = format!("{} {path} (mode {mode:o})", if *append { "add to" } else { "write" });
                body.lines().for_each(|l| t += &format!("\n    | {l}"));
                t
            }
            Action::AddBuildFiles(_) => format!("# {} {SEED}/tree/<the build file of each installed package>...", shown(&chroot(&["buildbot", "add"]))),
        }
    }
}

impl Plan {
    pub fn show(&self) -> String {
        let n = self.steps.len();
        let mut out = String::new();
        for (i, s) in self.steps.iter().enumerate() {
            out += &format!("[{}/{n}] {}: {}\n", i + 1, s.title, s.detail);
            for a in &s.actions {
                out += &format!("  {}\n", a.show().replace('\n', "\n  "));
            }
            out.push('\n');
        }
        out
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::config::tests::sample;
    use crate::machine::{Mount, Pkg, Repo};

    /// A machine whose repo has `extra` and all Base needs.
    pub fn machine(c: &Config, extra: &[&str]) -> Machine {
        let mut m = Machine {
            disks: disks::parse(disks::tests::DISKS, &[]).unwrap(),
            efi: true,
            microcode: Some("intel-ucode".into()),
            charset: Some("UTF-8".into()),
            march: Some("alderlake".into()),
            ..Default::default()
        };
        let mut repo = Repo { dir: "/run/native/repo".into(), ..Default::default() };
        let mut base = c.clone();
        base.install.profile = "base".into();
        base.install.packages.clear();
        for p in packages(&base, &m, &profiles()).unwrap().iter().map(String::as_str).chain(extra.iter().copied()) {
            repo.packages.insert(p.into(), Pkg { base: p.into(), description: String::new() });
        }
        m.repo = Some(repo);
        m
    }

    pub fn profiles() -> Vec<Profile> {
        crate::profile::tests::all()
    }

    fn planned(c: &Config) -> Plan {
        make(c, &machine(c, &[]), &profiles()).unwrap()
    }

    /// The problems that aren't about the machine the tests run on.
    fn refusals(c: &Config, m: &Machine) -> Vec<String> {
        let p = make(c, m, &profiles()).unwrap();
        problems(c, m, &profiles(), &p).into_iter().filter(|p| !p.starts_with("commands") && !p.contains("time zone")).collect()
    }

    fn commands(p: &Plan) -> Vec<Vec<String>> {
        p.steps.iter().flat_map(|s| &s.actions).filter_map(|a| if let Action::Run { argv, .. } = a { Some(argv.clone()) } else { None }).collect()
    }

    /// Commands that change a disk, by name.
    fn destroys(argv: &[String]) -> bool {
        argv[0] == "sfdisk" || argv[0].starts_with("mkfs") || argv[0] == "cryptsetup"
    }

    #[test]
    fn steps_follow_the_guide() {
        let mut c = sample();
        c.disk.encrypt = true;
        c.disk.swap = Swap::File;
        c.disk.swap_size = Some("4G".into());
        let titles: Vec<&str> = planned(&c).steps.iter().map(|s| s.title).collect();
        assert_eq!(titles, ["partition", "encrypt", "format", "mount", "swap", "install", "fstab", "configure", "boot", "save"]);
        let titles: Vec<&str> = planned(&sample()).steps.iter().map(|s| s.title).collect();
        assert_eq!(titles, ["partition", "format", "mount", "install", "fstab", "configure", "boot", "save"]);
    }

    #[test]
    fn the_disk_is_checked_before_anything_is_written() {
        for layout in [Layout::Wipe, Layout::FreeSpace] {
            let mut c = sample();
            c.disk.layout = layout;
            c.disk.device = "/dev/vdb".into();
            let p = planned(&c);
            assert!(matches!(&p.steps[0].actions[0], Action::CheckDisk(d) if d.path == "/dev/vdb"));
            let all: Vec<&Action> = p.steps.iter().flat_map(|s| &s.actions).collect();
            let first_format = all.iter().position(|a| matches!(a, Action::Run { argv, .. } if argv[0].starts_with("mkfs"))).unwrap();
            let last_check = all.iter().rposition(|a| matches!(a, Action::CheckPart(_))).unwrap();
            assert!(last_check < first_format, "the new partitions are checked before one is formatted");
        }
    }

    #[test]
    fn only_the_chosen_disk_is_named() {
        let mut c = sample();
        c.disk.encrypt = true;
        for argv in commands(&planned(&c)).iter().filter(|a| destroys(a)) {
            for dev in argv.iter().filter(|a| a.starts_with("/dev/")) {
                assert!(dev.starts_with("/dev/vda") || dev == "/dev/mapper/root", "{argv:?}");
            }
        }
    }

    #[test]
    fn free_space_formats_only_new_partitions() {
        let mut c = sample();
        c.disk.layout = Layout::FreeSpace;
        c.disk.device = "/dev/vdb".into();
        let mut m = machine(&c, &[]);
        let formatted = |m: &Machine| -> Vec<String> { commands(&make(&c, m, &profiles()).unwrap()).into_iter().filter(|a| a[0].starts_with("mkfs")).map(|a| a.last().unwrap().clone()).collect() };
        assert_eq!(formatted(&m), ["/dev/vdb3", "/dev/vdb4"]);
        // With an ESP big enough, that one is mounted and not formatted.
        let d = m.disks.iter_mut().find(|d| d.name == "vdb").unwrap();
        d.parts[0].size = 600 * MIB;
        d.parts[1].start = GIB;
        assert_eq!(formatted(&m), ["/dev/vdb3"]);
        let p = make(&c, &m, &profiles()).unwrap();
        assert!(commands(&p).iter().any(|a| a[0] == "mount" && a.contains(&"/dev/vdb1".to_string())));
        assert!(p.steps.iter().flat_map(|s| &s.actions).any(|a| matches!(a, Action::CheckFree { .. })));
    }

    fn mounted() -> Vec<Mount> {
        let m = |at: &str, device: &str, fstype: &str| Mount { at: at.into(), device: device.into(), fstype: fstype.into(), subvol: None };
        vec![m("/", "/dev/mapper/cr", "ext4"), m("/boot", "/dev/vdc1", "vfat"), m("/home", "/dev/vdc3", "xfs")]
    }

    #[test]
    fn manual_changes_no_disk() {
        let mut c = sample();
        c.disk.layout = Layout::Manual;
        c.disk.device.clear();
        let mut m = machine(&c, &[]);
        assert!(make(&c, &m, &profiles()).is_err(), "nothing mounted");
        m.mounts = mounted();
        m.unlocked = Some(("/dev/vdc2".into(), "cr".into()));
        let p = make(&c, &m, &profiles()).unwrap();
        assert!(!commands(&p).iter().any(|a| destroys(a) || a[0] == "mount"));
        assert!(p.unmount.is_empty(), "what the user mounted stays mounted");
        let t = p.show();
        assert!(t.contains("rd.luks.name=<UUID of /dev/vdc2>=cr root=/dev/mapper/cr") && t.contains("UUID=<UUID of /dev/vdc3>  /home  xfs"));
        m.mounts[1].fstype = "ext4".into();
        assert!(make(&c, &m, &profiles()).is_err(), "/boot has to be the ESP");
    }

    #[test]
    fn disks_that_are_refused() {
        let c = |dev: &str| {
            let mut c = sample();
            c.disk.device = dev.into();
            c
        };
        assert_eq!(refusals(&c("/dev/vda"), &machine(&c("/dev/vda"), &[])), Vec::<String>::new());
        for (dev, why) in [("/dev/nvme0n1", "mounted at /boot"), ("/dev/sda", "/run/native/iso"), ("/dev/sdb", "native ISO"), ("/dev/sdc", "in use by"), ("/dev/sdd", "swap")] {
            let c = c(dev);
            let r = refusals(&c, &machine(&c, &[]));
            assert!(r.iter().any(|p| p.contains(why)), "{dev}: {r:?}");
        }
        let v = c("/dev/vda");
        let mut m = machine(&v, &[]);
        let d = m.disks.iter_mut().find(|d| d.name == "vda").unwrap();
        d.size = 6 * GIB;
        d.read_only = true;
        let r = refusals(&v, &m).join("\n");
        assert!(r.contains("too small") && r.contains("read-only"));
        let e = format!("{:#}", make(&c("/dev/nvme0n1p2"), &machine(&v, &[]), &profiles()).unwrap_err());
        assert!(e.contains("name the whole disk"), "{e}");
        assert!(make(&c("/dev/nothere"), &machine(&v, &[]), &profiles()).is_err());
    }

    #[test]
    fn a_machine_that_is_not_ready_is_refused() {
        let mut c = sample();
        c.disk.encrypt = true;
        let mut m = machine(&c, &[]);
        m.efi = false;
        m.mapper_root = true;
        m.mounts = mounted();
        m.repo.as_mut().unwrap().packages.remove("linux");
        let r = refusals(&c, &m).join("\n");
        for part in ["UEFI", "/dev/mapper/root is open", "mounted at /mnt", "not in the ISO's repo: linux"] {
            assert!(r.contains(part), "{part}: {r}");
        }
    }

    #[test]
    fn plans_hold_no_secrets() {
        let mut c = sample();
        c.disk.encrypt = true;
        c.disk.passphrase_file = Some("/root/luks-passphrase".into());
        c.users[0].password_hash = Some("$6$s$USERHASH".into());
        c.system.root_password_hash = Some("$6$s$ROOTHASH".into());
        let p = planned(&c);
        for t in [p.show(), format!("{p:?}")] {
            assert!(!t.contains("HASH") && !t.contains("luks-passphrase"));
        }
        assert!(p.show().contains("native-chroot /mnt chpasswd -e\n") && p.show().contains("(the LUKS passphrase)"));
        assert!(!planned(&sample()).show().contains("chpasswd -e"));
    }

    #[test]
    fn btrfs_uses_subvolumes() {
        let mut c = sample();
        c.disk.filesystem = Filesystem::Btrfs;
        let t = planned(&c).show();
        assert!(t.contains("# mount --mkdir -o subvol=@log,compress=zstd:1,noatime /dev/vda2 /mnt/var/log\n"));
        assert!(t.contains("root=UUID=<UUID of /dev/vda2> rootflags=subvol=@ ro quiet"));
        assert!(t.contains("/home  btrfs  rw,subvol=@home,compress=zstd:1,noatime  0 0"));
    }

    #[test]
    fn a_desktop_that_is_not_on_the_iso_comes_after_the_first_boot() {
        let mut c = sample();
        c.install.profile = "sway".into();
        let m = machine(&c, &[]);
        assert_eq!(refusals(&c, &m), Vec::<String>::new());
        let notes = make(&c, &m, &profiles()).unwrap().notes.join("\n");
        assert!(notes.contains("after the first boot") && notes.contains("native-install desktop sway") && notes.contains("sway foot"), "{notes}");
        assert!(!packages(&c, &m, &profiles()).unwrap().contains(&"sway".to_string()));
        let full = machine(&c, &["sway", "foot", "swaybg", "swayidle", "swaylock", "pipewire"]);
        assert_eq!(refusals(&c, &full), Vec::<String>::new());
        let t = make(&c, &full, &profiles()).unwrap().show();
        assert!(t.contains("command -v sway >/dev/null") && t.contains("exec bus run sway"));
    }

    #[test]
    fn a_desktop_with_its_own_network_service_replaces_bases() {
        let mut c = sample();
        c.install.profile = "gnome".into();
        let all = profiles();
        let gnome: Vec<String> = all.iter().find(|p| p.id == "gnome").unwrap().packages.clone();
        assert!(refusals(&c, &machine(&c, &[])).iter().any(|p| p.contains("only works with systemd")));
        c.system.init = Init::Systemd;
        let full = machine(&c, &gnome.iter().map(String::as_str).collect::<Vec<_>>());
        let s = services(&c, &full, &all).unwrap();
        assert!(s.contains(&"NetworkManager".to_string()) && !s.contains(&"iwd".to_string()) && !s.contains(&"network-daemon".to_string()), "{s:?}");
    }

    #[test]
    fn a_compositor_starts_the_users_services_with_init_sv() {
        for (profile, config) in [("sway", "sway/config"), ("niri", "niri/config.kdl")] {
            let mut c = sample();
            c.install.profile = profile.into();
            let show = |c: &Config| make(c, &machine(c, &[]), &profiles()).unwrap().show();
            let t = show(&c);
            assert!(t.contains(&format!("/.config/{config}")) && t.contains("/.config/supervisor/enabled/pipewire") && t.contains("run = \"wireplumber\""), "{t}");
            c.system.init = Init::Systemd;
            assert!(!show(&c).contains("/.config/"));
        }
    }

    #[test]
    fn other_inits() {
        for (init, want) in [(Init::Systemd, "systemctl enable getty@tty1"), (Init::Dinit, "native-chroot /mnt dinit-services enable iwd"), (Init::Openrc, "rc-update add iwd default"), (Init::Runit, "native-chroot /mnt runit-services enable getty@tty1"), (Init::S6, "native-chroot /mnt s6-services enable getty@tty1")] {
            let mut c = sample();
            c.system.init = init;
            let t = planned(&c).show();
            assert!(t.contains(want), "{t}");
            assert!(t.contains("services = []") && !t.contains("svctrl") && !t.contains("/etc/supervisor"));
        }
        let mut c = sample();
        c.system.init = Init::Runit;
        let p = packages(&c, &machine(&c, &[]), &profiles()).unwrap();
        assert!(p.contains(&"runit-init".to_string()) && !p.contains(&"init-sv".to_string()));
        assert!(!p.contains(&"dns-daemon".to_string()) && !services(&c, &machine(&c, &[]), &profiles()).unwrap().contains(&"dns-daemon".to_string()));
        let c = sample();
        assert!(packages(&c, &machine(&c, &[]), &profiles()).unwrap().contains(&"dns-daemon".to_string()));
        assert!(planned(&c).show().contains("nameserver 127.0.0.1"));
    }

    #[test]
    fn a_build_server_is_written() {
        let mut c = sample();
        c.build.server = Server::Client;
        c.build.ssh = Some("you@buildbot.lan".into());
        c.build.repo = Some("http://buildbot.lan:8081/buildbot/buildbot-mylaptop".into());
        let t: toml::Table = native_toml(&c, SEED, true).parse().unwrap();
        assert_eq!(t["repos"][0]["name"].as_str(), Some("buildbot-mylaptop"));
        assert_eq!(t["repos"][1]["server"].as_str(), Some("file:///var/lib/native/seed"));
        assert_eq!(t["buildbot"]["server"].as_str(), Some("you@buildbot.lan"));
        assert!(!native_toml(&c, "/run/native/repo", false).contains("buildbot.lan"), "the install itself uses the ISO's repo only");
        assert_eq!(t["tree_index"][0].as_str(), Some(OFFICIAL_INDEX), "the official tree's list unless told otherwise");
        assert!(native_toml(&c, SEED, true).contains(&format!("# tree_index = [\"{OFFICIAL_INDEX}\", \"{SUBMISSIONS_INDEX}\"]")), "submissions offered, commented out");
        let mut own = c.clone();
        own.build.index = Some(String::new());
        assert!(native_toml(&own, SEED, true).contains("tree_index = []"), "an empty index turns it off");
        c.build = Default::default();
        c.build.server = Server::Local;
        let p = planned(&c);
        assert!(p.show().contains("march = \"alderlake\"") && p.steps.iter().any(|s| s.title == "buildbot"));
        assert!(p.show().contains("keyring = \"/etc/native/keys/local.gpg\"") && !p.show().contains("buildbot cycle"));
        assert!(!p.show().contains("service_inits"));
        c.build.now = true;
        let p = planned(&c).show();
        assert!(!p.contains("buildbot add @"));
        c.build.tree = Some("https://git.example.org/native/tree".into());
        c.build.add = vec!["@multimedia".into(), "hexyl".into()];
        let p = planned(&c).show();
        let at = |t: &str| p.find(t).unwrap_or_else(|| panic!("{t}"));
        assert!(p.contains("tree_upstream = \"https://git.example.org/native/tree\"") && at("buildbot add @multimedia hexyl") < at("buildbot cycle"));
        assert!(p.contains("# tree_index = ["), "the build server's native.toml keeps the submissions note");
        assert!(at("buildbot init") < at("--dearmor") && at("--dearmor") < at("buildbot cycle") && at("buildbot cycle") < at("native update -y"));
    }
}
