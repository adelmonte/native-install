//! `native-install desktop`: sets a profile up on the running system, the same
//! way the installer would have. Also a list of steps, which --dry-run prints.

use crate::config::Init;
use crate::exec::{Real, System};
use crate::plan::{self, Action, Input, ROOT, shown};
use crate::profile::Profile;
use anyhow::{Context, Result, bail};
use std::io::{BufRead, IsTerminal, Write};
use std::path::Path;

/// What of the running system the steps depend on.
pub struct Here {
    pub init: Init,
    pub user: Option<String>,
    /// Package names that are installed.
    pub installed: Vec<String>,
    /// The user's login file starts something on tty1 already.
    pub starts: bool,
    /// Files of the profile's that are there with other contents.
    pub kept: Vec<String>,
}

fn run(argv: &[&str]) -> Action {
    Action::Run { argv: argv.iter().map(|a| a.to_string()).collect(), input: Input::None, may_fail: false }
}

fn native(verb: &str, packages: &[String]) -> Action {
    let mut argv = vec!["native", verb, "-y"];
    argv.extend(packages.iter().map(String::as_str));
    run(&argv)
}

/// The installer's own actions are for a system under ROOT; here it's this one.
fn here(a: Action) -> Action {
    let path = |p: String| p.strip_prefix(ROOT).map(String::from).unwrap_or(p);
    match a {
        Action::Run { argv, input, may_fail } => {
            let argv = if argv.starts_with(&["native-chroot".to_string(), ROOT.to_string()]) { argv[2..].to_vec() } else { argv.into_iter().map(path).collect() };
            Action::Run { argv, input, may_fail }
        }
        Action::Write { path: p, text, mode, append } => Action::Write { path: path(p), text, mode, append },
        a => a,
    }
}

fn disable(init: Init, service: &str) -> Action {
    let argv: &[&str] = match init {
        Init::InitSv => &["svctrl", "disable", service],
        Init::Systemd => &["systemctl", "disable", service],
        Init::Dinit => &["dinit-services", "disable", service],
        Init::Openrc => &["rc-update", "del", service, "default"],
        Init::Runit => &["runit-services", "disable", service],
        Init::S6 => &["s6-services", "disable", service],
    };
    Action::Run { argv: argv.iter().map(|a| a.to_string()).collect(), input: Input::None, may_fail: true }
}

pub fn steps(p: &Profile, h: &Here) -> Result<(Vec<Action>, Vec<String>)> {
    if p.systemd && h.init != Init::Systemd {
        bail!("{} only works with systemd as the init, and this system has {}", p.name, h.init.name());
    }
    if p.not_systemd && h.init == Init::Systemd {
        bail!("native-install doesn't set up {} with systemd as the init; pick another init, or change its build files after installing", p.name);
    }
    if p.packages.is_empty() || p.id == "base" {
        bail!("{} isn't a desktop", p.name);
    }
    let (mut a, mut notes) = (vec![native("install", &p.packages)], vec![]);
    let mut seat = plan::seat_packages(h.init, p);
    seat.retain(|n| !h.installed.contains(n));
    let elogind = seat.iter().any(|n| n == "elogind");
    // The two can't be installed together. Both keep what's running until the restart.
    if elogind && h.installed.iter().any(|n| n == "session-daemon") {
        a.push(disable(h.init, "session-daemon"));
        a.push(run(&["native", "remove", "-y", "session-daemon"]));
    }
    if !seat.is_empty() {
        a.push(native("install", &seat));
    }
    for (path, text) in &p.files {
        if h.kept.contains(path) {
            a.push(run(&["cp", "-a", path, &format!("{path}.bak")]));
        }
        a.push(Action::Write { path: path.clone(), text: vec![plan::Piece::Text(text.clone())], mode: 0o644, append: false });
    }
    a.extend(p.replaces.iter().map(|s| disable(h.init, s)));
    let mut services = p.services.clone();
    if elogind {
        services.push("elogind".into());
    }
    a.extend(services.iter().flat_map(|s| plan::enable(h.init, s)).map(here));
    if p.session.is_some() {
        match &h.user {
            None => notes.push("No user was given (--user), so nothing starts it at login.".into()),
            Some(u) => {
                let file = format!("/home/{u}/.bash_profile");
                for action in plan::user_setup(h.init, p, u, false)?.into_iter().map(here) {
                    match &action {
                        Action::Write { path, .. } if *path == file && h.starts => {
                            notes.push(format!("{file} starts something on tty1 already and was left alone: put {} there to log in to {}.", p.session.as_ref().map(|s| s.run.as_str()).unwrap_or_default(), p.name));
                        }
                        // The copy that a kept settings file would have begun with.
                        Action::Run { argv, .. } if argv[0] == "install" && argv.last().is_some_and(|f| h.kept.contains(f)) => {}
                        Action::Write { path, .. } if h.kept.contains(path) => notes.push(format!("{path} is yours and was left alone.")),
                        _ => a.push(action),
                    }
                }
                if h.init == Init::InitSv && !p.user_services.is_empty() || p.session.as_ref().and_then(|s| s.config.as_ref()).is_some_and(|(_, t)| t.starts_with("#!")) {
                    a.push(run(&["chown", "-R", &format!("{u}:"), &format!("/home/{u}/.config")]));
                }
            }
        }
    }
    notes.push(format!("Restart, then log in to {}.", p.name));
    if p.replaces.iter().any(|s| s == "iwd") {
        notes.push("Wi-Fi networks have to be joined again there: NetworkManager keeps its own list.".into());
    }
    Ok((a, notes))
}

