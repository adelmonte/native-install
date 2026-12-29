//! native-install: installs native from the ISO, from a menu or a config file.

mod config;
mod desktop;
mod disks;
mod exec;
mod machine;
mod menu;
mod plan;
mod profile;
mod secret;

use anyhow::{Context, Result, bail};
use clap::Parser;
use config::Config;
use exec::{Event, Log, Real};
use machine::Machine;
use plan::Plan;
use secret::{Secret, Secrets};
use std::io::{IsTerminal, Write};
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "native-install", version, about = "Install native: a menu, or a config file")]
struct Cli {
    #[command(subcommand)]
    command: Option<Cmd>,
    /// Install from a config file instead of the menu
    #[arg(long, value_name = "FILE")]
    config: Option<PathBuf>,
    /// Print each command it would run, and run none
    #[arg(long)]
    dry_run: bool,
    /// Don't ask for confirmation, nor for anything else (with --config only)
    #[arg(long, requires = "config")]
    yes: bool,
    /// Open the menu, and write the choices to FILE instead of installing
    #[arg(long, value_name = "FILE", conflicts_with_all = ["config", "dry_run"])]
    save: Option<PathBuf>,
    /// What the menu starts with, when the file is there: a config, or part of one
    #[arg(long, value_name = "FILE", default_value = "/etc/native-install.toml")]
    start: PathBuf,
    /// Write the log somewhere else
    #[arg(long, value_name = "FILE", default_value = "/var/log/native-install.log")]
    log: PathBuf,
    /// The package repo, when it isn't the ISO's
    #[arg(long, value_name = "DIR", hide = true)]
    repo: Option<PathBuf>,
    #[arg(long, value_name = "DIR", hide = true, default_value = profile::DIR)]
    profiles: PathBuf,
    /// Plan for the disks in a saved `lsblk --json` instead of this machine's
    #[arg(long, value_name = "FILE", hide = true, requires = "dry_run")]
    lsblk: Option<PathBuf>,
}

#[derive(clap::Subcommand)]
enum Cmd {
    /// Set a desktop up on this system: its packages, login screen and services. Without a name, list them
    Desktop {
        name: Option<String>,
        /// Whose login starts it, for one without a login screen [default: who ran sudo]
        #[arg(long)]
        user: Option<String>,
        /// Print each step, and do none
        #[arg(long)]
        dry_run: bool,
        /// Don't ask before going ahead
        #[arg(long, short)]
        yes: bool,
    },
}

fn main() {
    if let Err(e) = go(&Cli::parse()) {
        eprintln!("native-install: {e:#}");
        std::process::exit(1);
    }
}

fn go(cli: &Cli) -> Result<()> {
    let profiles = profile::load(&cli.profiles)?;
    if let Some(Cmd::Desktop { name, user, dry_run, yes }) = &cli.command {
        return desktop::go(name.as_deref(), user.clone(), *dry_run, *yes, &profiles);
    }
    let mut m = Machine::read(cli.repo.as_deref(), cli.lsblk.as_deref())?;
    let real = !cli.dry_run && cli.save.is_none();
    if real && unsafe { libc::geteuid() } != 0 {
        bail!("installing needs root");
    }
    let Some(path) = &cli.config else {
        let start = if cli.start.exists() { Config::read(&cli.start)?.without_secrets() } else { Config::default() };
        return menu::run(cli.save.as_deref(), cli.dry_run, &cli.log, m, profiles, start);
    };
    let c = Config::load(path)?;
    m.look_up(&c);
    let plan = plan::make(&c, &m, &profiles)?;
    let problems = plan::problems(&c, &m, &profiles, &plan);
    if cli.dry_run {
        return dry_run(&plan, &problems);
    }
    refuse(&problems)?;
    let mut secrets = given(&c)?;
    if cli.yes {
        // Before anything is written, not halfway through.
        let missing = missing(&c, &secrets);
        if !missing.is_empty() {
            bail!("--yes asks nothing, and the config doesn't give {}", missing.join(", "));
        }
    } else {
        if !std::io::stdin().is_terminal() {
            bail!("no terminal to confirm on; --yes installs without asking");
        }
        for w in &plan.warning {
            println!(" {w}");
        }
        print!("\n Type {} to continue: ", plan.confirm);
        std::io::stdout().flush()?;
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        if line.trim() != plan.confirm {
            bail!("stopped; nothing was changed");
        }
        ask(&c, &mut secrets)?;
    }
    install(&plan, &secrets, &c, &cli.log)
}

pub fn dry_run(plan: &Plan, problems: &[String]) -> Result<()> {
    print!("{}", plan.show());
    for n in &plan.notes {
        println!("note: {n}");
    }
    if !problems.is_empty() {
        for p in problems {
            eprintln!("refused: {p}");
        }
        bail!("this install would be refused here, for the reasons above");
    }
    Ok(())
}

