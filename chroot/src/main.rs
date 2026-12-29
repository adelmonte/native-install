//! native-chroot: a shell, or a command, inside the system mounted at a
//! directory, with /proc, /sys, /dev, /run, /tmp, the EFI partition and the
//! EFI variables there.
//!
//! The mounts are made in a mount namespace of their own, and what runs
//! inside is in a process namespace of its own: when it exits, everything it
//! left running is stopped and every mount is gone. Nothing is unmounted by
//! hand, and nothing shows outside.

use std::ffi::CString;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, exit};

const USAGE: &str = "usage: native-chroot <root> [command [args...]]

Starts a shell, or the command given, inside the system mounted at <root>.
/proc, /sys, /dev, /run, /tmp, the EFI variables and the EFI partition (from
the system's fstab) are mounted while it runs, and gone when it exits.";

fn die(why: String) -> ! {
    eprintln!("native-chroot: {why}");
    exit(125)
}

fn cstr(p: &Path) -> CString {
    CString::new(p.as_os_str().as_encoded_bytes()).unwrap_or_else(|_| die("a path has a zero byte in it".into()))
}

/// mount(2). `source` and `fstype` empty: not given.
fn mount(source: &str, target: &Path, fstype: &str, flags: libc::c_ulong, data: &str) -> Result<(), String> {
    let (s, t, f, d) = (cstr(Path::new(source)), cstr(target), cstr(Path::new(fstype)), cstr(Path::new(data)));
    let or_null = |c: &CString| if c.is_empty() { std::ptr::null() } else { c.as_ptr() };
    if unsafe { libc::mount(or_null(&s), t.as_ptr(), or_null(&f), flags, or_null(&d).cast()) } != 0 {
        return Err(format!("mounting {}: {}", target.display(), std::io::Error::last_os_error()));
    }
    Ok(())
}

fn is_mounted(p: &Path) -> bool {
    let (Ok(a), Some(Ok(b))) = (p.metadata(), p.parent().map(|d| d.metadata())) else { return false };
    a.dev() != b.dev()
}

/// The EFI partition's line in an fstab: what, where, type, options.
fn esp_line(fstab: &str) -> Option<[&str; 4]> {
    fstab.lines().find_map(|l| {
        let w: Vec<&str> = l.split_whitespace().collect();
        (w.len() >= 4 && !w[0].starts_with('#') && w[2] == "vfat" && ["/boot", "/efi", "/boot/efi"].contains(&w[1])).then(|| [w[0], w[1], w[2], w[3]])
    })
}

fn mount_all(root: &Path) -> Result<(), String> {
    let at = |p: &str| root.join(p);
    for d in ["proc", "sys", "dev", "run", "tmp"] {
        std::fs::create_dir_all(at(d)).map_err(|e| format!("{}: {e}", at(d).display()))?;
    }
    let bind = libc::MS_BIND | libc::MS_REC;
    mount("proc", &at("proc"), "proc", libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC, "")?;
    mount("/sys", &at("sys"), "", bind, "")?;
    mount("/dev", &at("dev"), "", bind, "")?;
    // Its own /run, so nothing inside reaches the daemons outside; udev's
    // records are there for lsblk and blkid.
    mount("run", &at("run"), "tmpfs", libc::MS_NOSUID | libc::MS_NODEV, "mode=0755")?;
    if Path::new("/run/udev").is_dir() {
        std::fs::create_dir(at("run/udev")).map_err(|e| format!("/run/udev: {e}"))?;
        mount("/run/udev", &at("run/udev"), "", bind, "")?;
    }
    mount("tmp", &at("tmp"), "tmpfs", libc::MS_NOSUID | libc::MS_NODEV, "mode=1777")?;

    let vars = at("sys/firmware/efi/efivars");
    if vars.is_dir() {
        if !is_mounted(&vars) {
            mount("efivarfs", &vars, "efivarfs", libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC, "")?;
        }
        // init-sv's boot mounts it read-only; writable for this mount alone.
        let _ = mount("", &vars, "", libc::MS_REMOUNT | libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC, "");
    }

    let fstab = std::fs::read_to_string(at("etc/fstab")).unwrap_or_default();
    if let Some([what, point, fstype, options]) = esp_line(&fstab) {
        let target = at(point.trim_start_matches('/'));
        if !is_mounted(&target) {
            let ok = Command::new("mount").args(["--mkdir", "-t", fstype, "-o", options, what]).arg(&target).status().is_ok_and(|s| s.success());
            if !ok {
                eprintln!("native-chroot: couldn't mount the EFI partition ({what}) at {point}; carrying on without it");
            }
        }
    }
    resolv_conf(root)
}

/// The network's name servers, over the system's own resolv.conf: its file
/// is untouched underneath.
fn resolv_conf(root: &Path) -> Result<(), String> {
    let ours = Path::new("/etc/resolv.conf");
    let theirs = root.join("etc/resolv.conf");
    if !ours.is_file() || !root.join("etc").is_dir() {
        return Ok(());
    }
    match theirs.symlink_metadata() {
        Ok(m) if m.is_file() => mount("/etc/resolv.conf", &theirs, "", libc::MS_BIND, ""),
        // A link into /run, which is empty here: put a copy where it points.
        Ok(m) if m.is_symlink() => {
            let Ok(to) = std::fs::read_link(&theirs) else { return Ok(()) };
            let to = if to.is_absolute() { to } else { Path::new("/etc").join(to) };
            let to: PathBuf = to.components().fold(PathBuf::new(), |mut p, c| {
                match c {
                    std::path::Component::Normal(c) => p.push(c),
                    std::path::Component::ParentDir => {
                        p.pop();
                    }
                    _ => {}
                }
                p
            });
            if to.starts_with("run") {
                let to = root.join(to);
                let _ = to.parent().map(std::fs::create_dir_all);
                let _ = std::fs::copy(ours, to);
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Runs as process 1 of the new namespace.
fn inside(root: &Path, argv: &[String]) -> Result<i32, String> {
    mount_all(root)?;
    std::os::unix::fs::chroot(root).and_then(|_| std::env::set_current_dir("/")).map_err(|e| format!("entering {}: {e}", root.display()))?;
    let shell = ["/bin/bash".to_string()];
    let argv = if argv.is_empty() { &shell[..] } else { argv };
    let mut c = Command::new(&argv[0]);
    c.args(&argv[1..]).env_clear().env("PATH", "/usr/local/sbin:/usr/local/bin:/usr/bin").env("HOME", "/root").env("USER", "root").env("LOGNAME", "root").env("SHELL", "/bin/bash").env("PS1", "[native \\W]# ").env("LANG", "C.UTF-8");
    for k in ["TERM", "COLORTERM", "NO_COLOR"] {
        if let Some(v) = std::env::var_os(k) {
            c.env(k, v);
        }
    }
    // Ctrl-C is for the command, not for this.
    unsafe {
        libc::signal(libc::SIGINT, libc::SIG_IGN);
        libc::signal(libc::SIGQUIT, libc::SIG_IGN);
        c.pre_exec(|| {
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            libc::signal(libc::SIGQUIT, libc::SIG_DFL);
            Ok(())
        });
    }
    let s = c.status().map_err(|e| format!("running {}: {e}", argv[0]))?;
    Ok(s.code().unwrap_or_else(|| 128 + s.signal().unwrap_or(0)))
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None => {
            eprintln!("{USAGE}");
            exit(2)
        }
        Some("-h" | "--help") => {
            println!("{USAGE}");
            return;
        }
        Some("-V" | "--version") => {
            println!("native-chroot {}", env!("CARGO_PKG_VERSION"));
            return;
        }
        Some(a) if a.starts_with('-') => die(format!("unknown option {a}\n{USAGE}")),
        _ => {}
    }
    let root = std::fs::canonicalize(&args[0]).unwrap_or_else(|e| die(format!("{}: {e}", args[0])));
    if root == Path::new("/") {
        die("that's the running system".into());
    }
    if !root.join("usr/bin").is_dir() {
        die(format!("no system in {}: it has no usr/bin (is it mounted?)", root.display()));
    }
    if unsafe { libc::geteuid() } != 0 {
        die("needs root".into());
    }
    if unsafe { libc::unshare(libc::CLONE_NEWNS | libc::CLONE_NEWPID) } != 0 {
        die(format!("making a mount namespace: {}", std::io::Error::last_os_error()));
    }
    // Mounts made from here on stay here; ones unmounted outside go here too.
    if let Err(e) = mount("", Path::new("/"), "", libc::MS_REC | libc::MS_SLAVE, "") {
        die(e);
    }
    match unsafe { libc::fork() } {
        -1 => die(format!("starting a process: {}", std::io::Error::last_os_error())),
        0 => {
            // Gone if this program is killed.
            unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) };
            exit(inside(&root, &args[1..]).unwrap_or_else(|e| die(e)))
        }
        child => {
            unsafe {
                libc::signal(libc::SIGINT, libc::SIG_IGN);
                libc::signal(libc::SIGQUIT, libc::SIG_IGN);
            }
            let mut status = 0;
            while unsafe { libc::waitpid(child, &mut status, 0) } < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {}
            exit(if libc::WIFEXITED(status) { libc::WEXITSTATUS(status) } else { 128 + libc::WTERMSIG(status) })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_esp_in_fstab() {
        let t = "# <device> <mount>\nUUID=aa / ext4 rw 0 1\n#UUID=cc /boot vfat rw 0 2\nUUID=8A2B-1C3D  /boot  vfat  rw,umask=0077  0 2\n";
        assert_eq!(esp_line(t), Some(["UUID=8A2B-1C3D", "/boot", "vfat", "rw,umask=0077"]));
        assert_eq!(esp_line("UUID=aa /boot ext4 rw 0 2\nUUID=b /media/usb vfat rw 0 0\n"), None);
    }
}
