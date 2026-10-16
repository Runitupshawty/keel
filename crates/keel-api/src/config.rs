//! What a host (daemon or in-process CLI) reads from Keel's settings: the library name,
//! whether keel-net is on and the SFTP hosts and cloud accounts, from
//! `<config dir>/profiles/<profile>/config.toml` (`[library] name`, `remote_poll_secs`,
//! `[devices] enabled`,
//! `[devices] inbox`, `auto_accept`, `relay`, `sync`, `sync_secs` and `search`, `[[remotes]]`,
//! `[[clouds]]`); `[web] allow_downloads` and `allow_plaintext`; `[search] etp` (with `etp_tls`,
//! `etp_pin`, `etp_remote`); the daemon's
//! socket name and WebSocket token.

use std::path::PathBuf;

pub const DEFAULT_PROFILE: &str = "default";
pub const DEFAULT_LIBRARY: &str = "main";
/// Seconds `[library] remote_poll_secs` is kept within (a value outside is clamped).
pub const REMOTE_POLL_SECS: std::ops::RangeInclusive<u64> = 30..=3600;
/// Seconds `[devices] sync_secs` is kept within (a value outside is clamped).
pub const SYNC_SECS: std::ops::RangeInclusive<u64> = 10..=3600;
/// `[devices] sync_secs` by default: how often library sync pulls from each device.
pub const DEFAULT_SYNC_SECS: u64 = 60;
/// Days between scheduled integrity checks (keel-app's default).
pub const DEFAULT_INTEGRITY_DAYS: u32 = 7;

/// What [`valid_profile`] accepts (keel-app's profile rule).
pub const PROFILE_RULE: &str = "use letters, digits, '.', '_' or '-' (not first; at most 64)";

/// Profile names become folder names: ASCII letters, digits, `.`, `_`, `-`; not `.`/`..`,
/// no trailing dot and no Windows device name (`con`, `nul`, `com1`, …). The same rule as
/// keel-app's `profiles::valid_name`.
pub fn valid_profile(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("").to_ascii_lowercase();
    let device = matches!(stem.as_str(), "con" | "prn" | "aux" | "nul")
        || (stem.len() == 4
            && (stem.starts_with("com") || stem.starts_with("lpt"))
            && stem.as_bytes()[3].is_ascii_digit());
    !name.is_empty()
        && name.len() <= 64
        && !name.ends_with('.')
        && !name.starts_with('-')
        && !device
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// `KEEL_CONFIG_DIR`, else `%APPDATA%\Keel`, `~/Library/Application Support/Keel`,
/// `~/.config/keel` (as keel-app).
pub fn config_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("KEEL_CONFIG_DIR").filter(|d| !d.is_empty()) {
        return Some(dir.into());
    }
    let base = directories::BaseDirs::new()?;
    let app = if cfg!(target_os = "linux") {
        "keel"
    } else {
        "Keel"
    };
    Some(base.config_dir().join(app))
}

