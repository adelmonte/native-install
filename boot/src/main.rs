//! native-boot: builds a boot image for every installed kernel with ukigen,
//! and a rescue image beside each, and keeps the firmware's boot entries in
//! step with them. The firmware starts the images itself, or a boot loader
//! does when /etc/native-boot.toml names one.

mod efi;
mod loader;

use efi::{Entry, Firmware};
use loader::{Item, Loader};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, exit};

const USAGE: &str = "usage: native-boot [option]

Builds the boot image of every installed kernel, a rescue image beside each,
and makes sure the firmware has a boot entry for each. Run it after editing
/etc/kernel/cmdline or /etc/native-boot.toml, where a boot loader can be named:
loader = \"limine\", \"grub\", \"refind\" or \"systemd-boot\" (its package installed), and
timeout, the seconds its menu waits. Without one the firmware starts the images.

  --list                  show the images, and the boot entries for them
  --remove-entry <name>   delete one boot entry (the image stays)
  --fallback              also install the image at EFI/BOOT/BOOTX64.EFI on the
                          EFI partition, which firmware starts when it has no
                          entries of its own; later runs keep that copy current
  --hook                  what the package's hook runs: entries and the fallback
                          copy only, with no images built";

const CMDLINE: &str = "/etc/kernel/cmdline";
const RESCUE_CMDLINE: &str = "/etc/kernel/cmdline-rescue";
const UKIGEN: &str = "/etc/ukigen.toml";
const BOOSTER: &str = "/etc/booster.yaml";
const FALLBACK: &str = "EFI/BOOT/BOOTX64.EFI";

fn say(text: String) {
    println!("native-boot: {text}");
}

/// A kernel's image, or its rescue image.
#[derive(Debug, Clone, PartialEq)]
struct Image {
    kernel: String,
    version: String,
    rescue: bool,
}

impl Image {
    fn file(&self, os: &str) -> String {
        format!("{os}-{}{}.efi", self.kernel, if self.rescue { "-rescue" } else { "" })
    }

    /// What the firmware's menu calls it: "native" is the generic kernel's.
    fn label(&self, os: &str) -> String {
        match (self.kernel.as_str(), self.rescue) {
            ("linux", false) => os.to_string(),
            ("linux", true) => format!("{os} (rescue)"),
            (k, false) => format!("{os} ({k})"),
            (k, true) => format!("{os} ({k} rescue)"),
        }
    }

    fn loader(&self, os: &str) -> String {
        format!("\\EFI\\Linux\\{}", self.file(os))
    }
}

/// The installed kernels' images, in the order they should boot: a kernel
/// made for this machine before the generic one, rescue images last.
fn images(modules: &Path) -> Vec<Image> {
    let mut out = vec![];
    for d in fs::read_dir(modules).into_iter().flatten().flatten() {
        if !d.path().join("vmlinuz").is_file() {
            continue;
        }
        let version = d.file_name().to_string_lossy().into_owned();
        let kernel = fs::read_to_string(d.path().join("pkgbase")).map(|s| s.trim().to_string()).ok().filter(|k| !k.is_empty() && !k.contains('/')).unwrap_or_else(|| version.clone());
        out.extend([false, true].map(|rescue| Image { kernel: kernel.clone(), version: version.clone(), rescue }));
    }
    out.sort_by_key(|i| (i.rescue, i.kernel == "linux", i.kernel.clone()));
    out
}

fn os_id() -> String {
    let text = fs::read_to_string("/etc/os-release").or_else(|_| fs::read_to_string("/usr/lib/os-release")).unwrap_or_default();
    text.lines().find_map(|l| l.strip_prefix("ID=")).map(|v| v.trim_matches(['"', '\'']).to_string()).unwrap_or_else(|| "linux".into())
}

/// The mounted EFI partition: where, and its device.
fn esp() -> Result<(PathBuf, String), String> {
    let text = fs::read_to_string("/proc/self/mounts").map_err(|e| e.to_string())?;
    let mounts: Vec<Vec<&str>> = text.lines().map(|l| l.split(' ').collect()).collect();
    for at in ["/boot", "/efi", "/boot/efi"] {
        // The last mount on a directory is the one that shows.
        if let Some(m) = mounts.iter().rev().find(|m| m.len() > 2 && m[1] == at && m[2] == "vfat") {
            return Ok((at.into(), m[0].to_string()));
        }
    }
    Err("no EFI partition is mounted at /boot".into())
}

