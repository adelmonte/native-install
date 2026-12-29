//! The firmware's boot entries, through efibootmgr.

use std::path::Path;
use std::process::Command;

#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub number: String,
    pub label: String,
    pub partuuid: String,
    pub path: String,
}

impl Entry {
    /// Whether this entry starts `loader` on that partition.
    pub fn starts(&self, partuuid: &str, loader: &str) -> bool {
        self.partuuid.eq_ignore_ascii_case(partuuid) && self.path.get(..loader.len()).is_some_and(|p| p.eq_ignore_ascii_case(loader))
    }

    /// One of ours on that partition, whose image is gone.
    pub fn gone(&self, partuuid: &str, esp: &Path) -> bool {
        self.starts(partuuid, "\\EFI\\Linux\\") && !esp.join(self.path.trim_start_matches('\\').replace('\\', "/")).is_file()
    }
}

/// efibootmgr's output: the entries that start a file, and the boot order.
pub fn parse(text: &str) -> (Vec<Entry>, Vec<String>) {
    let (mut entries, mut order) = (vec![], vec![]);
    for l in text.lines() {
        if let Some(o) = l.strip_prefix("BootOrder: ") {
            order = o.split(',').map(|n| n.trim().to_string()).collect();
        }
        let Some((number, rest)) = l.strip_prefix("Boot").filter(|r| r.is_char_boundary(4)).and_then(|r| r.split_at_checked(4)) else { continue };
        if !number.chars().all(|c| c.is_ascii_hexdigit()) {
            continue;
        }
        let (label, device) = rest.trim_start_matches('*').trim_start().split_once('\t').unwrap_or((rest.trim_start_matches('*').trim(), ""));
        // HD(1,GPT,<guid>,0x800,0x200000)/\EFI\..., or /File(\EFI\...) from older versions.
        let (mut partuuid, mut path) = (String::new(), String::new());
        if let Some((hd, after)) = device.strip_prefix("HD(").and_then(|d| d.split_once(")/")) {
            partuuid = hd.split(',').nth(2).unwrap_or("").to_string();
            path = match after.strip_prefix("File(") {
                Some(f) => f.split(')').next().unwrap_or("").to_string(),
                None => after.to_string(),
            };
        }
        entries.push(Entry { number: number.to_string(), label: label.trim().to_string(), partuuid, path });
    }
    (entries, order)
}

