//! The menu: every choice on one screen, a list or a line of input for each,
//! then the confirmation, the progress and what to do after.

use crate::config::{self, Config, Filesystem, Init, Layout, Loader, Server, Swap, User};
use crate::disks::human;
use crate::exec::{self, Event, Log, Real};
use crate::machine::{self, Machine};
use crate::plan::{self, Plan, ROOT};
use crate::profile::Profile;
use crate::secret::{self, Secret, Secrets};
use anyhow::{Result, anyhow, bail};
use crossterm::event::{self, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::backend::Backend;
use ratatui::layout::{Constraint, Flex, Layout as Split, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::{Frame, Terminal};
use std::path::Path;
use std::process::Command;

/// Where keys come from: the terminal, or a test.
pub trait Keys {
    fn next(&mut self) -> Result<KeyEvent>;
    /// Forget what was typed while nothing was asking.
    fn drain(&mut self);
}

struct Terminals;

impl Keys for Terminals {
    fn next(&mut self) -> Result<KeyEvent> {
        loop {
            if let event::Event::Key(k) = event::read()?
                && k.kind != KeyEventKind::Release
            {
                return Ok(k);
            }
        }
    }

    fn drain(&mut self) {
        while event::poll(std::time::Duration::ZERO).unwrap_or(false) {
            let _ = event::read();
        }
    }
}

const ACCENT: Style = Style::new().fg(Color::Green);
const DIM: Style = Style::new().fg(Color::Gray);
const WARN: Style = Style::new().fg(Color::Yellow);
const CHOSEN: Style = Style::new().add_modifier(Modifier::REVERSED);

/// A line of a list. `off`: it can't be picked, and why.
#[derive(Default)]
struct Item {
    label: String,
    note: String,
    off: Option<String>,
}

fn item(label: impl Into<String>, note: impl Into<String>) -> Item {
    Item { label: label.into(), note: note.into(), off: None }
}

struct Ui<B: Backend, K: Keys> {
    term: Terminal<B>,
    keys: K,
}

/// A box in the middle of the screen.
fn popup(f: &mut Frame, title: &str, w: u16, h: u16) -> Rect {
    let [area] = Split::vertical([Constraint::Length(h.min(f.area().height))]).flex(Flex::Center).areas(f.area());
    let [area] = Split::horizontal([Constraint::Length(w.min(f.area().width))]).flex(Flex::Center).areas(area);
    f.render_widget(Clear, area);
    let block = Block::bordered().border_style(ACCENT).title(format!(" {title} "));
    let inner = block.inner(area);
    f.render_widget(block, area);
    inner
}

impl<B: Backend, K: Keys> Ui<B, K>
where
    B::Error: std::error::Error + Send + Sync + 'static,
{
    fn key(&mut self) -> Result<KeyCode> {
        let k = self.keys.next()?;
        // Ctrl-C leaves what's open, as Esc does.
        Ok(if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') { KeyCode::Esc } else { k.code })
    }

    /// A list to pick one line of; typing filters it. `marks`: checkboxes,
    /// changed by Space and kept by Enter.
    fn list(&mut self, title: &str, items: &[Item], at: usize, mut marks: Option<&mut Vec<bool>>) -> Result<Option<usize>> {
        let mut filter = String::new();
        let mut state = ListState::default().with_selected(Some(at));
        loop {
            let words = filter.to_lowercase();
            // Names that start with what was typed come first.
            let mut shown: Vec<usize> = (0..items.len()).filter(|i| items[*i].label.to_lowercase().contains(&words) || items[*i].note.to_lowercase().contains(&words)).collect();
            if !words.is_empty() {
                shown.sort_by_key(|i| !items[*i].label.to_lowercase().starts_with(&words));
            }
            let sel = state.selected().unwrap_or(0).min(shown.len().saturating_sub(1));
            state.select(Some(sel));
            let wide = shown.iter().map(|i| items[*i].label.chars().count()).max().unwrap_or(0).min(40);
            self.term.draw(|f| {
                let area = popup(f, title, 100, (items.len() as u16).saturating_add(4).min(f.area().height.saturating_sub(2)).max(6));
                let [list, foot] = Split::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(area);
                let rows = shown.iter().map(|i| {
                    let it = &items[*i];
                    let mark = marks.as_ref().map_or("", |m| if m[*i] { "[x] " } else { "[ ] " });
                    let label = format!("{mark}{:<wide$}  ", it.label);
                    match &it.off {
                        Some(why) => ListItem::new(Line::from(vec![Span::styled(label, DIM), Span::styled(why.clone(), WARN)])),
                        None => ListItem::new(Line::from(vec![Span::raw(label), Span::styled(it.note.clone(), DIM)])),
                    }
                });
                f.render_stateful_widget(List::new(rows).highlight_style(CHOSEN), list, &mut state);
                let keys = if marks.is_some() { "Space change · Enter done" } else { "Enter pick" };
                let typed = if filter.is_empty() { "type to filter".to_string() } else { format!("filter: {filter}") };
                f.render_widget(Line::styled(format!("{typed} · ↑↓ move · {keys} · Esc back"), DIM), foot);
            })?;
            match self.key()? {
                KeyCode::Esc => return Ok(None),
                KeyCode::Up => state.select(Some(sel.saturating_sub(1))),
                KeyCode::Down => state.select(Some(sel + 1)),
                KeyCode::PageUp => state.select(Some(sel.saturating_sub(10))),
                KeyCode::PageDown => state.select(Some(sel + 10)),
                KeyCode::Char(' ') if marks.is_some() => {
                    if let (Some(m), Some(i)) = (marks.as_mut(), shown.get(sel)) {
                        m[*i] = !m[*i];
                    }
                }
                KeyCode::Enter if marks.is_some() => return Ok(Some(0)),
                KeyCode::Enter => {
                    if let Some(i) = shown.get(sel).filter(|i| items[**i].off.is_none()) {
                        return Ok(Some(*i));
                    }
                }
                KeyCode::Backspace => {
                    filter.pop();
                    state.select(Some(0));
                }
                KeyCode::Char(c) => {
                    filter.push(c);
                    state.select(Some(0));
                }
                _ => {}
            }
        }
    }

    fn pick(&mut self, title: &str, items: &[Item], at: usize) -> Result<Option<usize>> {
        self.list(title, items, at, None)
    }

    /// A line of input under some text. `why`: what's wrong with it, if anything is.
    fn input(&mut self, title: &str, text: &[String], start: &str, hidden: bool, why: &dyn Fn(&str) -> Option<String>) -> Result<Option<Secret>> {
        let mut typed = start.to_string();
        let mut wrong: Option<String> = None;
        loop {
            self.term.draw(|f| {
                let area = popup(f, title, 90, text.len() as u16 + 5);
                let mut lines: Vec<Line> = text.iter().map(|t| Line::raw(t.clone())).collect();
                let line = if hidden { "*".repeat(typed.chars().count()) } else { typed.clone() };
                lines.push(Line::from(vec![Span::styled("> ", ACCENT), Span::raw(line), Span::styled(" ", CHOSEN)]));
                lines.push(Line::default());
                lines.push(match &wrong {
                    Some(w) => Line::styled(w.clone(), WARN),
                    None => Line::styled("Enter done · Esc back", DIM),
                });
                f.render_widget(Paragraph::new(lines), area);
            })?;
            match self.key()? {
                KeyCode::Esc => {
                    drop(Secret::new(typed));
                    return Ok(None);
                }
                KeyCode::Enter => match why(&typed) {
                    None => return Ok(Some(Secret::new(typed))),
                    w => wrong = w,
                },
                KeyCode::Backspace => {
                    typed.pop();
                }
                KeyCode::Char(c) => typed.push(c),
                _ => {}
            }
        }
    }

    fn line(&mut self, title: &str, text: &str, start: &str, why: &dyn Fn(&str) -> Option<String>) -> Result<Option<String>> {
        Ok(self.input(title, &[text.to_string()], start, false, why)?.map(|s| s.expose().to_string()))
    }

    /// A password, twice.
    fn password(&mut self, title: &str) -> Result<Option<Secret>> {
        let usable = |s: &str| secret::problem(s).map(|p| format!("That can't be used: {p}."));
        let Some(first) = self.input(title, &["Type it:".into()], "", true, &usable)? else { return Ok(None) };
        let same = |s: &str| (s != first.expose()).then(|| "They differ. Try again, or Esc to start over.".to_string());
        Ok(self.input(title, &["Type it again:".into()], "", true, &same)?.map(|_| first))
    }

    fn message(&mut self, title: &str, text: &str) -> Result<()> {
        self.term.draw(|f| {
            let area = popup(f, title, 100, (text.lines().count() as u16 * 2 + 4).min(f.area().height));
            f.render_widget(Paragraph::new(format!("{text}\n\nEnter goes back.")).wrap(Wrap { trim: false }), area);
        })?;
        while !matches!(self.key()?, KeyCode::Enter | KeyCode::Esc) {}
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Row {
    Disk,
    Filesystem,
    Encryption,
    Swap,
    Language,
    Keyboard,
    TimeZone,
    Hostname,
    User,
    RootPassword,
    Kernel,
    BootLoader,
    Init,
    Profile,
    Packages,
    Network,
    Services,
    BuildServer,
    Install,
    Save,
    Quit,
}

const ROWS: [(Row, &str); 18] = [
    (Row::Disk, "Disk"),
    (Row::Filesystem, "Filesystem"),
    (Row::Encryption, "Encryption"),
    (Row::Swap, "Swap"),
    (Row::Language, "Language"),
    (Row::Keyboard, "Keyboard"),
    (Row::TimeZone, "Time zone"),
    (Row::Hostname, "Hostname"),
    (Row::User, "User"),
    (Row::RootPassword, "Root password"),
    (Row::Kernel, "Kernel"),
    (Row::BootLoader, "Boot loader"),
    (Row::Init, "Init"),
    (Row::Profile, "Profile"),
    (Row::Packages, "Extra packages"),
    (Row::Network, "Network"),
    (Row::Services, "Services"),
    (Row::BuildServer, "Build server"),
];
const BUTTONS: [Row; 3] = [Row::Install, Row::Save, Row::Quit];

struct Choices {
    c: Config,
    secrets: Secrets,
    m: Machine,
    profiles: Vec<Profile>,
}

impl Choices {
    fn queued(&self) -> bool {
        plan::queued(&self.c, &self.m, &self.profiles).is_ok_and(|q| !q.is_empty())
    }

    /// What's still to be set before Install, if anything.
    fn unset(&self) -> Option<String> {
        if self.c.disk.layout != Layout::Manual && self.c.disk.device.is_empty() {
            return Some("pick a disk".into());
        }
        if self.c.users.is_empty() {
            return Some("set a user".into());
        }
        if let Err(e) = self.c.check() {
            return Some(format!("{e:#}"));
        }
        // Up to the bracket: the rest says how a config file gives it.
        crate::missing(&self.c, &self.secrets).first().map(|m| format!("set {}", m.split(" (").next().unwrap_or(m)))
    }

    fn value(&self, row: Row) -> String {
        let c = &self.c;
        let list = |v: &[String]| if v.is_empty() { "none".to_string() } else { v.join(", ") };
        match row {
            Row::Disk => match c.disk.layout {
                Layout::Manual => format!("manual: what's mounted at {ROOT}"),
                l => match self.m.disks.iter().find(|d| d.path == c.disk.device) {
                    Some(d) => format!("{}  {}  · {}", d.path, human(d.size), if l == Layout::Wipe { "wipe whole disk" } else { "use free space" }),
                    None => "not set".into(),
                },
            },
            Row::Filesystem if c.disk.layout == Layout::Manual => "as mounted".into(),
            Row::Filesystem => c.disk.filesystem.name().into(),
            Row::Encryption if c.disk.encrypt => "LUKS2".into(),
            Row::Encryption => "off".into(),
            Row::Swap => match c.disk.swap {
                Swap::Zram => "zram (half of RAM)".into(),
                Swap::File => format!("swap file, {}", c.disk.swap_size.as_deref().unwrap_or("?")),
                Swap::None => "none".into(),
            },
            Row::Language => c.system.locale.clone(),
            Row::Keyboard => c.system.keymap.clone(),
            Row::TimeZone => c.system.timezone.clone(),
            Row::Hostname => c.system.hostname.clone(),
            Row::User => c.users.first().map_or("not set".into(), |u| u.name.clone()),
            Row::RootPassword if c.system.lock_root => "locked, only sudo gets root".into(),
            Row::RootPassword => if self.secrets.root.is_some() { "set" } else { "not set" }.into(),
            Row::Kernel => c.system.kernel.join(" + "),
            Row::BootLoader if c.system.boot_loader == Loader::None => "none, the firmware starts the kernel".into(),
            Row::BootLoader => c.system.boot_loader.name().into(),
            Row::Init => c.system.init.name().into(),
            Row::Profile => {
                let name = plan::profile(c, &self.profiles).map_or("?", |p| p.name.as_str());
                if self.queued() { format!("{name} (Base now, the rest after the first boot)") } else { name.to_string() }
            }
            Row::Packages => list(&c.install.packages),
            Row::Network => if self.m.networks.is_empty() { "iwd + network-daemon" } else { "iwd + network-daemon, with the networks joined here" }.into(),
            Row::Services if c.install.services_add.is_empty() && c.install.services_remove.is_empty() => "profile defaults".into(),
            Row::Services => {
                let part = |sign: &str, v: &[String]| v.iter().map(|s| format!("{sign}{s}")).collect::<Vec<_>>();
                [part("+", &c.install.services_add), part("-", &c.install.services_remove)].concat().join(" ")
            }
            Row::BuildServer => match c.build.server {
                Server::Later => "later".into(),
                Server::Local => if c.build.now { "this machine, rebuilt during the install".into() } else { "this machine, rebuilt after the first boot".into() },
                Server::Client => c.build.ssh.clone().unwrap_or_default(),
            },
            Row::Install | Row::Save | Row::Quit => String::new(),
        }
    }
}

fn draw(f: &mut Frame, ch: &Choices, at: usize, saving: bool) {
    let [head, _, body, buttons, foot] = Split::vertical([Constraint::Length(1), Constraint::Length(1), Constraint::Length(ROWS.len() as u16 + 1), Constraint::Length(2), Constraint::Min(0)]).areas(f.area());
    f.render_widget(Line::from(vec![Span::styled(" native-install", ACCENT.add_modifier(Modifier::BOLD)), Span::raw(" · native")]), head);
    f.render_widget(Line::styled("↑↓ move · Enter change ", DIM).right_aligned(), head);
    let rows: Vec<Line> = ROWS
        .iter()
        .enumerate()
        .map(|(i, (row, name))| {
            let v = ch.value(*row);
            let style = if v.starts_with("not set") { WARN } else { Style::new() };
            let l = Line::from(vec![Span::raw(format!("   {name:<15} ")), Span::styled(v, style)]);
            if i == at { l.style(CHOSEN) } else { l }
        })
        .collect();
    f.render_widget(Paragraph::new(rows), body);
    let unset = ch.unset();
    let mut line = vec![Span::raw("   ")];
    for (i, b) in BUTTONS.iter().enumerate() {
        let name = match b {
            Row::Install if saving => "Save",
            Row::Install => "Install",
            Row::Save => "Save config…",
            _ => "Quit",
        };
        let style = if *b == Row::Install && unset.is_some() { Style::new().fg(Color::DarkGray) } else { ACCENT };
        line.push(Span::styled(format!(" {name} "), if ROWS.len() + i == at { style.add_modifier(Modifier::REVERSED) } else { style }));
        line.push(Span::raw("       "));
    }
    f.render_widget(Line::from(line), buttons);
    if let Some(u) = unset {
        f.render_widget(Paragraph::new(format!("   To install: {u}.")).style(DIM).wrap(Wrap { trim: false }), foot);
    }
}

/// Change one line. Esc anywhere leaves it as it was.
fn change<B: Backend, K: Keys>(ui: &mut Ui<B, K>, ch: &mut Choices, row: Row) -> Result<()>
where
    B::Error: std::error::Error + Send + Sync + 'static,
{
    let plain = |v: &[String]| v.iter().map(|s| item(s, "")).collect::<Vec<_>>();
    let at = |v: &[String], x: &str| v.iter().position(|s| s == x).unwrap_or(0);
    match row {
        Row::Disk => {
            let mut items: Vec<Item> = ch
                .m
                .disks
                .iter()
                .map(|d| {
                    let parts: Vec<String> = d.parts.iter().map(|p| format!("{} {}", if p.label.is_empty() { &p.fstype } else { &p.label }, human(p.size))).collect();
                    Item { label: format!("{}  {}  {}", d.path, human(d.size), d.model), note: if parts.is_empty() { "empty".into() } else { parts.join(", ") }, off: d.busy.clone() }
                })
                .collect();
            items.push(item("Manual (already mounted)", format!("install to what's mounted at {ROOT}")));
            let Some(i) = ui.pick("Disk", &items, 0)? else { return Ok(()) };
            let Some(d) = ch.m.disks.get(i) else {
                ch.c.disk.layout = Layout::Manual;
                ch.c.disk.encrypt = false;
                return Ok(());
            };
            let path = d.path.clone();
            let how = [item("Wipe whole disk", "erases everything on it"), item("Use free space", "keeps every partition already there")];
            if let Some(l) = ui.pick(&path, &how, 0)? {
                ch.c.disk.device = path;
                ch.c.disk.layout = [Layout::Wipe, Layout::FreeSpace][l];
            }
        }
        Row::Filesystem => {
            let all = [Filesystem::Ext4, Filesystem::Btrfs, Filesystem::Xfs];
            let items = [item("ext4", "simple and well tested"), item("btrfs", "subvolumes, compression, snapshots"), item("xfs", "very large disks and big files")];
            if let Some(i) = ui.pick("Filesystem", &items, all.iter().position(|f| *f == ch.c.disk.filesystem).unwrap_or(0))? {
                ch.c.disk.filesystem = all[i];
            }
        }
        Row::Encryption => {
            if ch.c.disk.layout == Layout::Manual {
                return ui.message("Encryption", "With the manual layout, encrypt and open the partition yourself before mounting it. native-install sees that and sets up the boot for it.");
            }
            let items = [item("Off", ""), item("LUKS2", "a passphrase at every boot; a forgotten one can't be recovered")];
            match ui.pick("Encryption", &items, ch.c.disk.encrypt as usize)? {
                Some(0) => {
                    ch.c.disk.encrypt = false;
                    ch.secrets.luks = None;
                }
                Some(_) => {
                    if let Some(p) = ui.password("LUKS passphrase")? {
                        ch.c.disk.encrypt = true;
                        ch.secrets.luks = Some(p);
                    }
                }
                None => {}
            }
        }
        Row::Swap => {
            let items = [item("zram", "compressed swap in memory, half of RAM"), item("Swap file", "/swapfile on the root, in a size you choose"), item("None", "")];
            match ui.pick("Swap", &items, 0)? {
                Some(1) => {
                    let ok = |s: &str| config::parse_size(s).is_none().then(|| "A size, like 8G.".to_string());
                    if let Some(s) = ui.line("Swap file", "Its size:", ch.c.disk.swap_size.as_deref().unwrap_or("8G"), &ok)? {
                        ch.c.disk.swap = Swap::File;
                        ch.c.disk.swap_size = Some(s);
                    }
                }
                Some(i) => {
                    ch.c.disk.swap = if i == 0 { Swap::Zram } else { Swap::None };
                    ch.c.disk.swap_size = None;
                }
                None => {}
            }
        }
        Row::Language => {
            let all: Vec<String> = machine::locales().into_iter().filter(|(_, c)| c == "UTF-8").map(|(l, _)| l).collect();
            if let Some(i) = ui.pick("Language", &plain(&all), at(&all, &ch.c.system.locale))? {
                ch.c.system.locale = all[i].clone();
            }
        }
        Row::Keyboard => {
            let all = machine::keymaps();
            if let Some(i) = ui.pick("Keyboard", &plain(&all), at(&all, &ch.c.system.keymap))? {
                ch.c.system.keymap = all[i].clone();
                if std::env::var("TERM").is_ok_and(|t| t == "linux") {
                    let _ = Command::new("loadkeys").arg("-q").arg(&all[i]).output();
                }
            }
        }
        Row::TimeZone => {
            let all = machine::timezones();
            if let Some(i) = ui.pick("Time zone", &plain(&all), at(&all, &ch.c.system.timezone))? {
                ch.c.system.timezone = all[i].clone();
            }
        }
        Row::Hostname => {
            let ok = |s: &str| (!config::valid_hostname(s)).then(|| "Letters, digits and - only.".to_string());
            if let Some(s) = ui.line("Hostname", "This machine's name on the network:", &ch.c.system.hostname, &ok)? {
                ch.c.system.hostname = s;
            }
        }
        Row::User => {
            let ok = |s: &str| (!config::valid_user(s)).then(|| "Lowercase letters, digits, - and _, starting with a letter.".to_string());
            let start = ch.c.users.first().map_or(String::new(), |u| u.name.clone());
            let Some(name) = ui.line("User", "Your login name:", &start, &ok)? else { return Ok(()) };
            if let Some(p) = ui.password(&format!("Password for {name}"))? {
                ch.c.users = vec![User::new(name)];
                ch.secrets.users = vec![Some(p)];
            }
        }
        Row::RootPassword => match ui.pick("Root password", &[item("Set a password", ""), item("Lock root", "no root password: only sudo gets root")], ch.c.system.lock_root as usize)? {
            Some(0) => {
                if let Some(p) = ui.password("Root password")? {
                    ch.c.system.lock_root = false;
                    ch.secrets.root = Some(p);
                }
            }
            Some(_) => {
                ch.c.system.lock_root = true;
                ch.secrets.root = None;
            }
            None => {}
        },
        Row::Kernel => {
            let items = [item("linux", "the generic kernel, with every driver"), item("linux + linux-native", "also one tailored to this machine, once a build server is set up")];
            if let Some(i) = ui.pick("Kernel", &items, ch.c.system.kernel.len() - 1)? {
                ch.c.system.kernel = ["linux", "linux-native"][..=i].iter().map(|s| s.to_string()).collect();
            }
        }
        Row::BootLoader => {
            let all = Loader::ALL;
            let note = |l: Loader| match l {
                Loader::None => "the firmware starts the kernel, and its own menu lists the others",
                Loader::Limine => "small, with a menu of the installed kernels",
                Loader::Grub => "GNU GRUB",
                Loader::Refind => "a graphical menu that finds other systems",
                Loader::SystemdBoot => "a plain menu; works with every init",
            };
            let items: Vec<Item> = all
                .iter()
                .map(|l| {
                    let have = *l == Loader::None || ch.m.repo.is_none() || ch.m.has(l.name());
                    Item { label: l.name().into(), note: note(*l).into(), off: (!have).then(|| "not on this ISO".into()) }
                })
                .collect();
            if let Some(i) = ui.pick("Boot loader", &items, all.iter().position(|l| *l == ch.c.system.boot_loader).unwrap_or(0))? {
                ch.c.system.boot_loader = all[i];
            }
        }
        Row::Init => {
            let all = Init::ALL;
            let items: Vec<Item> = all
                .iter()
                .map(|i| {
                    let have = ch.m.repo.is_none() || ch.m.has(i.name());
                    Item { label: i.name().into(), note: if *i == Init::InitSv { "native's own, the default".into() } else { String::new() }, off: (!have).then(|| "not on this ISO".into()) }
                })
                .collect();
            if let Some(i) = ui.pick("Init", &items, all.iter().position(|i| *i == ch.c.system.init).unwrap_or(0))? {
                ch.c.system.init = all[i];
            }
        }
        Row::Profile => {
            let items: Vec<Item> = ch.profiles.iter().map(|p| item(&p.name, &p.description)).collect();
            if let Some(i) = ui.pick("Profile", &items, ch.profiles.iter().position(|p| p.id == ch.c.install.profile).unwrap_or(0))? {
                ch.c.install.profile = ch.profiles[i].id.clone();
                if ch.queued() {
                    ui.message("Profile", &format!("{} isn't on this ISO, so Base is installed now. Set up buildbot after the first boot, here or on another machine: it builds the rest for this processor. The last screen says which packages.", ch.profiles[i].name))?;
                }
            }
        }
        Row::Packages => {
            let Some(repo) = &ch.m.repo else { return ui.message("Extra packages", "There is no package repo here to choose from.") };
            let names: Vec<&String> = repo.packages.keys().collect();
            let items: Vec<Item> = repo.packages.iter().map(|(n, p)| item(n, &p.description)).collect();
            let mut marks: Vec<bool> = names.iter().map(|n| ch.c.install.packages.contains(n)).collect();
            if ui.list("Extra packages", &items, 0, Some(&mut marks))?.is_some() {
                ch.c.install.packages = names.into_iter().zip(marks).filter(|(_, m)| *m).map(|(n, _)| n.clone()).collect();
            }
        }
        Row::Network => {
            ui.message("Network", "iwd runs Wi-Fi, and network-daemon gives addresses. Networks joined here with iwctl are copied to the new system.")?;
        }
        Row::Services => {
            let mut plain_config = ch.c.clone();
            plain_config.install.services_add.clear();
            plain_config.install.services_remove.clear();
            let own = plan::services(&plain_config, &ch.m, &ch.profiles)?;
            let mut all = own.clone();
            all.extend(ch.c.install.services_add.iter().filter(|s| !own.contains(s)).cloned());
            let mut items = plain(&all);
            items.push(item("Add another…", "a service one of the packages brings"));
            let mut marks: Vec<bool> = all.iter().map(|s| !ch.c.install.services_remove.contains(s)).chain([false]).collect();
            if ui.list("Services", &items, 0, Some(&mut marks))?.is_none() {
                return Ok(());
            }
            let more = marks.pop() == Some(true);
            let kept = |on: bool| all.iter().zip(&marks).filter(move |(_, m)| **m == on).map(|(s, _)| s);
            ch.c.install.services_remove = kept(false).filter(|s| own.contains(s)).cloned().collect();
            ch.c.install.services_add = kept(true).filter(|s| !own.contains(s)).cloned().collect();
            let ok = |s: &str| (!config::valid_package(s)).then(|| "A service's name.".to_string());
            if more && let Some(s) = ui.line("Services", "Service to start at boot:", "", &ok)? {
                ch.c.install.services_add.push(s);
            }
        }
        Row::BuildServer => {
            let items = [
                item("Later", "keep the ISO's packages for now; no updates until you set one up"),
                Item { label: "This machine".into(), note: "starts on the ISO's packages, and rebuilds them all for its processor after the first boot".into(), off: ch.m.march.is_none().then(|| "needs gcc on the ISO".into()) },
                Item { label: "This machine, now".into(), note: "rebuilds them all before the first boot: takes hours, and needs the network".into(), off: ch.m.march.is_none().then(|| "needs gcc on the ISO".into()) },
                item("Another machine", "asks for its SSH address and this machine's repo"),
            ];
            match ui.pick("Build server", &items, 0)? {
                Some(3) => {
                    let mut c = ch.c.clone();
                    c.build.server = Server::Client;
                    c.build.now = false;
                    let some = |s: &str| s.is_empty().then(|| "It can't be empty.".to_string());
                    let Some(ssh) = ui.line("Build server", "Its SSH address, like you@buildbot.lan:", c.build.ssh.as_deref().unwrap_or(""), &some)? else { return Ok(()) };
                    let Some(repo) = ui.line("Build server", "This machine's repo, like http://buildbot.lan:8081/buildbot/buildbot-mylaptop:", c.build.repo.as_deref().unwrap_or(""), &some)? else { return Ok(()) };
                    (c.build.ssh, c.build.repo) = (Some(ssh), Some(repo));
                    ch.c = c;
                }
                Some(0) => ch.c.build = config::Build { tree: ch.c.build.tree.take(), index: ch.c.build.index.take(), ..Default::default() },
                Some(i) => {
                    let mut b = config::Build { server: Server::Local, now: i == 2, tree: ch.c.build.tree.clone(), index: ch.c.build.index.clone(), add: ch.c.build.add.clone(), ..Default::default() };
                    let ok = |s: &str| (!s.is_empty() && !config::valid_tree(s)).then(|| "https://… or the whole path of a directory.".to_string());
                    let Some(tree) = ui.line("Build server", "Git address of a tree of build files to follow and add packages from (empty: none):", b.tree.as_deref().unwrap_or(""), &ok)? else { return Ok(()) };
                    b.tree = (!tree.is_empty()).then_some(tree);
                    b.add = if b.tree.is_some() {
                        let ok = |s: &str| s.split_whitespace().find(|p| !config::valid_package(p)).map(|p| format!("{p} isn't a package's or a bundle's name."));
                        let Some(add) = ui.line("Build server", "Packages and bundles from it to build, like @multimedia hexyl (empty: none):", &b.add.join(" "), &ok)? else { return Ok(()) };
                        add.split_whitespace().map(String::from).collect()
                    } else {
                        vec![]
                    };
                    ch.c.build = b;
                }
                None => {}
            }
        }
        Row::Install | Row::Save | Row::Quit => {}
    }
    Ok(())
}

enum Leave {
    Quit,
    Save,
    Install,
}

/// The main screen, until something is picked that leaves it.
fn choose<B: Backend, K: Keys>(ui: &mut Ui<B, K>, ch: &mut Choices, saving: bool) -> Result<Leave>
where
    B::Error: std::error::Error + Send + Sync + 'static,
{
    let last = ROWS.len() + BUTTONS.len() - 1;
    let mut at = 0;
    loop {
        ui.term.draw(|f| draw(f, ch, at, saving))?;
        match ui.key()? {
            KeyCode::Up | KeyCode::BackTab | KeyCode::Left => at = if at == 0 { last } else { at - 1 },
            KeyCode::Down | KeyCode::Tab | KeyCode::Right => at = if at == last { 0 } else { at + 1 },
            KeyCode::Enter if at < ROWS.len() => change(ui, ch, ROWS[at].0)?,
            KeyCode::Enter => match BUTTONS[at - ROWS.len()] {
                Row::Install if ch.unset().is_none() => return Ok(Leave::Install),
                Row::Save => return Ok(Leave::Save),
                Row::Quit => return Ok(Leave::Quit),
                _ => {}
            },
            _ => {}
        }
    }
}

/// Show what's about to happen; true once the disk's name was typed.
fn confirm<B: Backend, K: Keys>(ui: &mut Ui<B, K>, plan: &Plan) -> Result<bool>
where
    B::Error: std::error::Error + Send + Sync + 'static,
{
    let mut text = plan.warning.clone();
    text.push(String::new());
    text.push(format!("Type {} to continue, or Esc to go back:", plan.confirm));
    let right = |s: &str| (s != plan.confirm).then(|| format!("Type {} exactly.", plan.confirm));
    Ok(ui.input("Install", &text, "", false, &right)?.is_some())
}

fn progress(f: &mut Frame, plan: &Plan, at: usize, done: usize, last: &str) {
    let n = plan.steps.len();
    let mut lines: Vec<Line> = vec![Line::styled(" Installing native", ACCENT), Line::default()];
    for (i, s) in plan.steps.iter().enumerate().take(at + 1) {
        let end = if i < done { Span::styled("  done", ACCENT) } else { Span::raw("") };
        lines.push(Line::from(vec![Span::raw(format!(" [{}/{n}] {:<10} {}", i + 1, s.title, s.detail)), end]));
    }
    lines.push(Line::default());
    lines.push(Line::styled(format!("   {last}"), DIM));
    f.render_widget(Paragraph::new(lines), f.area());
}

/// A command's output line without its colour codes and other controls.
fn clean(line: &str) -> String {
    let mut out = String::new();
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else if !c.is_control() {
            out.push(c);
        }
    }
    out.trim().to_string()
}

type Screen = Ui<ratatui::backend::CrosstermBackend<std::io::Stdout>, Terminals>;

/// Install, then offer the shell and the reboot. False: it failed, and the
/// menu comes back.
fn install(ui: &mut Screen, ch: &Choices, plan: &Plan, log_path: &Path) -> Result<bool> {
    let mut log = Log::open(log_path)?;
    let users: Vec<String> = ch.c.users.iter().map(|u| u.name.clone()).collect();
    let (mut at, mut done, mut last, mut warnings) = (0, 0, String::new(), vec![]);
    let r = exec::run(plan, &mut Real, &ch.secrets, &users, &mut log, &mut |e| {
        match e {
            Event::Start(i) => (at, last) = (i, String::new()),
            Event::Done(i) => done = i + 1,
            Event::Line(l) => last = clean(&l),
            Event::Warning(w) => warnings.push(w),
        }
        let _ = ui.term.draw(|f| progress(f, plan, at, done, &last));
    });
    ui.keys.drain();
    if let Err(e) = r {
        ui.message("It stopped", &format!("{e:#}\n\nNothing after that step ran. The log is {}.", log_path.display()))?;
        return Ok(false);
    }
    exec::copy_log(log_path)?;
    let mut notes: Vec<String> = warnings.iter().map(|w| format!("Failed, and can be fixed from the new system: {w}")).collect();
    notes.extend(plan.notes.iter().cloned());
    if !notes.is_empty() {
        ui.message("Installed, with notes", &notes.join("\n"))?;
    }
    let to = plan.disk.as_ref().map_or(ROOT, |d| d.path.as_str());
    let title = format!("native is installed on {to}");
    let items = [item("Reboot", "take the USB stick out once the screen goes dark"), item("Open a shell in the new system", ""), item("Quit", "the settings used are in /var/log/native-install.toml there")];
    loop {
        let pick = ui.pick(&title, &items, 0)?;
        if pick == Some(1) {
            ratatui::restore();
            let _ = Command::new("native-chroot").arg(ROOT).status();
            ui.term = ratatui::init();
            continue;
        }
        if pick.is_none() {
            continue;
        }
        let unmounted = exec::unmount(plan, &mut Real, &mut log);
        if pick == Some(0) {
            ratatui::restore();
            let s = Command::new("reboot").status();
            if !s.is_ok_and(|s| s.success()) {
                bail!("the install is done, but reboot failed: restart the machine yourself");
            }
        } else if !unmounted {
            ui.message("Quit", &format!("Some of {ROOT} is still in use; restarting unmounts it."))?;
        }
        return Ok(true);
    }
}

fn saved<B: Backend, K: Keys>(ui: &mut Ui<B, K>, c: &Config) -> Result<()>
where
    B::Error: std::error::Error + Send + Sync + 'static,
{
    let some = |s: &str| s.is_empty().then(|| "A file name.".to_string());
    let Some(path) = ui.line("Save config", "Write the choices (no passwords) to:", "install.toml", &some)? else { return Ok(()) };
    let text = match c.save(Path::new(&path)) {
        Ok(()) => format!("Written to {path}. Passwords aren't in it: --config asks for them."),
        Err(e) => format!("{e:#}"),
    };
    ui.message("Save config", &text)
}

pub fn run(save: Option<&Path>, dry_run: bool, log: &Path, m: Machine, profiles: Vec<Profile>, start: Config) -> Result<()> {
    let mut ui = Ui { term: ratatui::try_init().map_err(|e| anyhow!("no terminal for the menu: {e}; --config installs without one"))?, keys: Terminals };
    let r = session(&mut ui, save, dry_run, log, m, profiles, start);
    ratatui::restore();
    match r? {
        Some((plan, problems)) => crate::dry_run(&plan, &problems),
        None => Ok(()),
    }
}

/// A plan to print, for --dry-run.
fn session(ui: &mut Screen, save: Option<&Path>, dry_run: bool, log: &Path, m: Machine, profiles: Vec<Profile>, start: Config) -> Result<Option<(Plan, Vec<String>)>> {
    let repo = m.repo.as_ref().map(|r| r.dir.clone());
    let mut ch = Choices { c: start, secrets: Secrets::default(), m, profiles };
    loop {
        match choose(ui, &mut ch, save.is_some())? {
            Leave::Quit => return Ok(None),
            Leave::Save => saved(ui, &ch.c)?,
            Leave::Install => {
                if let Some(path) = save {
                    ch.c.save(path)?;
                    return Ok(None);
                }
                // The machine as it is now, not as it was when the menu opened.
                ch.m = Machine::read(repo.as_deref(), None)?;
                ch.m.look_up(&ch.c);
                let made = plan::make(&ch.c, &ch.m, &ch.profiles);
                let plan = match made {
                    Ok(p) => p,
                    Err(e) => {
                        ui.message("Can't install", &format!("{e:#}"))?;
                        continue;
                    }
                };
                let problems = plan::problems(&ch.c, &ch.m, &ch.profiles, &plan);
                if dry_run {
                    return Ok(Some((plan, problems)));
                }
                if let Err(e) = crate::refuse(&problems) {
                    ui.message("Can't install", &format!("{e:#}"))?;
                    continue;
                }
                if confirm(ui, &plan)? && install(ui, &ch, &plan, log)? {
                    return Ok(None);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::tests::sample;
    use ratatui::backend::TestBackend;
    use std::collections::VecDeque;

    struct Typed(VecDeque<KeyCode>);

    impl Keys for Typed {
        fn next(&mut self) -> Result<KeyEvent> {
            self.0.pop_front().map(|c| KeyEvent::new(c, KeyModifiers::NONE)).ok_or_else(|| anyhow!("no more keys"))
        }
        fn drain(&mut self) {}
    }

    /// "↓", "⏎" and "⎋" are those keys; the rest is typed as it is.
    fn ui(keys: &str) -> Ui<TestBackend, Typed> {
        let codes = keys.chars().map(|c| match c {
            '↓' => KeyCode::Down,
            '↑' => KeyCode::Up,
            '⏎' => KeyCode::Enter,
            '⎋' => KeyCode::Esc,
            c => KeyCode::Char(c),
        });
        Ui { term: Terminal::new(TestBackend::new(110, 30)).unwrap(), keys: Typed(codes.collect()) }
    }

    fn choices() -> Choices {
        let m = plan::tests::machine(&sample(), &[]);
        Choices { c: Config::default(), secrets: Secrets::default(), m, profiles: plan::tests::profiles() }
    }

    fn screen(u: &Ui<TestBackend, Typed>) -> String {
        let b = u.term.backend().buffer();
        (0..b.area.height).map(|y| (0..b.area.width).map(|x| b[(x, y)].symbol()).collect::<String>() + "\n").collect()
    }

    #[test]
    fn install_waits_for_the_disk_user_and_passwords() {
        let mut ch = choices();
        // Up from the first line is Quit; Install is two before it.
        let mut u = ui("↑↑↑⏎");
        assert!(choose(&mut u, &mut ch, false).is_err(), "Enter on a greyed Install does nothing");
        assert!(screen(&u).contains("To install: pick a disk."));
        change(&mut ui("vda⏎⏎"), &mut ch, Row::Disk).unwrap();
        assert_eq!((ch.c.disk.device.as_str(), ch.c.disk.layout), ("/dev/vda", Layout::Wipe));
        assert_eq!(ch.unset().as_deref(), Some("set a user"));
        change(&mut ui("you⏎secret⏎secret⏎"), &mut ch, Row::User).unwrap();
        assert_eq!(ch.unset().as_deref(), Some("set root's password"));
        change(&mut ui("↓⏎"), &mut ch, Row::RootPassword).unwrap();
        assert!(ch.unset().is_none() && ch.c.system.lock_root);
        assert!(matches!(choose(&mut ui("↑↑↑⏎"), &mut ch, false).unwrap(), Leave::Install));
        assert!(!ch.c.to_toml().contains("secret"));
    }

    #[test]
    fn a_disk_in_use_cannot_be_picked() {
        let mut ch = choices();
        let mut u = ui("nvme⏎⎋");
        change(&mut u, &mut ch, Row::Disk).unwrap();
        assert!(ch.c.disk.device.is_empty());
        assert!(screen(&u).contains("is mounted at /boot"));
    }

    #[test]
    fn passwords_have_to_match_and_are_not_shown() {
        let mut u = ui("one⏎two⏎⎋");
        assert!(u.password("x").unwrap().is_none());
        assert!(!screen(&u).contains("two") && screen(&u).contains("***"));
        assert_eq!(ui("one⏎one⏎").password("x").unwrap().unwrap().expose(), "one");
    }

    #[test]
    fn going_ahead_takes_the_disks_name() {
        let mut c = sample();
        c.disk.device = "/dev/vdb".into();
        let p = plan::make(&c, &plan::tests::machine(&c, &[]), &plan::tests::profiles()).unwrap();
        let mut u = ui("yes⏎⎋");
        assert!(!confirm(&mut u, &p).unwrap());
        let s = screen(&u);
        assert!(s.contains("This will ERASE /dev/vdb") && s.contains("Windows") && s.contains("Type vdb exactly"), "{s}");
        assert!(!confirm(&mut ui("⏎⎋"), &p).unwrap(), "Enter alone is not enough");
        assert!(confirm(&mut ui("vdb⏎"), &p).unwrap());
    }

    #[test]
    fn services_are_kept_as_changes_to_the_profile() {
        let mut ch = choices();
        // The list filters as you type: iwd off, then the last line adds one.
        change(&mut ui("iwd ⏎"), &mut ch, Row::Services).unwrap();
        assert_eq!(ch.c.install.services_remove, ["iwd"]);
        change(&mut ui("another ⏎sshd⏎"), &mut ch, Row::Services).unwrap();
        assert_eq!((ch.c.install.services_add.clone(), ch.c.install.services_remove.clone()), (vec!["sshd".to_string()], vec!["iwd".to_string()]));
    }

    #[test]
    fn a_line_of_output_is_cleaned() {
        assert_eq!(clean("  \x1b[1;32m(  3/312)\x1b[0m installing\tbash\r"), "(  3/312) installingbash");
    }
}