fn write(path: &str, text: &str) -> Result<(), String> {
    fs::write(path, text).map_err(|e| format!("{path}: {e}"))
}

/// The rescue images' command line: the same one, and init's rescue option.
fn rescue_line(cmdline: &str) -> String {
    format!("{} rescue\n", cmdline.split_whitespace().collect::<Vec<_>>().join(" "))
}

/// ukigen builds the rescue images too when its settings have this, so its
/// hooks keep them current as well.
fn with_rescue_preset(settings: &str) -> Option<String> {
    let has = settings.lines().any(|l| l.split('#').next().unwrap_or("").replace(' ', "").starts_with("[preset.rescue]"));
    (!has).then(|| {
        format!(
            "{}\n# A rescue image per kernel: every driver, and a shell before any service\n# starts. native-boot writes its command line from {CMDLINE}.\n[preset.rescue]\nuniversal = true\ncmdline = \"@{RESCUE_CMDLINE}\"\n",
            if settings.is_empty() || settings.ends_with('\n') { settings.to_string() } else { format!("{settings}\n") }
        )
    })
}

fn build(esp: &Path) -> Result<(), String> {
    let cmdline = fs::read_to_string(CMDLINE).unwrap_or_default();
    if !cmdline.split_whitespace().any(|w| w.starts_with("root=")) {
        // Without it ukigen would use the running system's, the ISO's during an install.
        return Err(format!("{CMDLINE} has no root=: write the kernel's command line there first"));
    }
    write(RESCUE_CMDLINE, &rescue_line(&cmdline))?;
    if let Some(t) = with_rescue_preset(&fs::read_to_string(UKIGEN).unwrap_or_default()) {
        write(UKIGEN, &t)?;
    }
    if !Path::new(BOOSTER).exists() {
        write(BOOSTER, "# What ukigen puts in the initramfs: see ukigen's README.\ncompression: zstd\n")?;
    }
    fs::create_dir_all(esp.join("EFI/Linux")).map_err(|e| format!("{}/EFI/Linux: {e}", esp.display()))?;
    let s = Command::new("ukigen").env("ESP", esp).status().map_err(|e| format!("running ukigen: {e}"))?;
    if !s.success() {
        return Err("ukigen failed".into());
    }
    Ok(())
}

/// Whether a boot image is one of ours: it holds this system's os-release.
fn is_ours(image: &[u8], os: &str) -> bool {
    let id = format!("\nID={os}\n");
    let start = format!("ID={os}\n");
    image.windows(id.len()).any(|w| w == id.as_bytes()) || image.windows(start.len() + 1).any(|w| w[0] == 0 && &w[1..] == start.as_bytes())
}

/// Copy the first image to the path firmware falls back to. `make`: also
/// when there's nothing there yet. Another system's is left alone. True if
/// it's there now.
fn fallback(esp: &Path, first: &Image, os: &str, make: bool) -> Result<bool, String> {
    let to = esp.join(FALLBACK);
    match fs::read(&to) {
        Ok(now) if !is_ours(&now, os) => {
            if make {
                say(format!("{} is another system's; left alone", to.display()));
            }
            return Ok(false);
        }
        Err(_) if !make => return Ok(false),
        _ => {}
    }
    let from = esp.join("EFI/Linux").join(first.file(os));
    let new = to.with_extension("NEW");
    let copied = fs::create_dir_all(to.parent().unwrap()).and_then(|_| fs::copy(&from, &new)).and_then(|_| fs::File::open(&new)?.sync_all()).and_then(|_| fs::rename(&new, &to));
    if let Err(e) = copied {
        let _ = fs::remove_file(&new);
        return Err(format!("copying {} to {}: {e}", from.display(), to.display()));
    }
    say(format!("{} is a copy of {}", to.display(), first.file(os)));
    Ok(true)
}