/// What the host needs from one profile's settings.
#[derive(Clone, Debug, PartialEq)]
pub struct HostConfig {
    pub profile: String,
    pub config_dir: PathBuf,
    /// Libraries live under `<data_dir>/library/<name>/`.
    pub data_dir: PathBuf,
    pub library: String,
    /// `[library] integrity_days` (0: off) and `integrity_pct`: the scheduled integrity
    /// check (keel-app's Settings → Library).
    pub integrity_days: u32,
    pub integrity_pct: f64,
    /// `[library] remote_poll_secs`: how often watched remote and cloud sources are asked
    /// what changed (keel-app's Settings → Library; default 120, within
    /// `REMOTE_POLL_SECS`).
    pub remote_poll_secs: u64,
    pub net: bool,
    /// `[devices] inbox`: where Spacedrops land on this machine (None: `<data dir>/inbox`).
    pub inbox: Option<PathBuf>,
    /// `[devices] auto_accept`: device ids whose Spacedrops are accepted without asking.
    pub auto_accept: Vec<String>,
    /// `[devices] relay`: public relays when no direct path works (default on).
    pub relay: bool,
    /// `[devices] sync`: device ids library sync (tags, favorites) is on with (none by
    /// default).
    pub sync: Vec<String>,
    /// `[devices] sync_secs`: seconds between library sync pulls from each device
    /// (default 60, within `SYNC_SECS`).
    pub sync_secs: u64,
    /// `[devices] search`: device ids this one answers searches from (none by default).
    pub search: Vec<String>,
    /// `[[remotes]]`: SFTP hosts (secrets stay in the OS keychain).
    pub remotes: Vec<keel_vfs::RemoteHost>,
    /// `[[clouds]]`: cloud accounts (non-secret fields only).
    pub clouds: Vec<keel_vfs::CloudAccount>,
    /// `[web] allow_downloads`: keel-daemon --web's Everything-compatible search may send
    /// the files it finds (default off).
    pub allow_downloads: bool,
    /// `[web] allow_plaintext`: the user accepts that `keel-daemon --web` on a non-loopback
    /// address serves plain http (no TLS), where the token and the searches cross the
    /// network readable. Without it such a bind is refused (default off).
    pub allow_plaintext: bool,
    /// `[search] etp` (`[user@]host[:port]`), `etp_tls`, `etp_pin` and `etp_remote`: the ETP
    /// server (Everything's, or keel-daemon --etp) `keel search --etp` searches when given
    /// no server.
    pub search_etp: Option<EtpSearch>,
}

/// An ETP server to search (`[search] etp` and its companions).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EtpSearch {
    /// `[user@]host[:port]` (a password here works, but the keychain of `remote` or
    /// `KEEL_ETP_PASSWORD` keeps it out of the file).
    pub server: String,
    /// Explicit TLS (`AUTH TLS`), never falling back to plain FTP.
    pub tls: bool,
    /// The SHA-256 fingerprint of a certificate trusted although the OS does not.
    pub pin: Option<String>,
    /// The id or label of the `[[remotes]]` FTP host the results open through (its user,
    /// password and TLS setting apply too).
    pub remote: Option<String>,
}

/// The entries of the array `key` that parse as `T` (a broken one is skipped).
fn entries<T: serde::de::DeserializeOwned>(table: &toml::Table, key: &str) -> Vec<T> {
    let items = table.get(key).and_then(toml::Value::as_array);
    items
        .into_iter()
        .flatten()
        .filter_map(|v| match v.clone().try_into() {
            Ok(t) => Some(t),
            Err(e) => {
                tracing::warn!("config.toml [[{key}]]: {e}");
                None
            }
        })
        .collect()
}

impl HostConfig {
    /// From the environment (`KEEL_CONFIG_DIR`, `KEEL_DATA_DIR`) and the profile's
    /// config.toml; a missing or unreadable file means the defaults. An invalid profile
    /// name (`valid_profile`) is refused.
    pub fn load(profile: &str) -> anyhow::Result<Self> {
        anyhow::ensure!(
            valid_profile(profile),
            "profile \"{profile}\": {PROFILE_RULE}"
        );
        let config_dir = config_dir().ok_or_else(|| anyhow::anyhow!("no configuration folder"))?;
        let data_dir = keel_core::data_dir().ok_or_else(|| anyhow::anyhow!("no data folder"))?;
        Ok(Self::read(profile, config_dir, data_dir))
    }

