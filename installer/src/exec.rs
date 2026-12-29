//! Runs a plan's steps in order and stops at the first that fails.

use crate::disks::{self, Disk};
use crate::plan::{Action, Input, Piece, Plan, ROOT, SecretRef, shown};
use crate::secret::Secrets;
use anyhow::{Context, Result, bail};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Stdio};

/// What the install does to the machine. Tests stand in for it.
pub trait System {
    /// Run a command to its end, handing each line it prints to `line`.
    /// Its output, or why it failed.
    fn run(&mut self, argv: &[String], input: Option<&[u8]>, line: &mut dyn FnMut(&str)) -> Result<String>;
    fn write(&mut self, path: &str, text: &str, mode: u32, append: bool) -> Result<()>;
    /// The disk as it is now, once nothing else is using it.
    fn disk(&mut self, path: &str) -> Result<Disk>;
    fn free_mib(&mut self, path: &str) -> Result<u64>;
}

pub struct Real;

impl System for Real {
    fn run(&mut self, argv: &[String], input: Option<&[u8]>, line: &mut dyn FnMut(&str)) -> Result<String> {
        let (reader, writer) = std::io::pipe()?;
        let mut child = Command::new(&argv[0])
            .args(&argv[1..])
            .env("LC_ALL", "C.UTF-8")
            .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(writer.try_clone()?)
            .stderr(writer)
            .spawn()
            .with_context(|| format!("running {}", argv[0]))?;
        let fed = match (child.stdin.take(), input) {
            // What's written here is far smaller than a pipe holds, so this can't block.
            (Some(mut stdin), Some(i)) => stdin.write_all(i),
            _ => Ok(()),
        };
        let mut out = String::new();
        let mut lines = BufReader::new(reader);
        let mut buf = vec![];
        while lines.read_until(b'\n', &mut buf)? > 0 {
            let l = String::from_utf8_lossy(&buf).trim_end().to_string();
            line(&l);
            out += &l;
            out.push('\n');
            buf.clear();
        }
        let status = child.wait()?;
        if !status.success() {
            let last = out.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("");
            bail!("{} failed ({status}): {last}", argv[0]);
        }
        fed.with_context(|| format!("writing to {}", argv[0]))?;
        Ok(out)
    }

    fn write(&mut self, path: &str, text: &str, mode: u32, append: bool) -> Result<()> {
        let p = Path::new(path);
        let link = p.symlink_metadata().is_ok_and(|m| m.is_symlink());
        if link && append {
            bail!("{path} is a symlink");
        }
        // A link in the new system would lead to a file of the ISO's.
        if link {
            std::fs::remove_file(p)?;
        }
        if let Some(dir) = p.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let new = !p.exists();
        let mut f = OpenOptions::new().create(true).write(true).append(append).truncate(!append).mode(mode).custom_flags(libc::O_NOFOLLOW).open(p)?;
        f.write_all(text.as_bytes())?;
        if new || !append {
            f.set_permissions(std::fs::Permissions::from_mode(mode))?;
        }
        Ok(())
    }

    fn disk(&mut self, path: &str) -> Result<Disk> {
        let d = disks::list()?.into_iter().find(|d| d.path == path).with_context(|| format!("{path} is gone"))?;
        // The kernel refuses this while anything holds the disk or a partition of it.
        OpenOptions::new().read(true).custom_flags(libc::O_EXCL).open(path).with_context(|| format!("{path} is in use"))?;
        Ok(d)
    }

    fn free_mib(&mut self, path: &str) -> Result<u64> {
        let c = std::ffi::CString::new(path)?;
        let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
            return Err(std::io::Error::last_os_error()).with_context(|| path.to_string());
        }
        Ok(s.f_bavail as u64 * s.f_frsize as u64 / disks::MIB)
    }
}

pub enum Event {
    Start(usize),
    /// The running command's latest line.
    Line(String),
    Done(usize),
    /// A command that may fail did.
    Warning(String),
}

pub struct Log(Option<File>);

impl Log {
    pub fn open(path: &Path) -> Result<Log> {
        let f = OpenOptions::new().create(true).write(true).truncate(true).mode(0o600).open(path).with_context(|| format!("opening the log, {}", path.display()))?;
        Ok(Log(Some(f)))
    }

    pub fn line(&mut self, text: &str) {
        if let Some(f) = &mut self.0 {
            let _ = writeln!(f, "{text}");
        }
    }
}

fn uuid(sys: &mut dyn System, device: &str) -> Result<String> {
    let argv = ["blkid", "-c", "/dev/null", "-s", "UUID", "-o", "value", device].map(String::from);
    let u = sys.run(&argv, None, &mut |_| {})?.trim().to_string();
    if u.is_empty() || !u.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        bail!("blkid gives no UUID for {device}");
    }
    Ok(u)
}

