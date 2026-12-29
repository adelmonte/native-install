//! The boot loader, when one is chosen in /etc/native-boot.toml: its program
//! on the EFI partition, and its menu, one entry per boot image. The images
//! are whole, so a loader only has to start them.

use serde::Deserialize;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const SETTINGS: &str = "/etc/native-boot.toml";
/// The first line of a menu this wrote. A menu without it is the user's.
const MARK: &str = "# Written by native-boot at every run. Delete this line to keep a menu of your own.";
const WINDOWS: &str = "EFI/Microsoft/Boot/bootmgfw.efi";

#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Loader {
    #[default]
    None,
    Limine,
    Grub,
    Refind,
    SystemdBoot,
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub loader: Loader,
    /// Seconds the menu waits.
    pub timeout: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { loader: Loader::None, timeout: 5 }
    }
}

pub fn settings(path: &Path) -> Result<Settings, String> {
    match fs::read_to_string(path) {
        Ok(t) => toml::from_str(&t).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Settings::default()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// One line of the menu: its name, and the image's path from the EFI partition's top.
pub struct Item {
    pub label: String,
    pub path: String,
}

impl Loader {
    pub fn label(self) -> &'static str {
        match self {
            Loader::None => "",
            Loader::Limine => "Limine",
            Loader::Grub => "GRUB",
            Loader::Refind => "rEFInd",
            Loader::SystemdBoot => "systemd-boot",
        }
    }

    /// Its program on the EFI partition.
    pub fn program(self) -> &'static str {
        match self {
            Loader::None => "",
            Loader::Limine => "EFI/limine/limine_x64.efi",
            Loader::Grub => "EFI/grub/grubx64.efi",
            Loader::Refind => "EFI/refind/refind_x64.efi",
            Loader::SystemdBoot => "EFI/systemd/systemd-bootx64.efi",
        }
    }

    /// As a firmware boot entry has it.
    pub fn loader(self) -> String {
        format!("\\{}", self.program().replace('/', "\\"))
    }

    fn package_file(self) -> &'static str {
        match self {
            Loader::None => "",
            Loader::Limine => "/usr/share/limine/BOOTX64.EFI",
            Loader::Grub => "/usr/bin/grub-install",
            Loader::Refind => "/usr/share/refind/refind_x64.efi",
            Loader::SystemdBoot => "/usr/lib/systemd/boot/efi/systemd-bootx64.efi",
        }
    }

    fn menu_file(self) -> &'static str {
        match self {
            Loader::None => "",
            Loader::Limine => "EFI/limine/limine.conf",
            Loader::Grub => "grub/grub.cfg",
            Loader::Refind => "EFI/refind/refind.conf",
            Loader::SystemdBoot => "loader/loader.conf",
        }
    }

    /// Its menu. `windows`: Windows is on the same EFI partition.
    fn menu(self, items: &[Item], timeout: u32, windows: bool) -> String {
        let mut t = format!("{MARK}\n");
        let other = windows.then(|| Item { label: "Windows".into(), path: WINDOWS.into() });
        let all = items.iter().chain(&other);
        match self {
            Loader::None => {}
            Loader::Limine => {
                t += &format!("timeout: {timeout}\n");
                for i in all {
                    t += &format!("\n/{}\n    protocol: efi\n    path: boot():/{}\n", i.label, i.path);
                }
            }
            Loader::Grub => {
                t += &format!("set timeout={timeout}\ninsmod part_gpt\ninsmod fat\ninsmod chain\n");
                for i in all {
                    t += &format!("\nmenuentry \"{}\" {{\n    search --no-floppy --file --set=root /{p}\n    chainloader /{p}\n}}\n", i.label, p = i.path);
                }
            }
            Loader::Refind => {
                // It finds other systems itself; the images are listed here by name.
                t += &format!("timeout {timeout}\nscanfor manual,internal,external,optical\ndont_scan_dirs EFI/Linux\n");
                for i in items {
                    t += &format!("\nmenuentry \"{}\" {{\n    loader /{}\n}}\n", i.label, i.path);
                }
            }
            // It lists EFI/Linux and Windows itself.
            Loader::SystemdBoot => {
                t += &format!("timeout {timeout}\n");
                if let Some(f) = items.first().and_then(|i| i.path.rsplit('/').next()) {
                    t += &format!("default {f}\n");
                }
            }
        }
        t
    }

    /// Put its program and its menu on the EFI partition.
    pub fn install(self, esp: &Path, items: &[Item], timeout: u32) -> Result<(), String> {
        if self == Loader::None {
            return Ok(());
        }
        let from = Path::new(self.package_file());
        if !from.is_file() {
            return Err(format!("{SETTINGS} asks for {}, and {} isn't there: install its package", self.label(), from.display()));
        }
        let to = esp.join(self.program());
        if self == Loader::Grub {
            let mut c = Command::new(from);
            c.args(["--target=x86_64-efi", "--bootloader-id=grub", "--no-nvram"]).arg(format!("--efi-directory={}", esp.display())).arg(format!("--boot-directory={}", esp.display()));
            let out = c.output().map_err(|e| format!("running grub-install: {e}"))?;
            if !out.status.success() {
                return Err(format!("grub-install failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
            }
        } else {
            replace(&to, &fs::read(from).map_err(|e| format!("{}: {e}", from.display()))?)?;
            // rEFInd draws its menu from these.
            if self == Loader::Refind {
                for dir in ["icons", "fonts", "drivers_x64"] {
                    let from = from.with_file_name(dir);
                    for f in fs::read_dir(&from).into_iter().flatten().flatten().filter(|f| f.path().is_file()) {
                        replace(&to.with_file_name(dir).join(f.file_name()), &fs::read(f.path()).map_err(|e| format!("{}: {e}", f.path().display()))?)?;
                    }
                }
            }
        }
        self.write_menu(esp, items, timeout).map(|_| ())
    }

    /// False if the menu is the user's own, and was left alone.
    fn write_menu(self, esp: &Path, items: &[Item], timeout: u32) -> Result<bool, String> {
        let file = esp.join(self.menu_file());
        if fs::read_to_string(&file).is_ok_and(|t| !t.contains(MARK)) {
            crate::say(format!("{} is your own; left alone", file.display()));
            return Ok(false);
        }
        replace(&file, self.menu(items, timeout, esp.join(WINDOWS).is_file()).as_bytes())?;
        Ok(true)
    }
}

/// Write a file whole or not at all.
fn replace(to: &PathBuf, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    if fs::read(to).is_ok_and(|now| now == bytes) {
        return Ok(());
    }
    let new = PathBuf::from(format!("{}.NEW", to.display()));
    let done = fs::create_dir_all(to.parent().unwrap()).and_then(|_| {
        let mut f = fs::File::create(&new)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        fs::rename(&new, to)
    });
    done.map_err(|e| {
        let _ = fs::remove_file(&new);
        format!("{}: {e}", to.display())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn items() -> Vec<Item> {
        [("native", "EFI/Linux/native-linux.efi"), ("native (rescue)", "EFI/Linux/native-linux-rescue.efi")].map(|(l, p)| Item { label: l.into(), path: p.into() }).into()
    }

    #[test]
    fn settings_file() {
        let s: Settings = toml::from_str("loader = \"systemd-boot\"").unwrap();
        assert!(s.loader == Loader::SystemdBoot && s.timeout == 5);
        assert!(toml::from_str::<Settings>("loader = \"lilo\"").is_err());
        assert_eq!(settings(Path::new("/nonexistent/native-boot.toml")).unwrap().loader, Loader::None);
    }

    #[test]
    fn menus() {
        let t = Loader::Limine.menu(&items(), 3, true);
        assert!(t.contains("timeout: 3\n\n/native\n    protocol: efi\n    path: boot():/EFI/Linux/native-linux.efi\n") && t.contains("/Windows\n"), "{t}");
        let t = Loader::Grub.menu(&items(), 3, false);
        assert!(t.contains("menuentry \"native (rescue)\" {\n    search --no-floppy --file --set=root /EFI/Linux/native-linux-rescue.efi\n    chainloader /EFI/Linux/native-linux-rescue.efi\n}") && !t.contains("Windows"), "{t}");
        assert!(Loader::Refind.menu(&items(), 3, true).contains("menuentry \"native\" {\n    loader /EFI/Linux/native-linux.efi\n}"));
        assert!(Loader::SystemdBoot.menu(&items(), 3, true).ends_with("timeout 3\ndefault native-linux.efi\n"));
        assert_eq!(Loader::Grub.loader(), "\\EFI\\grub\\grubx64.efi");
    }

    #[test]
    fn a_menu_of_the_users_own_stays() {
        let esp = std::env::temp_dir().join(format!("native-boot-loader-{}", std::process::id()));
        assert!(Loader::Limine.write_menu(&esp, &items(), 5).unwrap());
        assert!(Loader::Limine.write_menu(&esp, &items(), 9).unwrap());
        let f = esp.join("EFI/limine/limine.conf");
        assert!(fs::read_to_string(&f).unwrap().contains("timeout: 9"));
        fs::write(&f, "timeout: 1\n").unwrap();
        assert!(!Loader::Limine.write_menu(&esp, &items(), 9).unwrap());
        assert_eq!(fs::read_to_string(&f).unwrap(), "timeout: 1\n");
        fs::remove_dir_all(&esp).unwrap();
    }
}