pub fn refuse(problems: &[String]) -> Result<()> {
    if !problems.is_empty() {
        bail!("can't install, and nothing was changed:\n  {}", problems.join("\n  "));
    }
    Ok(())
}

/// The secrets the config itself gives: password hashes, and the passphrase's file.
fn given(c: &Config) -> Result<Secrets> {
    let hash = |h: &Option<String>| h.clone().map(Secret::new);
    let mut s = Secrets { luks: None, root: hash(&c.system.root_password_hash), users: c.users.iter().map(|u| hash(&u.password_hash)).collect() };
    if let (true, Some(f)) = (c.disk.encrypt, &c.disk.passphrase_file) {
        let text = std::fs::read_to_string(f).with_context(|| format!("reading the passphrase in {}", f.display()))?;
        let pass = Secret::new(text.strip_suffix('\n').unwrap_or(&text).to_string());
        if let Some(p) = secret::problem(pass.expose()) {
            bail!("the passphrase in {} can't be used: {p}", f.display());
        }
        s.luks = Some(pass);
    }
    Ok(s)
}

pub fn missing(c: &Config, s: &Secrets) -> Vec<String> {
    let mut out = vec![];
    if c.disk.encrypt && s.luks.is_none() {
        out.push("the LUKS passphrase (passphrase_file under [disk])".to_string());
    }
    if !c.system.lock_root && s.root.is_none() {
        out.push("root's password (root_password_hash or lock_root under [system])".to_string());
    }
    for (i, u) in c.users.iter().enumerate() {
        if s.users.get(i).is_none_or(|p| p.is_none()) {
            out.push(format!("{}'s password (password_hash under [[users]])", u.name));
        }
    }
    out
}

fn ask(c: &Config, s: &mut Secrets) -> Result<()> {
    if c.disk.encrypt && s.luks.is_none() {
        s.luks = Some(secret::ask("LUKS passphrase")?);
    }
    if !c.system.lock_root && s.root.is_none() {
        s.root = Some(secret::ask("Root password")?);
    }
    for (u, p) in c.users.iter().zip(&mut s.users) {
        if p.is_none() {
            *p = Some(secret::ask(&format!("Password for {}", u.name))?);
        }
    }
    Ok(())
}

/// Install with plain lines for progress, and unmount at the end.
fn install(plan: &Plan, secrets: &Secrets, c: &Config, log_path: &std::path::Path) -> Result<()> {
    let mut log = Log::open(log_path)?;
    let users: Vec<String> = c.users.iter().map(|u| u.name.clone()).collect();
    let n = plan.steps.len();
    let mut warnings = vec![];
    let r = exec::run(plan, &mut Real, secrets, &users, &mut log, &mut |e| match e {
        Event::Start(i) => println!("[{}/{n}] {:<10} {}", i + 1, plan.steps[i].title, plan.steps[i].detail),
        Event::Warning(w) => warnings.push(w),
        Event::Line(_) | Event::Done(_) => {}
    });
    r.with_context(|| format!("the log is {}", log_path.display()))?;
    exec::copy_log(log_path)?;
    let unmounted = exec::unmount(plan, &mut Real, &mut log);
    for w in &warnings {
        println!("warning: {w}");
    }
    for n in &plan.notes {
        println!("note: {n}");
    }
    println!("native is installed. The settings used are in /var/log/native-install.toml there.");
    if !unmounted {
        println!("Some of {} is still in use; reboot unmounts it.", plan::ROOT);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::tests::sample;

    #[test]
    fn yes_goes_with_a_config_only() {
        assert!(Cli::try_parse_from(["native-install", "--yes"]).is_err());
        assert!(Cli::try_parse_from(["native-install", "--config", "x", "--yes"]).is_ok());
        assert!(Cli::try_parse_from(["native-install", "--lsblk", "x"]).is_err(), "made-up disks are for --dry-run only");
    }

    #[test]
    fn unattended_needs_every_secret() {
        let mut c = sample();
        c.disk.encrypt = true;
        assert_eq!(missing(&c, &given(&c).unwrap()).len(), 3);
        c.users[0].password_hash = Some("$6$a$b".into());
        c.system.lock_root = true;
        let left = missing(&c, &given(&c).unwrap());
        assert!(left.len() == 1 && left[0].contains("passphrase_file"), "{left:?}");
        let f = std::env::temp_dir().join(format!("native-install-pass-{}", std::process::id()));
        std::fs::write(&f, "correct horse\n").unwrap();
        c.disk.passphrase_file = Some(f.clone());
        let s = given(&c).unwrap();
        assert_eq!(s.luks.as_ref().unwrap().expose(), "correct horse");
        assert!(missing(&c, &s).is_empty());
        std::fs::write(&f, "\n").unwrap();
        assert!(given(&c).is_err(), "an empty passphrase");
        std::fs::remove_file(&f).unwrap();
    }
}