/// The boot order with ours first: normal images, then rescue ones, then the
/// rest as they were. When nothing is new and `keep` is set, an order the
/// user changed stays.
fn order(now: &[String], normal: &[String], rescue: &[String], added: bool, keep: bool) -> Vec<String> {
    if keep && !added {
        return now.to_vec();
    }
    // Ours in the order they already have between them, when they all have one.
    let mut first = normal.to_vec();
    if !added {
        first.sort_by_key(|n| now.iter().position(|o| o == n).unwrap_or(usize::MAX));
    }
    let ours: Vec<&String> = first.iter().chain(rescue).collect();
    ours.iter().map(|s| s.to_string()).chain(now.iter().filter(|n| !ours.contains(n)).cloned()).collect()
}

fn entries(fw: &Firmware, esp: &Path, images: &[Image], os: &str, keep: bool, chosen: Loader) -> Result<(), String> {
    let (mut now, mut boot_order) = fw.read()?;
    let (mut normal, mut rescue, mut added) = (vec![], vec![], false);
    // The boot loader's comes before the images', which stay in the firmware's own menu.
    let mut loader = None;
    if chosen != Loader::None {
        loader = match now.iter().find(|e| e.starts(&fw.partuuid, &chosen.loader())) {
            Some(e) => Some(e.number.clone()),
            None => {
                added = true;
                let n = fw.create(chosen.label(), &chosen.loader(), &now)?;
                say(format!("boot entry \"{}\" added", chosen.label()));
                (now, boot_order) = fw.read()?;
                Some(n)
            }
        };
    }
    for i in images.iter().filter(|i| esp.join("EFI/Linux").join(i.file(os)).is_file()) {
        let label = i.label(os);
        let old = now.iter().find(|e| e.starts(&fw.partuuid, &i.loader(os)));
        let number = match old {
            Some(e) => e.number.clone(),
            None => {
                added = true;
                let n = fw.create(&label, &i.loader(os), &now)?;
                say(format!("boot entry \"{label}\" added"));
                n
            }
        };
        if i.rescue { rescue.push(number) } else { normal.push(number) }
    }
    let mut want = order(&boot_order, &normal, &rescue, added, keep);
    if let Some(n) = &loader
        && !(keep && !added)
    {
        want.retain(|o| o != n);
        want.insert(0, n.clone());
    }
    if want != boot_order {
        fw.set_order(&want)?;
    }
    if let (Some(first), false) = (normal.first(), want == boot_order && keep)
        && want.first() == Some(first)
        && let Some(i) = images.iter().find(|i| !i.rescue)
    {
        say(format!("boot entry \"{}\" is first in the boot order", i.label(os)));
    }
    Ok(())
}

fn list(fw: Result<Firmware, String>, esp: &Path, images: &[Image], os: &str) -> Result<(), String> {
    let dir = esp.join("EFI/Linux");
    let mut files: Vec<String> = fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.ends_with(".efi")).collect();
    files.sort();
    let (fw, now) = match fw {
        Ok(fw) => {
            let now = fw.read()?.0;
            (fw.partuuid, now)
        }
        Err(e) => {
            say(format!("no boot entries: {e}"));
            (String::new(), vec![])
        }
    };
    for f in &files {
        let size = dir.join(f).metadata().map_or(0, |m| m.len() >> 20);
        let kernel = images.iter().find(|i| i.file(os) == *f).map_or("no installed kernel".to_string(), |i| format!("{} {}", i.version, if i.rescue { "rescue" } else { "" }).trim().to_string());
        let on = now.iter().filter(|e| e.starts(&fw, &format!("\\EFI\\Linux\\{f}"))).map(|e| format!("Boot{} \"{}\"", e.number, e.label)).collect::<Vec<_>>();
        println!("{}  ({kernel}, {size} MiB)  {}", dir.join(f).display(), if on.is_empty() { "no boot entry".into() } else { on.join(", ") });
    }
    for e in now.iter().filter(|e| e.gone(&fw, esp)) {
        println!("Boot{} \"{}\" points at {}, which isn't there", e.number, e.label, e.path);
    }
    if let Ok(b) = fs::read(esp.join(FALLBACK)) {
        println!("{}  ({})", esp.join(FALLBACK).display(), if is_ours(&b, os) { "native's fallback copy" } else { "another system's" });
    }
    Ok(())
}

