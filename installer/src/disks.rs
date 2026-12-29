//! The machine's disks as lsblk sees them, and where an install's
//! partitions go on one. Nothing here writes.

use anyhow::{Context, Result, bail};
use serde_json::Value;

pub const MIB: u64 = 1 << 20;
pub const GIB: u64 = 1 << 30;
const ESP_SIZE: u64 = GIB;
/// An ESP smaller than this is left alone, and a new one made: Windows' are
/// 100 to 260 MiB, too small for a kernel's image and its rescue image.
const ESP_REUSE: u64 = 512 * MIB;

const ESP_TYPE: &str = "c12a7328-f81f-11d2-ba4b-00a0c93ec93b";
const LINUX_TYPE: &str = "0fc63daf-8483-4772-8e79-3d69d8477de4";

/// Offsets and sizes in bytes.
#[derive(Debug, Clone, PartialEq)]
pub struct Part {
    pub name: String,
    pub path: String,
    pub number: u32,
    pub start: u64,
    pub size: u64,
    pub parttype: String,
    pub fstype: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Disk {
    pub name: String,
    pub path: String,
    pub size: u64,
    pub model: String,
    pub serial: String,
    pub sector: u64,
    pub pttype: String,
    pub parts: Vec<Part>,
    pub read_only: bool,
    /// Why it can't be installed to: something on it is in use.
    pub busy: Option<String>,
}

const COLUMNS: &str = "NAME,KNAME,PATH,SIZE,MODEL,SERIAL,TYPE,PTTYPE,PARTTYPE,PARTN,START,FSTYPE,LABEL,MOUNTPOINTS,RO,LOG-SEC";

pub fn lsblk() -> Result<String> {
    let out = std::process::Command::new("lsblk").args(["--json", "--bytes", "--output", COLUMNS]).output().context("running lsblk")?;
    if !out.status.success() {
        bail!("lsblk: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8(out.stdout)?)
}

/// Kernel names of the devices in mounted btrfs filesystems: lsblk shows a
/// mount on only one of a filesystem's devices.
pub fn btrfs_members() -> Vec<String> {
    let dirs = std::fs::read_dir("/sys/fs/btrfs").into_iter().flatten().flatten();
    dirs.flat_map(|fs| std::fs::read_dir(fs.path().join("devices")).into_iter().flatten().flatten()).map(|d| d.file_name().to_string_lossy().into_owned()).collect()
}

pub fn list() -> Result<Vec<Disk>> {
    parse(&lsblk()?, &btrfs_members())
}

fn text(v: &Value, key: &str) -> String {
    v[key].as_str().unwrap_or("").trim().to_string()
}

fn children(v: &Value) -> impl Iterator<Item = &Value> {
    v["children"].as_array().into_iter().flatten()
}

/// Why `node`, or something on it, is in use.
fn busy(node: &Value, btrfs: &[String]) -> Option<String> {
    let name = text(node, "name");
    if let Some(m) = node["mountpoints"].as_array().into_iter().flatten().find_map(|m| m.as_str()) {
        return Some(if m == "[SWAP]" { format!("{name} is in use as swap") } else { format!("{name} is mounted at {m}") });
    }
    if btrfs.contains(&text(node, "kname")) {
        return Some(format!("{name} is part of a mounted btrfs filesystem"));
    }
    if text(node, "fstype") == "iso9660" && text(node, "label").to_ascii_uppercase().starts_with("NATIVE") {
        return Some(format!("{name} holds the native ISO"));
    }
    children(node).find_map(|c| match busy(c, btrfs) {
        Some(b) => Some(b),
        None if text(c, "type") != "part" => Some(format!("{name} is in use by {} ({})", text(c, "name"), text(c, "type"))),
        None => None,
    })
}

/// lsblk leaves partn out for some, a disk that's an ISO too for one; the
/// kernel's name for a partition ends in the number.
fn number(disk: &str, part: &Value) -> Option<u32> {
    if let Some(n) = part["partn"].as_u64() {
        return u32::try_from(n).ok();
    }
    let name = text(part, "name");
    let rest = name.strip_prefix(disk)?;
    rest.strip_prefix('p').unwrap_or(rest).parse().ok()
}

pub fn parse(json: &str, btrfs: &[String]) -> Result<Vec<Disk>> {
    let v: Value = serde_json::from_str(json).context("reading lsblk's output")?;
    let mut out = vec![];
    for d in v["blockdevices"].as_array().context("lsblk listed no devices")? {
        let name = text(d, "name");
        let not_a_disk = ["zram", "ram", "loop", "sr", "fd"].iter().any(|p| name.starts_with(p)) || (name.starts_with("mmcblk") && (name.contains("boot") || name.contains("rpmb")));
        let size = d["size"].as_u64().unwrap_or(0);
        if text(d, "type") != "disk" || not_a_disk || size == 0 {
            continue;
        }
        let parts = children(d)
            .filter(|p| text(p, "type") == "part")
            .map(|p| {
                Ok(Part {
                    name: text(p, "name"),
                    path: text(p, "path"),
                    number: number(&name, p).with_context(|| format!("no partition number for {}", text(p, "name")))?,
                    // Always in 512-byte units, whatever the disk's sectors.
                    start: p["start"].as_u64().context("lsblk gives no partition starts")? * 512,
                    size: p["size"].as_u64().unwrap_or(0),
                    parttype: text(p, "parttype").to_ascii_lowercase(),
                    fstype: text(p, "fstype"),
                    label: text(p, "label"),
                })
            })
            .collect::<Result<Vec<Part>>>()?;
        out.push(Disk {
            path: text(d, "path"),
            size,
            model: text(d, "model"),
            serial: text(d, "serial"),
            sector: d["log-sec"].as_u64().filter(|s| *s >= 512).unwrap_or(512),
            pttype: text(d, "pttype"),
            parts,
            read_only: d["ro"].as_bool().unwrap_or(false),
            busy: busy(d, btrfs),
            name,
        });
    }
    Ok(out)
}

/// The partition of the disk at `disk`: nvme0n1p1 and mmcblk0p1, but sda1 and vda1.
pub fn part_path(disk: &str, number: u32) -> String {
    let p = if disk.ends_with(|c: char| c.is_ascii_digit()) { "p" } else { "" };
    format!("{disk}{p}{number}")
}

pub fn human(bytes: u64) -> String {
    let b = bytes as f64;
    if bytes >= 1 << 40 {
        format!("{:.1} TiB", b / (1u64 << 40) as f64)
    } else if bytes >= GIB {
        format!("{:.1} GiB", b / GIB as f64)
    } else {
        format!("{:.0} MiB", b / MIB as f64)
    }
}

impl Disk {
    pub fn describe(&self) -> String {
        let model = if self.model.is_empty() { String::new() } else { format!("{}, ", self.model) };
        format!("{} ({model}{})", self.path, human(self.size))
    }

    /// The same disk, unchanged since `self` was read? Says what differs.
    pub fn changed(&self, now: &Disk) -> Option<String> {
        if (self.size, &self.serial, &self.model) != (now.size, &now.serial, &now.model) {
            return Some(format!("{} is another disk now ({}, serial {:?}; it was {}, serial {:?})", self.path, human(now.size), now.serial, human(self.size), self.serial));
        }
        if self.sector != now.sector || self.pttype != now.pttype || self.parts != now.parts {
            return Some(format!("{}'s partitions changed since it was picked", self.path));
        }
        now.busy.clone()
    }
}

/// A partition the install uses. `new`: it's made (and formatted) by the install.
#[derive(Debug, Clone, PartialEq)]
pub struct Slot {
    pub path: String,
    pub number: u32,
    pub start: u64,
    pub size: u64,
    pub new: bool,
}

/// Where the ESP and root go, and what sfdisk is told to get there.
#[derive(Debug, Clone, PartialEq)]
pub struct Placement {
    pub esp: Slot,
    pub root: Slot,
    pub sfdisk: Vec<String>,
    pub script: String,
}

fn script_line(disk: &Disk, s: &Slot, parttype: &str, name: &str) -> String {
    format!("{} : start={}, size={}, type={}, name=\"{name}\"\n", s.number, s.start / disk.sector, s.size / disk.sector, parttype.to_ascii_uppercase())
}

/// The whole disk: an ESP, and root in the rest.
pub fn wipe(disk: &Disk) -> Result<Placement> {
    let end = align_down(disk.size.saturating_sub(MIB));
    if end < MIB + ESP_SIZE + GIB {
        bail!("{} is too small", disk.describe());
    }
    let slot = |number, start, size| Slot { path: part_path(&disk.path, number), number, start, size, new: true };
    let esp = slot(1, MIB, ESP_SIZE);
    let root = slot(2, MIB + ESP_SIZE, end - MIB - ESP_SIZE);
    let script = format!("label: gpt\nunit: sectors\n{}{}", script_line(disk, &esp, ESP_TYPE, "EFI"), script_line(disk, &root, LINUX_TYPE, "native"));
    let sfdisk = ["sfdisk", "--wipe", "always", "--wipe-partitions", "always", &disk.path].map(String::from).to_vec();
    Ok(Placement { esp, root, sfdisk, script })
}

fn align_up(n: u64) -> u64 {
    n.next_multiple_of(MIB)
}

fn align_down(n: u64) -> u64 {
    n / MIB * MIB
}

/// The largest gap between partitions, as (start, size), on MiB boundaries.
pub fn largest_gap(disk: &Disk) -> Option<(u64, u64)> {
    let mut used: Vec<(u64, u64)> = disk.parts.iter().map(|p| (p.start, p.start + p.size)).collect();
    used.sort();
    // The first MiB and the last hold the partition tables.
    used.push((align_down(disk.size.saturating_sub(MIB)), u64::MAX));
    let mut at = MIB;
    let mut best = None;
    for (start, end) in used {
        let (from, to) = (align_up(at), align_down(start));
        if to > from && best.is_none_or(|(_, size)| to - from > size) {
            best = Some((from, to - from));
        }
        at = at.max(end.min(disk.size));
    }
    best
}

/// Root in the largest gap; the disk's own ESP if it's big enough, else a
/// new one in the gap too. No partition already there is changed.
pub fn free_space(disk: &Disk) -> Result<Placement> {
    if disk.pttype != "gpt" {
        bail!("{} has no GPT partition table: \"use free space\" needs one", disk.describe());
    }
    let Some((mut start, mut size)) = largest_gap(disk) else { bail!("{} has no free space", disk.describe()) };
    let mut number = disk.parts.iter().map(|p| p.number).max().unwrap_or(0) + 1;
    let mut script = String::new();
    let own = disk.parts.iter().find(|p| p.parttype == ESP_TYPE && p.fstype == "vfat" && p.size >= ESP_REUSE);
    let esp = match own {
        Some(p) => Slot { path: p.path.clone(), number: p.number, start: p.start, size: p.size, new: false },
        None => {
            if size < ESP_SIZE + GIB {
                bail!("the largest free space on {} is {}", disk.describe(), human(size));
            }
            let s = Slot { path: part_path(&disk.path, number), number, start, size: ESP_SIZE, new: true };
            script += &script_line(disk, &s, ESP_TYPE, "EFI");
            number += 1;
            start += ESP_SIZE;
            size -= ESP_SIZE;
            s
        }
    };
    if number > 128 {
        bail!("{} has no partition numbers left", disk.describe());
    }
    let root = Slot { path: part_path(&disk.path, number), number, start, size, new: true };
    script += &script_line(disk, &root, LINUX_TYPE, "native");
    let sfdisk = ["sfdisk", "--append", "--wipe", "never", "--wipe-partitions", "always", &disk.path].map(String::from).to_vec();
    Ok(Placement { esp, root, sfdisk, script })
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub const DISKS: &str = include_str!("../tests/lsblk.json");

    pub fn disk(name: &str) -> Disk {
        parse(DISKS, &[]).unwrap().into_iter().find(|d| d.name == name).unwrap()
    }

    #[test]
    fn partition_names() {
        for (disk, part) in [("/dev/nvme0n1", "/dev/nvme0n1p2"), ("/dev/mmcblk0", "/dev/mmcblk0p2"), ("/dev/sda", "/dev/sda2"), ("/dev/vda", "/dev/vda2"), ("/dev/nbd0", "/dev/nbd0p2")] {
            assert_eq!(part_path(disk, 2), part);
        }
    }

    #[test]
    fn partition_numbers_without_lsblks() {
        let gone = DISKS.replace("\"partn\"", "\"not-given\"");
        assert_ne!(gone, DISKS);
        let numbers = |json: &str| parse(json, &[]).unwrap().iter().flat_map(|d| d.parts.iter().map(|p| p.number)).collect::<Vec<_>>();
        assert_eq!(numbers(&gone), numbers(DISKS));
    }

    #[test]
    fn disks_in_use_say_why() {
        let busy = |n: &str| disk(n).busy.unwrap_or_default();
        assert_eq!(busy("vda"), "");
        assert!(busy("nvme0n1").contains("mounted at /boot"));
        assert!(busy("sda").contains("mounted at /run/native/iso"), "the ISO's stick");
        assert!(busy("sdb").contains("native ISO"), "the ISO's stick, copied to memory and not mounted");
        assert!(busy("sdc").contains("in use by vg-data (lvm)"), "an active volume, not mounted");
        assert!(busy("sdd").contains("swap"));
        let btrfs = parse(DISKS, &["vdb1".into()]).unwrap();
        assert!(btrfs.iter().find(|d| d.name == "vdb").unwrap().busy.is_some());
        assert!(parse(DISKS, &[]).unwrap().iter().all(|d| !d.name.starts_with("zram") && !d.name.starts_with("loop") && !d.name.contains("boot")));
    }

    #[test]
    fn a_swapped_or_changed_disk_is_noticed() {
        let was = disk("vdb");
        assert_eq!(was.changed(&was.clone()), None);
        let mut now = was.clone();
        now.serial = "OTHER".into();
        assert!(was.changed(&now).unwrap().contains("another disk"));
        now = was.clone();
        now.size += 512;
        assert!(was.changed(&now).is_some());
        now = was.clone();
        now.parts.pop();
        assert!(was.changed(&now).unwrap().contains("partitions changed"));
        now = was.clone();
        now.busy = Some("vdb1 is mounted at /mnt".into());
        assert!(was.changed(&now).unwrap().contains("mounted"));
    }

    #[test]
    fn wipe_fills_the_disk() {
        let d = disk("vda");
        let p = wipe(&d).unwrap();
        assert_eq!((p.esp.start, p.esp.size), (MIB, GIB));
        assert_eq!(p.root.start, MIB + GIB);
        assert!(p.root.start + p.root.size <= d.size - MIB && d.size - (p.root.start + p.root.size) < 3 * MIB);
        assert!(p.script.starts_with("label: gpt\n") && p.script.contains("1 : start=2048, size=2097152,"));
        assert_eq!(p.sfdisk.last().unwrap(), "/dev/vda");
        // 4096-byte sectors: the script counts in them.
        let p = wipe(&Disk { sector: 4096, ..d.clone() }).unwrap();
        assert!(p.script.contains("1 : start=256, size=262144,"));
        assert!(wipe(&Disk { size: GIB, ..d }).is_err());
    }

    fn overlaps(d: &Disk, s: &Slot) -> bool {
        d.parts.iter().any(|p| s.start < p.start + p.size && p.start < s.start + s.size)
    }

    #[test]
    fn free_space_keeps_every_partition() {
        // vdb: a 100 MiB ESP and Windows, then a gap.
        let d = disk("vdb");
        let p = free_space(&d).unwrap();
        assert!(!p.script.contains("label"), "no new partition table");
        assert!(p.sfdisk.contains(&"--append".to_string()));
        assert!(p.esp.new && p.root.new, "the ESP there is too small for native's images");
        for s in [&p.esp, &p.root] {
            assert!(!overlaps(&d, s) && d.parts.iter().all(|x| x.number != s.number && x.path != s.path));
        }
    }

    #[test]
    fn free_space_reuses_a_big_esp() {
        let mut d = disk("vdb");
        d.parts[0].size = 600 * MIB;
        d.parts[1].start = d.parts[0].start + 600 * MIB;
        let p = free_space(&d).unwrap();
        assert!(!p.esp.new && p.esp.path == "/dev/vdb1");
        assert_eq!(p.script.lines().count(), 1, "only root is made");
        assert!(!overlaps(&d, &p.root));
    }

    #[test]
    fn free_space_needs_room_and_gpt() {
        let mut d = disk("vdb");
        d.pttype = "dos".into();
        assert!(free_space(&d).is_err());
        d.pttype = "gpt".into();
        d.parts[1].size = d.size - d.parts[1].start - MIB;
        assert!(free_space(&d).is_err());
    }

    #[test]
    fn gaps_out_of_order() {
        let mut d = disk("vdb");
        d.parts.reverse();
        assert_eq!(largest_gap(&d), largest_gap(&disk("vdb")));
        d.parts.clear();
        assert_eq!(largest_gap(&d).unwrap().0, MIB);
    }
}