/// What a command reads on stdin.
fn stdin(plan_input: &Input, secrets: &Secrets, users: &[String]) -> Result<Option<Vec<u8>>> {
    let missing = || "no password for it was given";
    Ok(match plan_input {
        Input::None => None,
        Input::Text(t) => Some(t.clone().into_bytes()),
        Input::Secret(SecretRef::Luks) => Some(secrets.luks.as_ref().with_context(missing)?.expose().as_bytes().to_vec()),
        Input::Secret(SecretRef::Root) => Some(format!("root:{}\n", secrets.root.as_ref().with_context(missing)?.expose()).into_bytes()),
        Input::Secret(SecretRef::User(i)) => {
            let s = secrets.users.get(*i).and_then(|s| s.as_ref()).with_context(missing)?;
            Some(format!("{}:{}\n", users[*i], s.expose()).into_bytes())
        }
    })
}

fn act(a: &Action, sys: &mut dyn System, secrets: &Secrets, users: &[String], line: &mut dyn FnMut(&str)) -> Result<()> {
    match a {
        Action::CheckDisk(was) => {
            let now = sys.disk(&was.path)?;
            if let Some(why) = was.changed(&now) {
                bail!("{why}; nothing was written");
            }
        }
        Action::CheckPart(s) => {
            let disk = s.path.trim_end_matches(|c: char| c.is_ascii_digit());
            let parts = disks_part(sys, disk, &s.path)?;
            if (parts.start, parts.size) != (s.start, s.size) {
                bail!("{} isn't where it should be: it starts at byte {} and is {} bytes", s.path, parts.start, parts.size);
            }
        }
        Action::CheckFree { path, mib } => {
            let free = sys.free_mib(path)?;
            if free < *mib {
                bail!("{path} has {free} MiB free, and the boot images need {mib}");
            }
        }
        Action::Run { argv, input, .. } => {
            sys.run(argv, stdin(input, secrets, users)?.as_deref(), line)?;
        }
        Action::Write { path, text, mode, append } => {
            let mut body = String::new();
            for p in text {
                match p {
                    Piece::Text(t) => body += t,
                    Piece::Uuid(d) => body += &uuid(sys, d)?,
                }
            }
            sys.write(path, &body, *mode, *append).with_context(|| format!("writing {path}"))?;
        }
        Action::AddBuildFiles(bases) => {
            let list = sys.run(&["native", "--root", ROOT, "list"].map(String::from), None, &mut |_| {})?;
            let mut dirs: Vec<String> = list.lines().filter_map(|l| bases.get(l.split_whitespace().next()?)).map(|b| format!("/var/lib/native/seed/tree/{b}")).collect();
            dirs.sort();
            dirs.dedup();
            if dirs.is_empty() {
                bail!("native lists nothing installed in {ROOT}");
            }
            let mut argv = ["native-chroot", ROOT, "buildbot", "add"].map(String::from).to_vec();
            argv.extend(dirs);
            sys.run(&argv, None, line)?;
        }
    }
    Ok(())
}

fn disks_part(sys: &mut dyn System, disk_prefix: &str, path: &str) -> Result<disks::Part> {
    // nvme0n1p2's disk is nvme0n1; sda2's is sda.
    let disk = match disk_prefix.strip_suffix('p') {
        Some(d) if d.ends_with(|c: char| c.is_ascii_digit()) => d,
        _ => disk_prefix,
    };
    sys.disk(disk)?.parts.into_iter().find(|p| p.path == path).with_context(|| format!("{path} didn't appear"))
}

/// Run every step. The error names the step that failed; nothing after it
/// ran, and what the install had mounted is unmounted again.
pub fn run(plan: &Plan, sys: &mut dyn System, secrets: &Secrets, users: &[String], log: &mut Log, event: &mut dyn FnMut(Event)) -> Result<()> {
    let n = plan.steps.len();
    for (i, s) in plan.steps.iter().enumerate() {
        event(Event::Start(i));
        log.line(&format!("[{}/{n}] {}: {}", i + 1, s.title, s.detail));
        for a in &s.actions {
            log.line(&a.show());
            let r = act(a, sys, secrets, users, &mut |l| {
                log.line(&format!("  {l}"));
                event(Event::Line(l.to_string()));
            });
            let Err(e) = r else { continue };
            log.line(&format!("FAILED: {e:#}"));
            if let Action::Run { argv, may_fail: true, .. } = a {
                event(Event::Warning(format!("{}: {e:#}", shown(argv))));
                continue;
            }
            // Before the mount step there's nothing to unmount: that failing is fine.
            unmount(plan, sys, log);
            return Err(e.context(format!("step {} of {n}, {}, failed", i + 1, s.title)));
        }
        event(Event::Done(i));
    }
    Ok(())
}