/// The one entry a name or a number means.
fn named<'a>(entries: &'a [Entry], name: &str) -> Result<&'a Entry, String> {
    let found: Vec<&Entry> = entries.iter().filter(|e| e.label == name || e.number.eq_ignore_ascii_case(name)).collect();
    match found[..] {
        [e] => Ok(e),
        [] => Err(format!("no boot entry \"{name}\"")),
        _ => Err(format!("several entries are called \"{name}\": give a number, {}", found.iter().map(|e| e.number.as_str()).collect::<Vec<_>>().join(" or "))),
    }
}

fn go(args: &[&str]) -> Result<(), String> {
    match args {
        [] | ["--fallback"] | ["--list"] | ["--hook"] | ["--remove-entry", _] => {}
        ["-h" | "--help"] => {
            println!("{USAGE}");
            return Ok(());
        }
        ["-V" | "--version"] => {
            println!("native-boot {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        _ => return Err(format!("unknown arguments\n{USAGE}")),
    }
    let hook = args == ["--hook"];
    // Installing with native --root has no /sys: native-boot runs later, by itself.
    if hook && !Path::new("/sys/firmware/efi").is_dir() {
        return Ok(());
    }
    if unsafe { libc::geteuid() } != 0 {
        return Err("needs root".into());
    }
    if let ["--remove-entry", name] = args {
        efi::writable()?;
        let (now, _) = efi::read()?;
        let e = named(&now, name)?;
        efi::remove(&e.number)?;
        say(format!("boot entry \"{}\" deleted", e.label));
        return Ok(());
    }
    let (esp, device) = esp()?;
    let os = os_id();
    let images = images(Path::new("/usr/lib/modules"));
    let fw = Firmware::on(&device);
    if args == ["--list"] {
        return list(fw, &esp, &images, &os);
    }
    let first = images.iter().find(|i| !i.rescue).ok_or("no kernel is installed in /usr/lib/modules")?;
    if !hook {
        build(&esp)?;
        for i in &images {
            let f = esp.join("EFI/Linux").join(i.file(&os));
            let size = f.metadata().map_err(|e| format!("ukigen made no {}: {e}", f.display()))?.len() >> 20;
            say(format!("{} ({}, {size} MiB)", f.display(), if i.rescue { "rescue".to_string() } else { format!("kernel {}", i.version) }));
        }
    }
    let settings = loader::settings(Path::new(loader::SETTINGS))?;
    let items: Vec<Item> = images.iter().filter(|i| esp.join("EFI/Linux").join(i.file(&os)).is_file()).map(|i| Item { label: i.label(&os), path: format!("EFI/Linux/{}", i.file(&os)) }).collect();
    settings.loader.install(&esp, &items, settings.timeout)?;
    let copied = fallback(&esp, first, &os, args == ["--fallback"]);
    let entered = fw.and_then(|fw| efi::writable().and_then(|_| entries(&fw, &esp, &images, &os, hook, settings.loader)));
    // Firmware that keeps no entries is what the fallback copy is for.
    if let (Ok(true), Err(e)) = (&copied, &entered) {
        eprintln!("native-boot: warning: no boot entries, the firmware will start the fallback copy: {e}");
        return Ok(());
    }
    entered.and(copied.map(|_| ()))
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(e) = go(&args.iter().map(String::as_str).collect::<Vec<_>>()) {
        eprintln!("native-boot: {e}");
        exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(kernel: &str, rescue: bool) -> Image {
        Image { kernel: kernel.into(), version: "1".into(), rescue }
    }

    #[test]
    fn names() {
        assert_eq!(image("linux", false).loader("native"), "\\EFI\\Linux\\native-linux.efi");
        assert_eq!(image("linux", true).file("native"), "native-linux-rescue.efi");
        assert_eq!(image("linux", true).label("native"), "native (rescue)");
        assert_eq!(image("linux-native", false).label("native"), "native (linux-native)");
    }

    #[test]
    fn a_tailored_kernel_boots_before_the_generic_one() {
        let dir = std::env::temp_dir().join(format!("native-boot-{}", std::process::id()));
        for (v, k) in [("7.4.2", "linux"), ("7.4.2-native", "linux-native"), ("7.0-leftover", "")] {
            fs::create_dir_all(dir.join(v)).unwrap();
            if !k.is_empty() {
                fs::write(dir.join(v).join("vmlinuz"), "").unwrap();
                fs::write(dir.join(v).join("pkgbase"), format!("{k}\n")).unwrap();
            }
        }
        let got: Vec<String> = images(&dir).iter().map(|i| i.file("native")).collect();
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(got, ["native-linux-native.efi", "native-linux.efi", "native-linux-native-rescue.efi", "native-linux-rescue.efi"]);
    }

    #[test]
    fn rescue_settings() {
        assert_eq!(rescue_line("root=UUID=a rw quiet\n"), "root=UUID=a rw quiet rescue\n");
        let t = with_rescue_preset("[defaults]\n# [preset.rescue]").unwrap();
        assert!(t.starts_with("[defaults]\n# [preset.rescue]\n") && t.contains("\n[preset.rescue]\nuniversal = true\n"));
        assert_eq!(with_rescue_preset(&t), None, "added once");
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn boot_order() {
        // New entries: ours first, Windows after.
        assert_eq!(order(&s(&["0000"]), &s(&["0001"]), &s(&["0002"]), true, true), s(&["0001", "0002", "0000"]));
        // The hook leaves an order the user changed.
        assert_eq!(order(&s(&["0000", "0001", "0002"]), &s(&["0001"]), &s(&["0002"]), false, true), s(&["0000", "0001", "0002"]));
        assert_eq!(order(&s(&["0000", "0001", "0002"]), &s(&["0001"]), &s(&["0002"]), false, false), s(&["0001", "0002", "0000"]));
        // The user's pick between two kernels stays.
        assert_eq!(order(&s(&["0003", "0001", "0002"]), &s(&["0001", "0003"]), &s(&["0002"]), false, false), s(&["0003", "0001", "0002"]));
    }

    #[test]
    fn the_fallback_never_replaces_another_systems() {
        let esp = std::env::temp_dir().join(format!("native-boot-esp-{}", std::process::id()));
        fs::create_dir_all(esp.join("EFI/Linux")).unwrap();
        let ours = b"MZ...\0NAME=\"Native Linux\"\nID=native\nX=1\n".to_vec();
        fs::write(esp.join("EFI/Linux/native-linux.efi"), &ours).unwrap();
        let i = image("linux", false);
        fallback(&esp, &i, "native", false).unwrap();
        assert!(!esp.join(FALLBACK).exists(), "made only when asked for");
        fallback(&esp, &i, "native", true).unwrap();
        assert_eq!(fs::read(esp.join(FALLBACK)).unwrap(), ours);
        // Ours is kept current without asking.
        let newer = [&ours[..], b"newer"].concat();
        fs::write(esp.join("EFI/Linux/native-linux.efi"), &newer).unwrap();
        fallback(&esp, &i, "native", false).unwrap();
        assert_eq!(fs::read(esp.join(FALLBACK)).unwrap(), newer);
        fs::write(esp.join(FALLBACK), b"MZ Windows Boot Manager").unwrap();
        fallback(&esp, &i, "native", true).unwrap();
        assert_eq!(fs::read(esp.join(FALLBACK)).unwrap(), b"MZ Windows Boot Manager");
        fs::remove_dir_all(&esp).unwrap();
    }

    #[test]
    fn an_entry_by_name_or_number() {
        let e = |n: &str, l: &str| Entry { number: n.into(), label: l.into(), partuuid: String::new(), path: String::new() };
        let all = [e("0001", "native"), e("000A", "native"), e("0002", "Windows Boot Manager")];
        assert_eq!(named(&all, "Windows Boot Manager").unwrap().number, "0002");
        assert!(named(&all, "native").unwrap_err().contains("0001 or 000A"));
        assert_eq!(named(&all, "000a").unwrap().number, "000A");
        assert!(named(&all, "nothing").is_err());
    }
}
