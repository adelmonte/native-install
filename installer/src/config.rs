//! install.toml: every choice on the main screen. Keys left out keep the
//! defaults shown there.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Layout {
    Wipe,
    FreeSpace,
    Manual,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Filesystem {
    Ext4,
    Btrfs,
    Xfs,
}

impl Filesystem {
    pub fn name(self) -> &'static str {
        match self {
            Filesystem::Ext4 => "ext4",
            Filesystem::Btrfs => "btrfs",
            Filesystem::Xfs => "xfs",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Swap {
    Zram,
    File,
    None,
}

/// What starts the boot images: the firmware itself, or a boot loader.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Loader {
    None,
    Limine,
    Grub,
    Refind,
    SystemdBoot,
}

impl Loader {
    pub const ALL: [Loader; 5] = [Loader::None, Loader::Limine, Loader::Grub, Loader::Refind, Loader::SystemdBoot];

    /// As the config and native-boot.toml have it, and its package.
    pub fn name(self) -> &'static str {
        match self {
            Loader::None => "none",
            Loader::Limine => "limine",
            Loader::Grub => "grub",
            Loader::Refind => "refind",
            Loader::SystemdBoot => "systemd-boot",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Init {
    InitSv,
    Systemd,
    Dinit,
    Openrc,
    Runit,
    S6,
}

impl Init {
    pub const ALL: [Init; 6] = [Init::InitSv, Init::Systemd, Init::Dinit, Init::Openrc, Init::Runit, Init::S6];

    pub fn name(self) -> &'static str {
        match self {
            Init::InitSv => "init-sv",
            Init::Systemd => "systemd",
            Init::Dinit => "dinit",
            Init::Openrc => "openrc",
            Init::Runit => "runit",
            Init::S6 => "s6",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Server {
    Later,
    Local,
    Client,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Disk {
    pub device: String,
    pub layout: Layout,
    pub filesystem: Filesystem,
    pub encrypt: bool,
    /// A file holding the LUKS passphrase, for an unattended install.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub passphrase_file: Option<PathBuf>,
    pub swap: Swap,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub swap_size: Option<String>,
}

impl Default for Disk {
    fn default() -> Self {
        Disk {
            device: String::new(),
            layout: Layout::Wipe,
            filesystem: Filesystem::Ext4,
            encrypt: false,
            passphrase_file: None,
            swap: Swap::Zram,
            swap_size: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct System {
    pub locale: String,
    pub keymap: String,
    pub timezone: String,
    pub hostname: String,
    pub kernel: Vec<String>,
    pub init: Init,
    pub boot_loader: Loader,
    /// No root password: only sudo gets root.
    pub lock_root: bool,
    /// Root's password hash (openssl passwd -6), for an unattended install.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root_password_hash: Option<String>,
}

impl Default for System {
    fn default() -> Self {
        System {
            locale: "en_US.UTF-8".into(),
            keymap: "us".into(),
            timezone: "America/New_York".into(),
            hostname: "native".into(),
            kernel: vec!["linux".into()],
            init: Init::InitSv,
            boot_loader: Loader::None,
            lock_root: false,
            root_password_hash: None,
        }
    }
}

fn user_groups() -> Vec<String> {
    ["wheel", "audio", "video", "input"].map(String::from).to_vec()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct User {
    pub name: String,
    #[serde(default = "user_groups")]
    pub groups: Vec<String>,
    /// The password's hash (openssl passwd -6), for an unattended install.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_hash: Option<String>,
}

impl User {
    pub fn new(name: String) -> User {
        User { name, groups: user_groups(), password_hash: None }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Install {
    /// A file name in the profile directory, or "other" for Base alone.
    pub profile: String,
    pub packages: Vec<String>,
    pub services_add: Vec<String>,
    pub services_remove: Vec<String>,
}

impl Default for Install {
    fn default() -> Self {
        Install { profile: "base".into(), packages: vec![], services_add: vec![], services_remove: vec![] }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Build {
    pub server: Server,
    /// local: rebuild everything during the install, not after the first boot.
    pub now: bool,
    /// local: the git address of the official tree of build files, which buildbot follows and takes packages from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tree: Option<String>,
    /// The list of build files native's search and install read (`tree_index` in
    /// /etc/native.toml), on every machine. Unset: the official tree's; empty: none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index: Option<String>,
    /// local, with a tree: packages and bundles (@name) from it for buildbot to build.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub add: Vec<String>,
    /// client: the build server's SSH address, and this machine's repo there.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssh: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
}

impl Default for Build {
    fn default() -> Self {
        Build { server: Server::Later, now: false, tree: None, index: None, add: vec![], ssh: None, repo: None }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub disk: Disk,
    pub system: System,
    pub users: Vec<User>,
    pub install: Install,
    pub build: Build,
}

/// Letters and digits, plus `extra`; not empty, and never read as an option.
fn plain(s: &str, extra: &str) -> bool {
    !s.is_empty() && !s.starts_with('-') && s.chars().all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
}

pub fn valid_package(s: &str) -> bool {
    plain(s, "@._+-") && !s.starts_with('.')
}

/// buildbot takes build files over https only, or from a local directory.
pub fn valid_tree(s: &str) -> bool {
    !s.chars().any(|c| c.is_control() || c.is_whitespace()) && (s.starts_with('/') || s.strip_prefix("https://").is_some_and(|r| !r.is_empty()))
}

pub fn valid_user(s: &str) -> bool {
    s.len() <= 32 && s != "root" && s.starts_with(|c: char| c.is_ascii_lowercase() || c == '_') && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "_-".contains(c))
}

pub fn valid_hostname(s: &str) -> bool {
    s.len() <= 64 && s.split('.').all(|l| !l.is_empty() && l.len() <= 63 && !l.starts_with('-') && !l.ends_with('-') && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
}

/// "8G", "512M" or "1T" in bytes.
pub fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim();
    let digits = s.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let unit = match s[digits.len()..].to_ascii_uppercase().as_str() {
        "M" | "MIB" => 1 << 20,
        "G" | "GIB" => 1 << 30,
        "T" | "TIB" => 1u64 << 40,
        _ => return None,
    };
    digits.parse::<u64>().ok().filter(|n| *n > 0)?.checked_mul(unit)
}

fn check_hash(whose: &str, hash: &str) -> Result<()> {
    if !hash.starts_with('$') || !plain(&hash[1..], "$./=,-") {
        bail!("{whose}: password_hash isn't a password hash; make one with: openssl passwd -6");
    }
    Ok(())
}

impl Config {
    pub fn load(path: &Path) -> Result<Config> {
        let c = Config::read(path)?;
        c.check().with_context(|| path.display().to_string())?;
        Ok(c)
    }

    /// Unchecked: what the menu starts with needn't name a disk yet.
    pub fn read(path: &Path) -> Result<Config> {
        let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        // The parser's message quotes the line it stopped at, which may hold a password hash.
        toml::from_str(&text).map_err(|e| {
            let line = e.span().map_or(0, |s| text[..s.start.min(text.len())].matches('\n').count() + 1);
            anyhow::anyhow!("{} line {line}: {}", path.display(), e.message())
        })
    }

    /// The choices without the password hashes and the passphrase file.
    pub fn without_secrets(&self) -> Config {
        let mut c = self.clone();
        c.disk.passphrase_file = None;
        c.system.root_password_hash = None;
        for u in &mut c.users {
            u.password_hash = None;
        }
        c
    }

    pub fn to_toml(&self) -> String {
        format!("# native-install's settings: native-install --config <this file>\n\n{}", toml::to_string(&self.without_secrets()).unwrap_or_default())
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        std::fs::write(path, self.to_toml()).with_context(|| format!("writing {}", path.display()))
    }

    /// Swap file size in bytes.
    pub fn swap_bytes(&self) -> u64 {
        if self.disk.swap != Swap::File {
            return 0;
        }
        self.disk.swap_size.as_deref().and_then(parse_size).unwrap_or(0)
    }

    /// Values that make no sense, or that a command or file could misread.
    pub fn check(&self) -> Result<()> {
        let d = &self.disk;
        if d.layout != Layout::Manual && !(d.device.starts_with("/dev/") && !d.device.contains("..") && plain(&d.device[5..], "/._:+@=-")) {
            bail!("[disk] device should be a disk, like /dev/nvme0n1");
        }
        if d.layout == Layout::Manual && d.encrypt {
            bail!("[disk] encrypt has no use with layout = \"manual\": open the encrypted partition yourself before mounting it");
        }
        if d.swap == Swap::File && d.swap_size.as_deref().and_then(parse_size).is_none() {
            bail!("[disk] swap = \"file\" needs a swap_size, like \"8G\"");
        }
        let s = &self.system;
        if !plain(&s.locale, "_.@-") {
            bail!("[system] locale {:?} isn't a locale name", s.locale);
        }
        if !plain(&s.keymap, "_.+-") {
            bail!("[system] keymap {:?} isn't a keymap name", s.keymap);
        }
        if !plain(&s.timezone, "/_+-") || s.timezone.starts_with('/') {
            bail!("[system] timezone {:?} isn't a time zone, like Europe/Berlin", s.timezone);
        }
        if !valid_hostname(&s.hostname) {
            bail!("[system] hostname {:?} can only have letters, digits and -", s.hostname);
        }
        if !s.kernel.iter().any(|k| k == "linux") || s.kernel.iter().any(|k| k != "linux" && k != "linux-native") {
            bail!("[system] kernel is [\"linux\"] or [\"linux\", \"linux-native\"]");
        }
        if let Some(h) = &s.root_password_hash {
            check_hash("root", h)?;
            if s.lock_root {
                bail!("[system] lock_root and root_password_hash exclude each other");
            }
        }
        if self.users.is_empty() {
            bail!("no user: add a [[users]] section with a name");
        }
        for (i, u) in self.users.iter().enumerate() {
            if !valid_user(&u.name) {
                bail!("[[users]] name {:?}: lowercase letters, digits, - and _ only, starting with a letter", u.name);
            }
            if self.users[..i].iter().any(|o| o.name == u.name) {
                bail!("[[users]] {} is there twice", u.name);
            }
            if let Some(g) = u.groups.iter().find(|g| !plain(g, "_-")) {
                bail!("[[users]] {}: {g:?} isn't a group name", u.name);
            }
            if let Some(h) = &u.password_hash {
                check_hash(&u.name, h)?;
            }
        }
        if s.lock_root && !self.users.iter().any(|u| u.groups.iter().any(|g| g == "wheel")) {
            bail!("lock_root needs a user in the wheel group, or nobody could get root");
        }
        let i = &self.install;
        if !plain(&i.profile, "_-") {
            bail!("[install] profile {:?} isn't a profile name", i.profile);
        }
        for n in i.packages.iter().chain(&i.services_add).chain(&i.services_remove) {
            if !valid_package(n) {
                bail!("[install] {n:?} isn't a package or service name");
            }
        }
        if self.build.server == Server::Client {
            match &self.build.ssh {
                Some(a) if plain(a, "@._:-") => {}
                _ => bail!("[build] server = \"client\" needs ssh, the build server's SSH address"),
            }
            match &self.build.repo {
                Some(r) if ["http://", "https://", "file:///"].iter().any(|p| r.starts_with(p)) && !r.contains(|c: char| c.is_whitespace() || c.is_control()) && self.repo_name().is_some() => {}
                _ => bail!("[build] server = \"client\" needs repo, this machine's repo URL"),
            }
        }
        if let Some(t) = &self.build.tree && !valid_tree(t) {
            bail!("[build] tree {t:?} isn't https://... or the whole path of a directory");
        }
        if let Some(i) = &self.build.index
            && !i.is_empty()
            && !(["https://", "http://", "file:///"].iter().any(|p| i.starts_with(p)) && !i.contains(|c: char| c.is_whitespace() || c.is_control()))
        {
            bail!("[build] index {i:?} isn't the address of an index.toml (https://..., or file:///...), or empty for none");
        }
        if let Some(n) = self.build.add.iter().find(|n| !valid_package(n)) {
            bail!("[build] add: {n:?} isn't a package's or a bundle's name");
        }
        if !self.build.add.is_empty() && (self.build.tree.is_none() || self.build.server != Server::Local) {
            bail!("[build] add needs server = \"local\" and tree, the tree's git address");
        }
        Ok(())
    }

    /// The client's repo name: the last part of its URL.
    pub fn repo_name(&self) -> Option<&str> {
        self.build.repo.as_deref()?.trim_end_matches('/').rsplit('/').next().filter(|n| valid_package(n))
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn sample() -> Config {
        toml::from_str("[disk]\ndevice = \"/dev/vda\"\n[[users]]\nname = \"you\"\n").unwrap()
    }

    #[test]
    fn the_wikis_example_reads() {
        let c: Config = toml::from_str(include_str!("../tests/wiki.toml")).unwrap();
        c.check().unwrap();
        assert_eq!(c.disk.filesystem, Filesystem::Btrfs);
        assert_eq!(c.repo_name(), Some("buildbot-mylaptop"));
    }

    #[test]
    fn defaults_are_the_main_screens() {
        let c = sample();
        c.check().unwrap();
        assert!(c.disk.layout == Layout::Wipe && c.disk.swap == Swap::Zram && !c.disk.encrypt);
        assert_eq!(c.users[0].groups, ["wheel", "audio", "video", "input"]);
        assert!(toml::from_str::<Config>("[disk]\ndevcie = \"/dev/vda\"\n").is_err());
    }

    #[test]
    fn part_of_a_config_is_enough_for_the_menus_start() {
        let f = std::env::temp_dir().join(format!("native-install-start-{}.toml", std::process::id()));
        std::fs::write(&f, "[install]\nprofile = \"native-desktop\"\npackages = [\"firefox\"]\n").unwrap();
        let c = Config::read(&f);
        std::fs::remove_file(&f).unwrap();
        let c = c.unwrap();
        assert_eq!((c.install.profile.as_str(), c.install.packages), ("native-desktop", vec!["firefox".to_string()]));
        assert_eq!(c.system.init, Config::default().system.init);
    }

    #[test]
    fn values_that_could_be_misread_are_refused() {
        let bad: [(&str, fn(&mut Config)); 13] = [
            ("option as device", |c| c.disk.device = "--force".into()),
            ("no device", |c| c.disk.device = "".into()),
            ("dots in device", |c| c.disk.device = "/dev/../etc/passwd".into()),
            ("user line injection", |c| c.users[0].name = "a:b\nroot".into()),
            ("root as a user", |c| c.users[0].name = "root".into()),
            ("option as package", |c| c.install.packages = vec!["--root".into()]),
            ("shell in service", |c| c.install.services_add = vec!["a;b".into()]),
            ("newline in hostname", |c| c.system.hostname = "a\nb".into()),
            ("zone outside", |c| c.system.timezone = "../../etc/shadow".into()),
            ("plain password as hash", |c| c.users[0].password_hash = Some("hunter2".into())),
            ("hash with a line break", |c| c.users[0].password_hash = Some("$6$a$b\nroot:x".into())),
            ("swap file with no size", |c| c.disk.swap = Swap::File),
            ("locked root and no wheel", |c| {
                c.system.lock_root = true;
                c.users[0].groups.clear()
            }),
        ];
        for (what, f) in bad {
            let mut c = sample();
            f(&mut c);
            assert!(c.check().is_err(), "{what}");
        }
    }

    #[test]
    fn saved_settings_hold_no_secrets() {
        let mut c = sample();
        c.users[0].password_hash = Some("$6$salt$USERHASH".into());
        c.system.root_password_hash = Some("$6$salt$ROOTHASH".into());
        c.disk.passphrase_file = Some("/root/luks".into());
        let t = c.to_toml();
        assert!(!t.contains("HASH") && !t.contains("/root/luks") && !t.contains("password_hash"));
        toml::from_str::<Config>(&t).unwrap().check().unwrap();
    }

    #[test]
    fn a_config_error_does_not_quote_the_file() {
        let p = std::env::temp_dir().join(format!("native-install-{}.toml", std::process::id()));
        std::fs::write(&p, "[disk]\ndevice = \"/dev/vda\"\n[[users]]\nname = \"you\"\npassword_hsah = \"$6$SECRET\"\n").unwrap();
        let e = format!("{:?}", Config::load(&p).unwrap_err());
        std::fs::remove_file(&p).unwrap();
        assert!(e.contains("line 5") && !e.contains("SECRET"), "{e}");
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size("8G"), Some(8 << 30));
        assert_eq!(parse_size("512M"), Some(512 << 20));
        assert!(parse_size("8").is_none() && parse_size("G").is_none() && parse_size("0G").is_none() && parse_size("-1G").is_none());
    }
}