    pub fn read(profile: &str, config_dir: PathBuf, data_dir: PathBuf) -> Self {
        let path = config_dir
            .join("profiles")
            .join(profile)
            .join("config.toml");
        let table: toml::Table = std::fs::read_to_string(path)
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or_default();
        let get = |section: &str, key: &str| table.get(section).and_then(|s| s.get(key)).cloned();
        let library = get("library", "name")
            .and_then(|v| v.as_str().map(str::to_owned))
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| default_library(&data_dir));
        // One switch with the app: `[devices] enabled`, counted once it is the user's
        // (`explicit`, which the Settings switch writes; a value saved while Devices
        // defaulted on is not). `[net] enabled` (0.8 previews) is read when it is not.
        let explicit = get("devices", "explicit").and_then(|v| v.as_bool()) == Some(true);
        let net = get("devices", "enabled")
            .and_then(|v| v.as_bool())
            .filter(|_| explicit)
            .or_else(|| get("net", "enabled").and_then(|v| v.as_bool()))
            .unwrap_or(false);
        Self {
            profile: profile.to_owned(),
            config_dir,
            data_dir,
            library,
            integrity_days: get("library", "integrity_days")
                .and_then(|v| v.as_integer())
                .and_then(|d| u32::try_from(d).ok())
                .unwrap_or(DEFAULT_INTEGRITY_DAYS),
            integrity_pct: get("library", "integrity_pct")
                .and_then(|v| v.as_float().or_else(|| v.as_integer().map(|i| i as f64)))
                .filter(|p| *p > 0.0 && *p <= 100.0)
                .unwrap_or(keel_core::DEFAULT_SAMPLE_PCT),
            remote_poll_secs: get("library", "remote_poll_secs")
                .and_then(|v| v.as_integer())
                .and_then(|s| u64::try_from(s).ok())
                .filter(|s| *s > 0)
                .map(|s| s.clamp(*REMOTE_POLL_SECS.start(), *REMOTE_POLL_SECS.end()))
                .unwrap_or(keel_core::POLL_INTERVAL.as_secs()),
            net,
            inbox: get("devices", "inbox")
                .and_then(|v| v.as_str().map(str::trim).map(str::to_owned))
                .filter(|s| !s.is_empty())
                .map(PathBuf::from),
            auto_accept: get("devices", "auto_accept")
                .and_then(|v| v.as_array().cloned())
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect(),
            relay: get("devices", "relay")
                .and_then(|v| v.as_bool())
                .unwrap_or(true),
            sync: get("devices", "sync")
                .and_then(|v| v.as_array().cloned())
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect(),
            sync_secs: get("devices", "sync_secs")
                .and_then(|v| v.as_integer())
                .and_then(|s| u64::try_from(s).ok())
                .map(|s| s.clamp(*SYNC_SECS.start(), *SYNC_SECS.end()))
                .unwrap_or(DEFAULT_SYNC_SECS),
            search: get("devices", "search")
                .and_then(|v| v.as_array().cloned())
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect(),
            remotes: entries(&table, "remotes"),
            clouds: entries(&table, "clouds"),
            allow_downloads: get("web", "allow_downloads")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            allow_plaintext: get("web", "allow_plaintext")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            search_etp: get("search", "etp")
                .and_then(|v| v.as_str().map(str::trim).map(str::to_owned))
                .filter(|s| !s.is_empty())
                .map(|server| {
                    let text = |k: &str| {
                        get("search", k)
                            .and_then(|v| v.as_str().map(str::trim).map(str::to_owned))
                            .filter(|s| !s.is_empty())
                    };
                    EtpSearch {
                        server,
                        tls: get("search", "etp_tls")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false),
                        pin: text("etp_pin"),
                        remote: text("etp_remote"),
                    }
                }),
        }
    }

    /// The daemon's socket name: per user, profile and data folder, salted from the
    /// config folder (`socket::salted_name`).
    pub fn socket_name(&self) -> String {
        crate::socket::salted_name(
            "keel-daemon",
            &format!("{}\0{}", self.profile, self.data_dir.display()),
            &self.config_dir,
        )
    }

    /// The Spacedrop inbox: `[devices] inbox`, else `<data dir>/inbox`.
    pub fn inbox_dir(&self) -> PathBuf {
        self.inbox
            .clone()
            .unwrap_or_else(|| self.data_dir.join("inbox"))
    }

    /// The WebSocket bearer token file.
    pub fn token_path(&self) -> PathBuf {
        self.config_dir.join("daemon.token")
    }
}

/// The library of a profile without `[library] name`: `main`; while there is no `main`
/// but exactly one library from before (a profile that used an earlier default name),
/// that one, with a log line.
pub fn default_library(data_dir: &std::path::Path) -> String {
    let root = data_dir.join("library");
    if root.join(DEFAULT_LIBRARY).is_dir() {
        return DEFAULT_LIBRARY.to_owned();
    }
    let mut found = (std::fs::read_dir(&root).into_iter().flatten().flatten())
        .filter(|e| e.path().join("library.db").is_file())
        .filter_map(|e| e.file_name().into_string().ok());
    match (found.next(), found.next()) {
        (Some(only), None) => {
            tracing::info!(
                "library: no library {DEFAULT_LIBRARY} yet; opening the existing library {only}"
            );
            only
        }
        _ => DEFAULT_LIBRARY.to_owned(),
    }
}