fn efibootmgr(args: &[&str]) -> Result<String, String> {
    let o = Command::new("efibootmgr").args(args).output().map_err(|e| format!("running efibootmgr: {e}"))?;
    if !o.status.success() {
        return Err(format!("efibootmgr: {}", String::from_utf8_lossy(&o.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&o.stdout).into_owned())
}

pub fn read() -> Result<(Vec<Entry>, Vec<String>), String> {
    Ok(parse(&efibootmgr(&["--verbose"])?))
}

pub fn remove(number: &str) -> Result<(), String> {
    efibootmgr(&["--quiet", "--bootnum", number, "--delete-bootnum"]).map(|_| ())
}

/// init-sv mounts the EFI variables read-only: make them writable for this
/// process and what it runs, and leave them as they are for everyone else.
pub fn writable() -> Result<(), String> {
    let vars = c"/sys/firmware/efi/efivars";
    if !Path::new("/sys/firmware/efi").is_dir() {
        return Err("this machine wasn't started with UEFI, so it has no boot entries".into());
    }
    let null = std::ptr::null();
    let flags = libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC;
    let ok = unsafe {
        libc::unshare(libc::CLONE_NEWNS) == 0
            && libc::mount(null, c"/".as_ptr(), null, libc::MS_REC | libc::MS_PRIVATE, null.cast()) == 0
            && (libc::mount(null, vars.as_ptr(), null, libc::MS_REMOUNT | flags, null.cast()) == 0 || libc::mount(c"efivarfs".as_ptr(), vars.as_ptr(), c"efivarfs".as_ptr(), flags, null.cast()) == 0)
    };
    if ok { Ok(()) } else { Err(format!("the EFI variables can't be written: {}", std::io::Error::last_os_error())) }
}

/// The disk and partition the boot entries are for: the mounted EFI partition's.
pub struct Firmware {
    disk: String,
    number: String,
    pub partuuid: String,
}

impl Firmware {
    pub fn on(device: &str) -> Result<Firmware, String> {
        if !Path::new("/sys/firmware/efi").is_dir() {
            return Err("this machine wasn't started with UEFI, so it has no boot entries".into());
        }
        let name = device.rsplit('/').next().unwrap_or("");
        let sys = std::fs::canonicalize(format!("/sys/class/block/{name}")).map_err(|e| format!("{device}: {e}"))?;
        let number = std::fs::read_to_string(sys.join("partition")).map_err(|_| format!("{device} isn't a partition"))?.trim().to_string();
        let disk = sys.parent().and_then(|p| p.file_name()).ok_or("the EFI partition is on no disk")?.to_string_lossy().into_owned();
        let o = Command::new("blkid").args(["-c", "/dev/null", "-s", "PARTUUID", "-o", "value", device]).output().map_err(|e| format!("running blkid: {e}"))?;
        let partuuid = String::from_utf8_lossy(&o.stdout).trim().to_string();
        if partuuid.is_empty() {
            return Err(format!("blkid gives no partition UUID for {device}"));
        }
        Ok(Firmware { disk: format!("/dev/{disk}"), number, partuuid })
    }

    pub fn read(&self) -> Result<(Vec<Entry>, Vec<String>), String> {
        read()
    }

    /// Make an entry, outside the boot order. Its number.
    pub fn create(&self, label: &str, loader: &str, before: &[Entry]) -> Result<String, String> {
        efibootmgr(&["--quiet", "--create-only", "--disk", &self.disk, "--part", &self.number, "--label", label, "--loader", loader])?;
        let (now, _) = read()?;
        let new = now.into_iter().find(|e| e.starts(&self.partuuid, loader) && before.iter().all(|b| b.number != e.number));
        new.map(|e| e.number).ok_or_else(|| format!("the firmware didn't keep the boot entry \"{label}\""))
    }

    pub fn set_order(&self, order: &[String]) -> Result<(), String> {
        efibootmgr(&["--quiet", "--bootorder", &order.join(",")]).map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: &str = "BootCurrent: 0001\nTimeout: 2 seconds\nBootOrder: 0001,0002,0000\nBoot0000* Windows Boot Manager\tHD(1,GPT,AAAA-1,0x800,0x32000)/\\EFI\\MICROSOFT\\BOOT\\BOOTMGFW.EFI57494e\n      dp: 04 01 2a 00\n    data: 57 49\nBoot0001* native\tHD(1,GPT,8d2d9cc2-190e-4414-a218-81b2faec6b13,0x800,0x200000)/\\EFI\\Linux\\native-linux.efi\nBoot0002  native (rescue)\tHD(1,GPT,8d2d9cc2-190e-4414-a218-81b2faec6b13,0x800,0x200000)/File(\\EFI\\Linux\\native-linux-rescue.efi)\nBoot2001* EFI USB Device\tRC\n";

    #[test]
    fn reads_entries() {
        let (e, order) = parse(NOW);
        assert_eq!(order, ["0001", "0002", "0000"]);
        assert_eq!(e.iter().map(|e| e.label.as_str()).collect::<Vec<_>>(), ["Windows Boot Manager", "native", "native (rescue)", "EFI USB Device"]);
        let part = "8D2D9CC2-190E-4414-A218-81B2FAEC6B13";
        assert!(e[1].starts(part, "\\EFI\\Linux\\native-linux.efi"));
        assert!(e[2].starts(part, "\\efi\\linux\\native-linux-rescue.efi"));
        assert!(!e[1].starts("other", "\\EFI\\Linux\\native-linux.efi"), "the same path on another disk is another entry");
        assert!(!e[1].starts(part, "\\EFI\\Linux\\native-linux-native.efi"));
        assert!(e[1].gone(part, Path::new("/nowhere")) && !e[0].gone("AAAA-1", Path::new("/nowhere")));
    }
}
