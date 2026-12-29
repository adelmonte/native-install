//! What the installer reads from the machine and the ISO before it plans.

use crate::config::Config;
use crate::disks::{self, Disk};
use anyhow::{Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

pub const ISO_REPO: &str = "/run/native/repo";

#[derive(Debug, Clone, Default)]
pub struct Pkg {
    pub base: String,
    pub description: String,
}

/// The ISO's package repo: a directory with index.toml.
#[derive(Debug, Clone, Default)]
pub struct Repo {
    pub dir: PathBuf,
    pub packages: BTreeMap<String, Pkg>,
    /// Names packages provide, and groups: `native install` takes them too.
    pub also: BTreeSet<String>,
}

impl Repo {
    pub fn load(dir: &Path) -> Result<Repo> {
        let path = dir.join("index.toml");
        let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        Repo::parse(dir, &text).with_context(|| format!("reading {}", path.display()))
    }

    pub fn parse(dir: &Path, text: &str) -> Result<Repo> {
        let t: toml::Table = text.parse()?;
        let mut r = Repo { dir: dir.into(), ..Default::default() };
        for p in t.get("package").and_then(|v| v.as_array()).into_iter().flatten() {
            let s = |k: &str| p.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
            for k in ["provides", "groups"] {
                for v in p.get(k).and_then(|v| v.as_array()).into_iter().flatten().filter_map(|v| v.as_str()) {
                    r.also.insert(v.split(['=', '<', '>']).next().unwrap_or(v).to_string());
                }
            }
            r.packages.insert(s("name"), Pkg { base: s("base"), description: s("description") });
        }
        Ok(r)
    }

    pub fn has(&self, name: &str) -> bool {
        self.packages.contains_key(name) || self.also.contains(name)
    }
}

/// A filesystem mounted under /mnt, for the manual layout.
#[derive(Debug, Clone, PartialEq)]
pub struct Mount {
    /// Its place in the new system: "/", "/boot", "/home".
    pub at: String,
    pub device: String,
    pub fstype: String,
    /// The subvolume, on btrfs.
    pub subvol: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Machine {
    pub disks: Vec<Disk>,
    pub efi: bool,
    /// intel-ucode or amd-ucode.
    pub microcode: Option<String>,
    pub repo: Option<Repo>,
    pub mounts: Vec<Mount>,
    /// The manual layout's encrypted root: its partition and its mapper name.
    pub unlocked: Option<(String, String)>,
    pub mapper_root: bool,
    /// Directories with networks joined on the ISO.
    pub networks: Vec<String>,
    /// The ISO's name servers, as resolv.conf lines: network-daemon leaves
    /// that file to the user, and a new system's is empty.
    pub resolv: Option<String>,
    /// The Vulkan driver packages for the graphics cards found.
    pub vulkan: Vec<String>,
    /// This processor's name, as gcc knows it.
    pub march: Option<String>,
    /// The character set of the config's locale.
    pub charset: Option<String>,
}

impl Machine {
    /// `lsblk`: a saved lsblk output to use in place of this machine's (--dry-run only).
    pub fn read(repo: Option<&Path>, lsblk: Option<&Path>) -> Result<Machine> {
        let json = match lsblk {
            Some(p) => std::fs::read_to_string(p).with_context(|| format!("reading {}", p.display()))?,
            None => disks::lsblk()?,
        };
        let mounts = mounts_under("/mnt", &std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default());
        let dir = repo.map(PathBuf::from).unwrap_or_else(iso_repo);
        Ok(Machine {
            disks: disks::parse(&json, &disks::btrfs_members())?,
            efi: Path::new("/sys/firmware/efi").exists(),
            microcode: microcode(&std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default()),
            vulkan: vulkan(std::fs::read_dir("/sys/class/drm").into_iter().flatten().flatten().filter_map(|e| std::fs::read_to_string(e.path().join("device/vendor")).ok())),
            repo: if dir.join("index.toml").exists() { Some(Repo::load(&dir)?) } else { None },
            unlocked: mounts.iter().find(|m| m.at == "/").and_then(|m| unlocked(&json, &m.device)),
            mounts,
            mapper_root: Path::new("/dev/mapper/root").exists(),
            networks: ["/var/lib/iwd", "/var/lib/network-daemon/profiles"].into_iter().filter(|d| std::fs::read_dir(d).is_ok_and(|mut r| r.next().is_some())).map(String::from).collect(),
            resolv: name_servers(&std::fs::read_to_string("/etc/resolv.conf").unwrap_or_default()),
            march: march(),
            charset: None,
        })
    }

    pub fn has(&self, package: &str) -> bool {
        self.repo.as_ref().is_some_and(|r| r.has(package))
    }

    /// Fill in what depends on the choices.
    pub fn look_up(&mut self, c: &Config) {
        self.charset = locales().into_iter().find(|(l, _)| *l == c.system.locale).map(|(_, cs)| cs);
    }
}

/// The first file:// repo in the ISO's own native.toml.
fn iso_repo() -> PathBuf {
    let text = std::fs::read_to_string("/etc/native.toml").unwrap_or_default();
    let t: toml::Table = text.parse().unwrap_or_default();
    let servers = t.get("repos").and_then(|r| r.as_array()).into_iter().flatten().filter_map(|r| r.get("server")?.as_str());
    servers.filter_map(|s| s.strip_prefix("file://")).map(PathBuf::from).next().unwrap_or_else(|| ISO_REPO.into())
}

/// Not one on this machine itself: the new system doesn't run it.
fn name_servers(resolv: &str) -> Option<String> {
    let keep = |l: &&str| l.strip_prefix("nameserver").is_some_and(|a| !a.trim().is_empty() && !a.trim().starts_with("127.") && a.trim() != "::1");
    let lines: String = resolv.lines().map(str::trim).filter(keep).map(|l| format!("{l}\n")).collect();
    (!lines.is_empty()).then_some(lines)
}

/// By the PCI vendors of the graphics cards; the software one where none is known.
fn vulkan(vendors: impl Iterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for v in vendors {
        let driver = match v.trim() {
            "0x8086" => "vulkan-intel",
            "0x1002" => "vulkan-radeon",
            "0x10de" => "vulkan-nouveau",
            _ => continue,
        };
        if !out.iter().any(|d| d == driver) {
            out.push(driver.into());
        }
    }
    if out.is_empty() {
        out.push("vulkan-swrast".into());
    }
    out
}

fn microcode(cpuinfo: &str) -> Option<String> {
    let vendor = cpuinfo.lines().find_map(|l| l.strip_prefix("vendor_id")?.split_once(':'))?.1.trim();
    match vendor {
        "GenuineIntel" => Some("intel-ucode".into()),
        "AuthenticAMD" => Some("amd-ucode".into()),
        _ => None,
    }
}

fn march() -> Option<String> {
    let out = Command::new("gcc").args(["-march=native", "-Q", "--help=target"]).env("LC_ALL", "C").output().ok()?;
    let text = String::from_utf8(out.stdout).ok()?;
    let m = text.lines().find_map(|l| l.trim().strip_prefix("-march=")).map(str::trim)?;
    (!m.is_empty() && m != "native").then(|| m.to_string())
}

/// mountinfo writes a space as \040, and so on.
fn unescape(s: &str) -> String {
    [("\\040", " "), ("\\011", "\t"), ("\\012", "\n"), ("\\134", "\\")].iter().fold(s.to_string(), |s, (from, to)| s.replace(from, to))
}

/// The disk filesystems at `root` and under it.
pub fn mounts_under(root: &str, mountinfo: &str) -> Vec<Mount> {
    let mut out: Vec<Mount> = vec![];
    for line in mountinfo.lines() {
        let Some((left, right)) = line.split_once(" - ") else { continue };
        let (l, r): (Vec<&str>, Vec<&str>) = (left.split(' ').collect(), right.split(' ').collect());
        if l.len() < 5 || r.len() < 2 || !r[1].starts_with("/dev/") {
            continue;
        }
        let point = unescape(l[4]);
        let at = match point.strip_prefix(root) {
            Some("") => "/".to_string(),
            Some(rest) if rest.starts_with('/') => rest.to_string(),
            _ => continue,
        };
        let subvol = (r[0] == "btrfs" && l[3] != "/").then(|| unescape(l[3]).trim_start_matches('/').to_string());
        out.retain(|m| m.at != at);
        out.push(Mount { at, device: unescape(r[1]), fstype: r[0].to_string(), subvol });
    }
    out.sort_by(|a, b| a.at.cmp(&b.at));
    out
}

/// The encrypted partition behind `device`, and the name it's open under.
fn unlocked(lsblk: &str, device: &str) -> Option<(String, String)> {
    fn find(v: &serde_json::Value, device: &str) -> Option<(String, String)> {
        for c in v["children"].as_array().into_iter().flatten() {
            if c["path"] == device && c["type"] == "crypt" {
                return Some((v["path"].as_str()?.to_string(), c["name"].as_str()?.to_string()));
            }
            if let Some(f) = find(c, device) {
                return Some(f);
            }
        }
        None
    }
    let v: serde_json::Value = serde_json::from_str(lsblk).ok()?;
    v["blockdevices"].as_array()?.iter().find_map(|d| find(d, device))
}

/// Every locale glibc can make, with its character set.
pub fn locales() -> Vec<(String, String)> {
    let text = std::fs::read_to_string("/usr/share/i18n/SUPPORTED").unwrap_or_default();
    text.lines().filter_map(|l| l.trim_end_matches(['\\', ' ']).split_once([' ', '/'])).map(|(l, c)| (l.to_string(), c.trim().to_string())).collect()
}

pub fn keymaps() -> Vec<String> {
    fn walk(dir: &Path, out: &mut BTreeSet<String>) {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if e.path().is_dir() {
                if name != "include" {
                    walk(&e.path(), out);
                }
            } else if let Some(m) = name.strip_suffix(".map.gz").or_else(|| name.strip_suffix(".map")) {
                out.insert(m.to_string());
            }
        }
    }
    let mut out = BTreeSet::new();
    walk(Path::new("/usr/share/kbd/keymaps/i386"), &mut out);
    out.into_iter().collect()
}

pub fn timezones() -> Vec<String> {
    let text = std::fs::read_to_string("/usr/share/zoneinfo/tzdata.zi").unwrap_or_default();
    let names = text.lines().filter_map(|l| {
        let w: Vec<&str> = l.split_whitespace().collect();
        match w.first() {
            Some(&"Z") => w.get(1).copied(),
            Some(&"L") => w.get(2).copied(),
            _ => None,
        }
    });
    names.map(|n| n.to_string()).collect::<BTreeSet<_>>().into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_an_index() {
        let r = Repo::parse(Path::new("/r"), "[[package]]\nname = \"init-sv-init\"\nbase = \"init-sv\"\ndescription = \"d\"\nprovides = [\"init-rc=1\"]\ngroups = [\"g\"]\n").unwrap();
        assert!(r.has("init-sv-init") && r.has("init-rc") && r.has("g") && !r.has("init"));
        assert_eq!(r.packages["init-sv-init"].base, "init-sv");
    }

    #[test]
    fn mounts_for_a_manual_install() {
        let info = "30 1 259:2 / / rw - ext4 /dev/sda2 rw\n40 30 0:40 /@ /mnt rw shared:1 - btrfs /dev/mapper/root rw\n41 40 0:40 /@home /mnt/home rw - btrfs /dev/mapper/root rw\n42 40 253:1 / /mnt/boot rw - vfat /dev/vda1 rw\n43 40 0:5 / /mnt/proc rw - proc proc rw\n44 30 253:9 / /mnt2 rw - ext4 /dev/vdc1 rw\n";
        let m = mounts_under("/mnt", info);
        assert_eq!(m.iter().map(|m| m.at.as_str()).collect::<Vec<_>>(), ["/", "/boot", "/home"]);
        assert_eq!(m[0].subvol.as_deref(), Some("@"));
        assert_eq!(m[1].subvol, None);
    }

    #[test]
    fn finds_the_encrypted_partition() {
        assert_eq!(unlocked(disks::tests::DISKS, "/dev/mapper/root"), Some(("/dev/nvme0n1p2".into(), "root".into())));
        assert_eq!(unlocked(disks::tests::DISKS, "/dev/vda1"), None);
    }

    #[test]
    fn name_servers_that_work_elsewhere() {
        assert_eq!(name_servers("search lan\nnameserver 127.0.0.1\nnameserver 192.0.2.1\n").as_deref(), Some("nameserver 192.0.2.1\n"));
        assert_eq!(name_servers("# empty\nnameserver ::1\n"), None);
    }

    #[test]
    fn vulkan_by_card() {
        let of = |v: &[&str]| vulkan(v.iter().map(|s| s.to_string()));
        assert_eq!(of(&["0x8086\n", "0x8086\n", "0x10de\n"]), ["vulkan-intel", "vulkan-nouveau"]);
        assert_eq!(of(&["0x1af4\n"]), ["vulkan-swrast"]);
        assert_eq!(of(&[]), ["vulkan-swrast"]);
    }

    #[test]
    fn microcode_by_vendor() {
        assert_eq!(microcode("processor : 0\nvendor_id\t: GenuineIntel\n").as_deref(), Some("intel-ucode"));
        assert_eq!(microcode("vendor_id\t: AuthenticAMD\n").as_deref(), Some("amd-ucode"));
        assert_eq!(microcode(""), None);
    }
}