/// Write everything out and unmount the new system. False if some of it is still in use.
pub fn unmount(plan: &Plan, sys: &mut dyn System, log: &mut Log) -> bool {
    let mut ok = true;
    let _ = sys.run(&["sync".to_string()], None, &mut |_| {});
    for argv in &plan.unmount {
        log.line(&format!("# {}", shown(argv)));
        if let Err(e) = sys.run(argv, None, &mut |_| {}) {
            log.line(&format!("  {e:#}"));
            ok = false;
        }
    }
    ok
}

/// The log as it is now, into the new system.
pub fn copy_log(from: &Path) -> Result<()> {
    let mut text = String::new();
    File::open(from)?.read_to_string(&mut text)?;
    Real.write(&format!("{ROOT}/var/log/native-install.log"), &text, 0o600, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::tests::sample;
    use crate::disks::{Slot, tests::disk};
    use crate::plan::{make, tests::*};
    use crate::secret::Secret;

    /// Records what it's told, and fails where a test says.
    #[derive(Default)]
    struct Fake {
        ran: Vec<Vec<String>>,
        fed: Vec<(String, String)>,
        written: Vec<(String, String)>,
        /// The disk each read finds, in turn; the last one stays.
        disks: Vec<Disk>,
        fail: Option<&'static str>,
        free: u64,
    }

    impl System for Fake {
        fn run(&mut self, argv: &[String], input: Option<&[u8]>, line: &mut dyn FnMut(&str)) -> Result<String> {
            self.ran.push(argv.to_vec());
            if let Some(i) = input {
                self.fed.push((argv.join(" "), String::from_utf8_lossy(i).into_owned()));
            }
            line("some output");
            if self.fail.is_some_and(|f| argv.join(" ").contains(f)) {
                bail!("{} failed", argv[0]);
            }
            Ok(if argv[0] == "blkid" { format!("UUID-{}\n", argv.last().unwrap().rsplit('/').next().unwrap()) } else { String::new() })
        }
        fn write(&mut self, path: &str, text: &str, _: u32, _: bool) -> Result<()> {
            self.written.push((path.into(), text.into()));
            Ok(())
        }
        fn disk(&mut self, _: &str) -> Result<Disk> {
            Ok(if self.disks.len() > 1 { self.disks.remove(0) } else { self.disks[0].clone() })
        }
        fn free_mib(&mut self, _: &str) -> Result<u64> {
            Ok(self.free)
        }
    }

    /// vda, and vda once the wipe has partitioned it.
    fn vda() -> Vec<Disk> {
        let before = disk("vda");
        let at = disks::wipe(&before).unwrap();
        let part = |s: &Slot| disks::Part { name: s.path.replace("/dev/", ""), path: s.path.clone(), number: s.number, start: s.start, size: s.size, parttype: String::new(), fstype: String::new(), label: String::new() };
        let after = Disk { parts: vec![part(&at.esp), part(&at.root)], ..before.clone() };
        vec![before, after]
    }

    fn secrets() -> Secrets {
        Secrets { luks: Some(Secret::new("LUKSPASS".into())), root: Some(Secret::new("ROOTPASS".into())), users: vec![Some(Secret::new("USERPASS".into()))] }
    }

    fn go(c: &crate::config::Config, sys: &mut Fake, log: &mut Log) -> (Result<()>, Vec<String>) {
        let plan = make(c, &machine(c, &[]), &profiles()).unwrap();
        let mut warnings = vec![];
        let r = run(&plan, sys, &secrets(), &["you".into()], log, &mut |e| {
            if let Event::Warning(w) = e {
                warnings.push(w)
            }
        });
        (r, warnings)
    }

    #[test]
    fn a_whole_install() {
        let mut sys = Fake { disks: vda(), ..Default::default() };
        let (r, w) = go(&sample(), &mut sys, &mut Log(None));
        r.unwrap();
        assert!(w.is_empty());
        let fstab = &sys.written.iter().find(|(p, _)| p == "/mnt/etc/fstab").unwrap().1;
        assert!(fstab.contains("UUID=UUID-vda2  /  ext4  rw,relatime  0 1\nUUID=UUID-vda1  /boot  vfat"));
        let cmdline = &sys.written.iter().find(|(p, _)| p == "/mnt/etc/kernel/cmdline").unwrap().1;
        assert_eq!(cmdline, "root=UUID=UUID-vda2 ro quiet\n");
        assert!(sys.ran.iter().all(|a| a[0] != "umount"), "it stays mounted for the shell offered at the end");
    }

    #[test]
    fn nothing_runs_on_a_disk_that_changed() {
        let mut other = disk("vda");
        other.serial = "ANOTHER".into();
        let mut used = disk("vda");
        used.busy = Some("vda1 is mounted at /media".into());
        for now in [other, used] {
            let mut sys = Fake { disks: vec![now], ..Default::default() };
            let e = format!("{:#}", go(&sample(), &mut sys, &mut Log(None)).0.unwrap_err());
            assert!(e.contains("step 1 of 8, partition, failed") && e.contains("nothing was written"), "{e}");
            assert!(sys.ran.iter().all(|a| ["sync", "umount"].contains(&a[0].as_str())), "{:?}", sys.ran);
            assert!(sys.written.is_empty());
        }
    }

    #[test]
    fn a_partition_in_the_wrong_place_is_not_formatted() {
        let mut d = vda();
        d[1].parts[1].start += 512;
        let mut sys = Fake { disks: d, ..Default::default() };
        assert!(go(&sample(), &mut sys, &mut Log(None)).0.is_err());
        assert!(!sys.ran.iter().any(|a| a[0].starts_with("mkfs")));
    }

    #[test]
    fn a_failure_stops_there_and_unmounts() {
        let mut c = sample();
        c.disk.encrypt = true;
        let mut sys = Fake { disks: vda(), fail: Some("native --root"), ..Default::default() };
        let e = format!("{:#}", go(&c, &mut sys, &mut Log(None)).0.unwrap_err());
        assert!(e.contains("step 5 of 9, install, failed"), "{e}");
        let after: Vec<&str> = sys.ran.iter().skip_while(|a| a[0] != "native").skip(1).map(|a| a[0].as_str()).collect();
        assert_eq!(after, ["sync", "umount", "cryptsetup"]);
        assert!(!sys.written.iter().any(|(p, _)| p.contains("fstab")));
    }

    #[test]
    fn a_service_that_will_not_enable_is_a_warning_but_the_login_prompt_is_not() {
        let mut sys = Fake { disks: vda(), fail: Some("svctrl enable iwd"), ..Default::default() };
        let (r, w) = go(&sample(), &mut sys, &mut Log(None));
        r.unwrap();
        assert_eq!(w.len(), 1);
        let mut sys = Fake { disks: vda(), fail: Some("svctrl enable getty@tty1"), ..Default::default() };
        assert!(go(&sample(), &mut sys, &mut Log(None)).0.is_err());
    }

    #[test]
    fn secrets_go_to_stdin_only() {
        let mut c = sample();
        c.disk.encrypt = true;
        let path = std::env::temp_dir().join(format!("native-install-log-{}", std::process::id()));
        let mut log = Log::open(&path).unwrap();
        let mut sys = Fake { disks: vda(), ..Default::default() };
        go(&c, &mut sys, &mut log).0.unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let elsewhere = format!("{text}{:?}{:?}{:?}", sys.ran, sys.written, secrets());
        for s in ["LUKSPASS", "ROOTPASS", "USERPASS"] {
            assert!(!elsewhere.contains(s), "{s}");
            assert!(sys.fed.iter().any(|(_, i)| i.contains(s)));
        }
        // The passphrase exactly as typed: a line break would be part of the key.
        assert!(sys.fed.iter().filter(|(c, _)| c.starts_with("cryptsetup")).all(|(_, i)| i == "LUKSPASS"));
        assert!(sys.fed.iter().any(|(c, i)| c.ends_with("chpasswd") && i == "you:USERPASS\n"));
    }

    #[test]
    fn real_commands_report_failure_and_output() {
        let argv = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let mut seen = vec![];
        let out = Real.run(&argv(&["cat"]), Some(b"one\ntwo"), &mut |l| seen.push(l.to_string())).unwrap();
        assert_eq!((out.as_str(), seen.len()), ("one\ntwo\n", 2));
        assert!(Real.run(&argv(&["false"]), None, &mut |_| {}).is_err());
        assert!(Real.run(&argv(&["no-such-command"]), None, &mut |_| {}).is_err());
    }

    #[test]
    fn writes_never_follow_a_link_out() {
        let dir = std::env::temp_dir().join(format!("native-install-w-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (outside, link) = (dir.join("outside"), dir.join("link"));
        std::fs::write(&outside, "keep").unwrap();
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        assert!(Real.write(link.to_str().unwrap(), "x", 0o644, true).is_err());
        Real.write(link.to_str().unwrap(), "new", 0o440, false).unwrap();
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "keep");
        assert_eq!(std::fs::read_to_string(&link).unwrap(), "new");
        assert_eq!(std::fs::metadata(&link).unwrap().permissions().mode() & 0o777, 0o440);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