fn init() -> Result<Init> {
    let has = |n: &str| Path::new("/usr/bin").join(n).exists();
    if Path::new("/run/systemd/system").exists() {
        return Ok(Init::Systemd);
    }
    [("svctrl", Init::InitSv), ("dinit-services", Init::Dinit), ("rc-update", Init::Openrc), ("runit-services", Init::Runit), ("s6-services", Init::S6)]
        .into_iter()
        .find(|(n, _)| has(n))
        .map(|(_, i)| i)
        .context("can't tell which init this system has")
}

pub fn go(name: Option<&str>, user: Option<String>, dry_run: bool, yes: bool, profiles: &[Profile]) -> Result<()> {
    let Some(name) = name else {
        for p in profiles.iter().filter(|p| p.id != "base" && !p.packages.is_empty()) {
            println!("{:<15} {}", p.id, p.description);
        }
        return Ok(());
    };
    let p = profiles.iter().find(|p| p.id == name).with_context(|| format!("no desktop {name:?}; `native-install desktop` lists them"))?;
    let user = user.or_else(|| std::env::var("SUDO_USER").ok()).filter(|u| u != "root");
    if let Some(u) = &user
        && (!Path::new("/home").join(u).is_dir() || u.contains('/'))
    {
        bail!("{u} has no folder in /home");
    }
    let sys = &mut Real;
    let list = sys.run(&["native", "list"].map(String::from), None, &mut |_| {})?;
    let other = |path: &str, text: &str| std::fs::read_to_string(path).is_ok_and(|t| t != text);
    let mut kept: Vec<String> = p.files.iter().filter(|(f, t)| other(f, t)).map(|(f, _)| f.clone()).collect();
    if let Some(u) = &user {
        if let Some((f, t)) = p.session.as_ref().and_then(|s| s.config.as_ref()) {
            let f = format!("/home/{u}/{f}");
            kept.extend(other(&f, t).then_some(f));
        }
        for (n, t) in &p.user_services {
            let f = format!("/home/{u}/.config/supervisor/{n}.toml");
            kept.extend(other(&f, &toml::to_string(t)?).then_some(f));
        }
    }
    let h = Here {
        init: init()?,
        installed: list.lines().filter_map(|l| l.split_whitespace().next()).map(String::from).collect(),
        starts: user.as_ref().is_some_and(|u| std::fs::read_to_string(format!("/home/{u}/.bash_profile")).is_ok_and(|t| t.contains("/dev/tty1"))),
        user,
        kept,
    };
    let (actions, notes) = steps(p, &h)?;
    for a in &actions {
        println!("{}", a.show());
    }
    if dry_run {
        notes.iter().for_each(|n| println!("note: {n}"));
        return Ok(());
    }
    if unsafe { libc::geteuid() } != 0 {
        bail!("this needs root: sudo native-install desktop {name}");
    }
    // Everything has to be there before the first change.
    let mut show = |l: &str| println!("  {l}");
    sys.run(&[&["native", "install", "-n", "-y"].map(String::from)[..], &p.packages].concat(), None, &mut |_| {}).context("nothing was changed: add what's missing to your build server first (buildbot add)")?;
    let seat = plan::seat_packages(h.init, p);
    if !seat.is_empty() {
        sys.run(&[&["native", "info"].map(String::from)[..], &seat].concat(), None, &mut |_| {}).context("nothing was changed: add what's missing to your build server first (buildbot add)")?;
    }
    if !yes {
        if !std::io::stdin().is_terminal() {
            bail!("no terminal to confirm on; --yes goes ahead without asking");
        }
        print!("\nSet up {}? [y/N] ", p.name);
        std::io::stdout().flush()?;
        let mut l = String::new();
        std::io::stdin().lock().read_line(&mut l)?;
        if !["y", "yes"].contains(&l.trim().to_lowercase().as_str()) {
            bail!("stopped; nothing was changed");
        }
    }
    for a in &actions {
        let r = match a {
            Action::Run { argv, .. } => {
                println!("# {}", shown(argv));
                sys.run(argv, None, &mut show).map(|_| ())
            }
            Action::Write { path, text, mode, append } => {
                let body: String = text.iter().map(|t| if let plan::Piece::Text(t) = t { t.as_str() } else { "" }).collect();
                println!("writing {path}");
                sys.write(path, &body, *mode, *append)
            }
            _ => Ok(()),
        };
        match (r, a) {
            (Err(e), Action::Run { may_fail: true, .. }) => println!("warning: {e:#}"),
            (r, _) => r?,
        }
    }
    notes.iter().for_each(|n| println!("{n}"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(init: Init) -> Here {
        Here { init, user: Some("ada".into()), installed: vec!["session-daemon".into()], starts: false, kept: vec![] }
    }

    fn show(id: &str, h: &Here) -> Result<(String, String)> {
        let all = crate::profile::tests::all();
        let (a, n) = steps(all.iter().find(|p| p.id == id).unwrap(), h)?;
        Ok((a.iter().map(Action::show).collect::<Vec<_>>().join("\n"), n.join("\n")))
    }

    #[test]
    fn a_compositors_own_example_comes_first() {
        let mut h = at(Init::InitSv);
        let (t, _) = show("hyprland", &h).unwrap();
        let (copy, more) = (t.find("install -Dm644 /usr/share/hypr/hyprland.lua /home/ada/.config/hypr/hyprland.lua").unwrap(), t.find("--exit-with-parent").unwrap());
        assert!(copy < more);
        // One that's there already is neither replaced nor added to.
        h.kept = vec!["/home/ada/.config/hypr/hyprland.lua".into()];
        let (t, n) = show("hyprland", &h).unwrap();
        assert!(!t.contains("hyprland.lua") && n.contains("was left alone"), "{t}");
        // river does nothing without its script, whichever the init.
        for init in [Init::InitSv, Init::Openrc] {
            let (t, _) = show("river", &at(init)).unwrap();
            assert!(t.contains("exec rill") && t.contains("chown -R ada: /home/ada/.config"), "{t}");
        }
    }

    #[test]
    fn every_desktop_on_every_init() {
        for p in crate::profile::tests::all().iter().filter(|p| p.id != "base" && p.id != "other") {
            for init in Init::ALL {
                let r = show(&p.id, &at(init));
                assert_eq!(r.is_err(), p.systemd && init != Init::Systemd || p.not_systemd && init == Init::Systemd, "{} {}", p.id, init.name());
                if let Ok((t, _)) = r {
                    assert!(!t.contains(ROOT) && !t.contains("native-chroot"), "{t}");
                }
            }
        }
    }

    #[test]
    fn elogind_takes_session_daemons_place() {
        let (t, _) = show("lxqt", &at(Init::InitSv)).unwrap();
        let order = ["native install -y lxqt-session", "svctrl disable session-daemon", "native remove -y session-daemon", "native install -y elogind", "svctrl disable iwd", "svctrl enable greetd", "svctrl enable elogind"];
        let at: Vec<usize> = order.iter().map(|o| t.find(o).unwrap_or_else(|| panic!("{o} in {t}"))).collect();
        assert!(at.is_sorted(), "{t}");
        assert!(t.contains("/etc/greetd/config.toml"));
        let (t, _) = show("lxqt", &super::tests::at(Init::Systemd)).unwrap();
        assert!(t.contains("seatd-systemd") && !t.contains("elogind") && !t.contains("remove"), "{t}");
    }

    #[test]
    fn a_users_own_files_stay() {
        let mut h = at(Init::InitSv);
        h.starts = true;
        h.kept = vec!["/home/ada/.config/sway/config".into()];
        let (t, n) = show("sway", &h).unwrap();
        assert!(!t.contains(".bash_profile (") && !t.contains("sway/config"), "{t}");
        assert!(n.contains("bash_profile starts something") && n.contains("sway/config is yours"), "{n}");
    }
}