/// Writes a new daemon token (32 random bytes, hex) to `path`, owner-only, replacing any
/// old one: `keel daemon rotate-token`, and keel-daemon when it finds none (or one others
/// may read). A running daemon reads the file for each connection and closes sessions
/// signed in with the old token.
pub fn new_token(path: &std::path::Path) -> std::io::Result<String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| std::io::Error::other(e.to_string()))?;
    let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    crate::private::write(path, token.as_bytes())?;
    Ok(token)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_names_are_checked() {
        for bad in [
            "../x", "a/b", "a\\b", "..", ".", "", "x.", "con", "COM1.txt", "a b", "-x",
        ] {
            assert!(!valid_profile(bad), "{bad:?}");
            assert!(HostConfig::load(bad).is_err(), "{bad:?}");
        }
        for good in ["default", "work", "my.profile-2_x", "console"] {
            assert!(valid_profile(good), "{good:?}");
        }
        assert!(!valid_profile(&"x".repeat(65)));
    }

    #[test]
    fn the_default_library_is_main_or_the_one_there_was() {
        let dir = tempfile::tempdir().unwrap();
        let lib = |name: &str| {
            let d = dir.path().join("library").join(name);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("library.db"), b"").unwrap();
        };
        assert_eq!(default_library(dir.path()), "main");
        // A library under an earlier default name, and no main: that one is opened.
        lib("earlier");
        assert_eq!(default_library(dir.path()), "earlier");
        let cfg = HostConfig::read("work", dir.path().into(), dir.path().into());
        assert_eq!(cfg.library, "earlier");
        // Which of several is unclear: main (it is created).
        lib("other");
        assert_eq!(default_library(dir.path()), "main");
        lib("main");
        assert_eq!(default_library(dir.path()), "main");
    }

    #[test]
    fn reads_library_and_net() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = HostConfig::read("work", dir.path().into(), dir.path().join("data"));
        assert_eq!((cfg.library.as_str(), cfg.net), (DEFAULT_LIBRARY, false));
        assert_eq!((cfg.integrity_days, cfg.integrity_pct), (7, 1.0));
        assert_eq!(cfg.remote_poll_secs, 120);
        let p = dir.path().join("profiles/work");
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(
            p.join("config.toml"),
            "theme = \"dark\"\n[library]\nname = \"lab\"\nintegrity_days = 0\nintegrity_pct = 2.5\nremote_poll_secs = 30\n[net]\nenabled = true\n",
        )
        .unwrap();
        let cfg = HostConfig::read("work", dir.path().into(), dir.path().join("data"));
        assert_eq!((cfg.library.as_str(), cfg.net), ("lab", true));
        assert_eq!((cfg.integrity_days, cfg.integrity_pct), (0, 2.5));
        assert_eq!(cfg.remote_poll_secs, 30);
        // A hand-edited value outside 30 s to an hour is clamped.
        for (secs, kept) in [(1, 30), (86_400, 3600)] {
            std::fs::write(
                p.join("config.toml"),
                format!("[library]\nremote_poll_secs = {secs}\n"),
            )
            .unwrap();
            let cfg = HostConfig::read("work", dir.path().into(), dir.path().join("data"));
            assert_eq!(cfg.remote_poll_secs, kept);
        }
        // `[devices] enabled` (the app's switch) wins once it is explicit.
        std::fs::write(
            p.join("config.toml"),
            "[devices]\nenabled = false\nexplicit = true\n[net]\nenabled = true\n",
        )
        .unwrap();
        let off = HostConfig::read("work", dir.path().into(), dir.path().join("data"));
        assert!(!off.net);
        std::fs::write(
            p.join("config.toml"),
            "[devices]\nenabled = true\nexplicit = true\n",
        )
        .unwrap();
        assert!(HostConfig::read("work", dir.path().into(), dir.path().join("data")).net);
        // Saved while Devices defaulted on (not explicit): off.
        std::fs::write(p.join("config.toml"), "[devices]\nenabled = true\n").unwrap();
        assert!(!HostConfig::read("work", dir.path().into(), dir.path().join("data")).net);
        std::fs::write(
            p.join("config.toml"),
            "[devices]\ninbox = \" \"\nauto_accept = [\"abc\", 3]\nrelay = false\n",
        )
        .unwrap();
        let drops = HostConfig::read("work", dir.path().into(), dir.path().join("data"));
        assert_eq!(drops.inbox_dir(), dir.path().join("data").join("inbox"));
        assert_eq!(drops.auto_accept, vec!["abc".to_owned()]);
        assert!(!drops.relay && cfg.relay, "relays on unless turned off");
        assert!(
            drops.sync.is_empty() && cfg.sync.is_empty(),
            "sync off by default"
        );
        assert!(cfg.search.is_empty(), "search off by default");
        assert_eq!(cfg.sync_secs, DEFAULT_SYNC_SECS);
        std::fs::write(
            p.join("config.toml"),
            "[devices]
sync = [\"abc\", 3]
sync_secs = 1
search = [\"def\", false]
",
        )
        .unwrap();
        let sync = HostConfig::read("work", dir.path().into(), dir.path().join("data"));
        assert_eq!(sync.sync, vec!["abc".to_owned()]);
        assert_eq!(sync.sync_secs, 10, "clamped");
        assert_eq!(sync.search, vec!["def".to_owned()]);
        let other = HostConfig::read("work", dir.path().into(), dir.path().join("other"));
        assert_ne!(cfg.socket_name(), other.socket_name());
        assert!(cfg.socket_name().starts_with("keel-daemon-"));
    }

    #[test]
    fn downloads_are_off_unless_turned_on() {
        let dir = tempfile::tempdir().unwrap();
        let read = || HostConfig::read("work", dir.path().into(), dir.path().join("data"));
        assert!(!read().allow_downloads);
        let p = dir.path().join("profiles/work");
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(p.join("config.toml"), "[web]\nallow_downloads = \"yes\"\n").unwrap();
        assert!(!read().allow_downloads, "only true turns them on");
        std::fs::write(p.join("config.toml"), "[web]\nallow_downloads = true\n").unwrap();
        assert!(read().allow_downloads);
    }

    #[test]
    fn a_plain_http_bind_needs_the_acknowledgement() {
        let dir = tempfile::tempdir().unwrap();
        let read = || HostConfig::read("work", dir.path().into(), dir.path().join("data"));
        assert!(!read().allow_plaintext);
        let p = dir.path().join("profiles/work");
        std::fs::create_dir_all(&p).unwrap();
        let config = p.join("config.toml");
        std::fs::write(&config, "[web]\nallow_plaintext = \"yes\"\n").unwrap();
        assert!(!read().allow_plaintext, "only true acknowledges it");
        std::fs::write(&config, "[web]\nallow_plaintext = true\n").unwrap();
        assert!(read().allow_plaintext);
        assert!(!read().allow_downloads, "a separate switch");
    }

    #[test]
    fn an_etp_server_to_search() {
        let dir = tempfile::tempdir().unwrap();
        let read = || HostConfig::read("work", dir.path().into(), dir.path().join("data"));
        assert_eq!(read().search_etp, None);
        let p = dir.path().join("profiles/work");
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(p.join("config.toml"), "[search]\netp = \"  \"\n").unwrap();
        assert_eq!(read().search_etp, None, "empty is none");
        std::fs::write(
            p.join("config.toml"),
            "[search]\netp = \"me@files.example:2121\"\netp_tls = true\netp_pin = \"AB:CD\"\netp_remote = \"nas\"\n",
        )
        .unwrap();
        assert_eq!(
            read().search_etp,
            Some(EtpSearch {
                server: "me@files.example:2121".into(),
                tls: true,
                pin: Some("AB:CD".into()),
                remote: Some("nas".into()),
            })
        );
    }
}
