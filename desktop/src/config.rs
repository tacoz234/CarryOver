use crate::protocol::{GROUP_KEY_LEN, GroupKey};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

pub const DEFAULT_PORT: u16 = 47820;
const DEVICE_ID_FILE: &str = "device-id";

pub fn is_valid_device_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

fn read_device_id(dir: &Path) -> Option<String> {
    let text = fs::read_to_string(dir.join(DEVICE_ID_FILE)).ok()?;
    let id = text.trim();
    is_valid_device_id(id).then(|| id.to_owned())
}

#[derive(Serialize, Deserialize)]
pub struct Config {
    pub device: String,
    /// LAN or VPN (such as Tailscale) addresses supplied by the invite, for
    /// when mDNS is blocked or doesn't reach, as across a VPN.
    #[serde(default)]
    pub pairing_addresses: Vec<String>,
    group_key: String,
    /// Install updates as soon as they're found.
    #[serde(default = "yes")]
    pub auto_update: bool,
}

fn yes() -> bool {
    true
}

impl Config {
    pub fn new(key: &GroupKey) -> Self {
        Self {
            device: hex::encode(rand::random::<[u8; 8]>()),
            pairing_addresses: Vec::new(),
            group_key: hex::encode(key),
            auto_update: true,
        }
    }

    /// A link that joins a device to this group. Scanned as a QR code by the
    /// iPhone's camera, or pasted into `carryover join`.
    pub fn invite_link(&self) -> String {
        self.invite_link_for_port(DEFAULT_PORT)
    }

    pub fn invite_link_for_port(&self, port: u16) -> String {
        let port = if port == 0 { DEFAULT_PORT } else { port };
        let own = if_addrs::get_if_addrs()
            .unwrap_or_default()
            .into_iter()
            .map(|interface| std::net::SocketAddr::new(interface.ip(), port).to_string());
        self.invite_link_from(own)
    }

    /// This computer's own addresses come first: the addresses it was
    /// invited with belong to another device and go stale when DHCP moves
    /// it, so they must never crowd this computer's out of the 16 allowed.
    fn invite_link_from(&self, own: impl IntoIterator<Item = String>) -> String {
        let mut addresses: Vec<String> = Vec::new();
        for address in own
            .into_iter()
            .chain(self.pairing_addresses.iter().cloned())
        {
            if local_endpoint(&address) && !addresses.contains(&address) {
                addresses.push(address);
            }
        }
        let peers: String = addresses
            .iter()
            .take(16)
            .map(|address| format!("&peer={address}"))
            .collect();
        format!("carryover://join?code={}{}", self.group_key, peers)
    }

    pub fn from_invite(text: &str) -> Result<Self> {
        let mut config = Self::new(&parse_invite(text)?);
        // Pasted invites end in a newline, which would otherwise stick to the
        // last peer and make it unparseable.
        let peers = text
            .trim()
            .split('?')
            .nth(1)
            .unwrap_or_default()
            .split('&')
            .filter_map(|pair| pair.strip_prefix("peer="))
            .filter(|address| local_endpoint(address));
        for peer in peers {
            if config.pairing_addresses.len() == 16 {
                break;
            }
            if !config.pairing_addresses.iter().any(|known| known == peer) {
                config.pairing_addresses.push(peer.to_owned());
            }
        }
        Ok(config)
    }

    /// Reuses this machine's saved device ID if one already exists in `dir`,
    /// preferring a valid `config.json` over the `device-id` sidecar so
    /// restoring a config backup wins over a stale sidecar while leaving and
    /// rejoining still reuses `device-id`.
    pub fn with_saved_device(mut self, dir: &Path) -> Self {
        let saved = Self::load(dir)
            .ok()
            .map(|config| config.device)
            .filter(|id| is_valid_device_id(id))
            .or_else(|| read_device_id(dir));
        if let Some(device) = saved {
            self.device = device;
        }
        self
    }

    /// Saves this machine's device ID separately from `config.json`, so
    /// leaving a group doesn't lose it before the next join.
    pub fn keep_device_id(&self, dir: &Path) -> Result<()> {
        if !is_valid_device_id(&self.device) {
            return Ok(());
        }
        fs::create_dir_all(dir)?;
        write_private_durable(&dir.join(DEVICE_ID_FILE), self.device.as_bytes())
    }

    /// Saves changes to an existing config.
    pub fn update(&self, dir: &Path) -> Result<()> {
        write_private_durable(&dir.join("config.json"), &serde_json::to_vec_pretty(self)?)
    }

    pub fn key(&self) -> Result<GroupKey> {
        parse_code(&self.group_key)
    }

    pub fn pairing_code(&self) -> &str {
        &self.group_key
    }

    pub fn load(dir: &Path) -> Result<Self> {
        let path = dir.join("config.json");
        let text = fs::read_to_string(&path)
            .with_context(|| format!("no group set up in {}, run init or join", dir.display()))?;
        serde_json::from_str(&text).context("config.json is malformed")
    }

    pub fn save(&self, dir: &Path, force: bool) -> Result<()> {
        let path = dir.join("config.json");
        if path.exists() && !force {
            bail!(
                "{} already holds a group, pass --force to replace it",
                path.display()
            );
        }
        let switching_groups = path.exists()
            && Self::load(dir)
                .ok()
                .is_none_or(|existing| existing.group_key != self.group_key);
        fs::create_dir_all(dir)?;
        // Persist the device-id sidecar before committing config.json so a
        // write failure doesn't report failure after already changing groups.
        self.keep_device_id(dir)?;
        write_private_durable(&path, &serde_json::to_vec_pretty(self)?)?;
        if switching_groups {
            // Nothing from the old group—known devices, tombstones, or clips—
            // should carry over into a new group.
            for file in ["devices.json", "forgotten.json"] {
                let _ = fs::remove_file(dir.join(file));
            }
            let _ = fs::remove_dir_all(dir.join("history"));
        }
        Ok(())
    }
}

fn local_endpoint(text: &str) -> bool {
    match text.parse::<std::net::SocketAddr>() {
        Ok(std::net::SocketAddr::V4(address)) => address.port() > 0 && local_ipv4(*address.ip()),
        _ => false,
    }
}

/// Private and link-local addresses, plus the 100.64.0.0/10 shared range
/// that Tailscale and other mesh VPNs assign. A computer on another network
/// can often reach the group only through its VPN address, and mDNS doesn't
/// cross the VPN, so dropping these left such a computer with nothing to dial.
fn local_ipv4(ip: std::net::Ipv4Addr) -> bool {
    let [first, second, ..] = ip.octets();
    ip.is_private() || ip.is_link_local() || (first == 100 && second & 0xc0 == 64)
}

/// Accepts an invite link or a bare pairing code, and returns the key.
/// Other parts of a link, like the relay older versions added, are ignored.
pub fn parse_invite(text: &str) -> Result<GroupKey> {
    // PowerShell starts text piped to a program with a byte order mark.
    let text = text.trim().trim_start_matches('\u{feff}');
    // copyblip:// is from before the app was renamed.
    let Some(query) = ["carryover://join?", "copyblip://join?"]
        .iter()
        .find_map(|prefix| text.strip_prefix(prefix))
    else {
        return parse_code(text);
    };
    let code = query
        .split('&')
        .find_map(|pair| pair.strip_prefix("code="))
        .context("invite link has no code")?;
    parse_code(code)
}

pub fn parse_code(code: &str) -> Result<GroupKey> {
    let cleaned: String = code
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect();
    let bytes = hex::decode(cleaned).context("pairing code isn't valid")?;
    ensure!(
        bytes.len() == GROUP_KEY_LEN,
        "pairing code is the wrong length"
    );
    let mut key = [0u8; GROUP_KEY_LEN];
    key.copy_from_slice(&bytes);
    Ok(key)
}

#[cfg(unix)]
pub(crate) fn write_private(path: &Path, contents: &[u8]) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    // The mode only applies to new files. Files written by older versions
    // may be readable by others.
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    file.write_all(contents)?;
    Ok(())
}

/// %APPDATA% is only readable by the user by default.
#[cfg(not(unix))]
pub(crate) fn write_private(path: &Path, contents: &[u8]) -> Result<()> {
    Ok(fs::write(path, contents)?)
}

/// Writes `contents` privately via a sibling temp file and replaces `path`,
/// so an interrupted write never truncates an existing config or device book.
pub(crate) fn write_private_atomic(path: &Path, contents: &[u8]) -> Result<()> {
    replace_private(path, contents, false)
}

/// Like `write_private_atomic`, but on disk before it replaces the old file,
/// so not even a power cut loses it. For the config, which holds the group's
/// only key: a damaged one can't be told from having no group.
fn write_private_durable(path: &Path, contents: &[u8]) -> Result<()> {
    replace_private(path, contents, true)
}

fn replace_private(path: &Path, contents: &[u8], sync: bool) -> Result<()> {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("target path has no file name")?;
    let tmp = path.with_file_name(format!(
        ".{file_name}.{}.{}.tmp",
        std::process::id(),
        hex::encode(rand::random::<[u8; 4]>())
    ));
    let written = write_private(&tmp, contents).and_then(|()| {
        if sync {
            fs::OpenOptions::new().write(true).open(&tmp)?.sync_all()?;
        }
        Ok(())
    });
    if let Err(error) = written {
        let _ = fs::remove_file(&tmp);
        return Err(error);
    }
    match fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        #[cfg(windows)]
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let _ = fs::remove_file(path);
            fs::rename(&tmp, path).map_err(|rename_err| {
                let _ = fs::remove_file(&tmp);
                rename_err.into()
            })
        }
        Err(error) => {
            let _ = fs::remove_file(&tmp);
            Err(error.into())
        }
    }
}

pub fn default_dir() -> Result<PathBuf> {
    #[cfg(windows)]
    let base = std::env::var_os("APPDATA").map(PathBuf::from);
    #[cfg(target_os = "macos")]
    let base = std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join("Library/Application Support"));
    #[cfg(target_os = "linux")]
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|path| Path::new(path).is_absolute())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")));
    Ok(base
        .context("can't find the user's app data folder")?
        .join("CopyBlip"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invite_links_round_trip() {
        let link = Config::new(&[7; 32]).invite_link();
        assert_eq!(parse_invite(&format!(" {link}\n")).unwrap(), [7; 32]);
        assert_eq!(parse_invite(&hex::encode([7u8; 32])).unwrap(), [7; 32]);
        assert_eq!(
            parse_invite(&format!("\u{feff}{link}\r\n")).unwrap(),
            [7; 32]
        );
        // Links from versions that had a relay still work.
        assert_eq!(
            parse_invite(&format!("{link}&relay=https://relay.example.dev")).unwrap(),
            [7; 32]
        );
        // Links from before the rename still work.
        assert_eq!(
            parse_invite(&format!("copyblip://join?code={}", hex::encode([7u8; 32]))).unwrap(),
            [7; 32]
        );
        assert!(parse_invite("copyblip://join?relay=https://x.dev").is_err());
        assert!(parse_invite("copyblip://join?code=abc").is_err());
    }

    #[test]
    fn joining_keeps_only_lan_addresses() {
        let code = hex::encode([7; 32]);
        let config = Config::from_invite(&format!("carryover://join?code={code}&peer=192.168.50.117:47820&peer=10.0.0.8:47820&peer=example.com:80&peer=8.8.8.8:47820&peer=192.168.1.2:0")).unwrap();
        assert_eq!(config.key().unwrap(), [7; 32]);
        assert_eq!(
            config.pairing_addresses,
            ["192.168.50.117:47820", "10.0.0.8:47820"]
        );
        let saved = serde_json::to_vec(&config).unwrap();
        let restored: Config = serde_json::from_slice(&saved).unwrap();
        assert_eq!(restored.pairing_addresses, config.pairing_addresses);
        assert!(
            Config::from_invite(&code)
                .unwrap()
                .pairing_addresses
                .is_empty()
        );
    }

    #[test]
    fn invites_carry_vpn_addresses_but_not_public_ones() {
        let code = hex::encode([7; 32]);
        let config = Config::from_invite(&format!("carryover://join?code={code}&peer=100.64.0.2:47820&peer=100.127.255.1:47820&peer=100.63.0.1:47820&peer=100.128.0.1:47820")).unwrap();
        assert_eq!(
            config.pairing_addresses,
            ["100.64.0.2:47820", "100.127.255.1:47820"]
        );
    }

    #[test]
    fn shared_address_space_boundaries_are_exact() {
        for accepted in [
            "100.64.0.0:1",
            "100.127.255.255:65535",
            "10.0.0.1:47820",
            "172.31.255.254:47820",
            "169.254.0.1:47820",
        ] {
            assert!(local_endpoint(accepted), "should accept {accepted}");
        }
        for rejected in [
            "100.63.255.255:47820",
            "100.128.0.0:47820",
            "99.64.0.1:47820",
            "100.64.0.1:0",
            "[::ffff:100.64.0.1]:47820",
            "[fd7a:115c:a1e0::1]:47820",
            "127.0.0.1:47820",
            "8.8.8.8:47820",
        ] {
            assert!(!local_endpoint(rejected), "should reject {rejected}");
        }
    }

    #[test]
    fn repeated_invite_peers_take_one_slot() {
        let code = hex::encode([7; 32]);
        let repeats: String = (0..20).map(|_| "&peer=100.64.0.2:47820").collect();
        let config = Config::from_invite(&format!(
            "carryover://join?code={code}{repeats}&peer=192.168.50.35:47820"
        ))
        .unwrap();
        assert_eq!(
            config.pairing_addresses,
            ["100.64.0.2:47820", "192.168.50.35:47820"]
        );
    }

    #[test]
    fn pasted_invites_keep_their_last_peer() {
        let code = hex::encode([7; 32]);
        for ending in ["\n", "\r\n", " \t\n"] {
            let config = Config::from_invite(&format!(
                "carryover://join?code={code}&peer=100.64.0.2:47820{ending}"
            ))
            .unwrap();
            assert_eq!(config.pairing_addresses, ["100.64.0.2:47820"]);
        }
    }

    #[test]
    fn invites_list_own_addresses_before_inherited_ones() {
        let mut config = Config::new(&[7; 32]);
        config.pairing_addresses = (0..16).map(|i| format!("192.168.9.{i}:47820")).collect();
        let link = config.invite_link_from([
            "192.168.50.35:47820".to_owned(),
            "100.64.0.2:47820".to_owned(),
            "127.0.0.1:47820".to_owned(),
            "192.168.9.0:47820".to_owned(),
        ]);
        let joined = Config::from_invite(&link).unwrap();
        assert_eq!(joined.pairing_addresses.len(), 16);
        assert_eq!(
            joined.pairing_addresses[..3],
            [
                "192.168.50.35:47820",
                "100.64.0.2:47820",
                "192.168.9.0:47820"
            ]
        );
    }

    #[test]
    fn older_configs_still_load() {
        let old = r#"{"device":"ab","group_key":"00"}"#;
        let config: Config = serde_json::from_str(old).unwrap();
        assert!(config.auto_update);
        // Ones that saved addresses or a relay load too. They're dropped.
        let old = r#"{"device":"ab","group_key":"00","peers":["mac:1"],"relay":"wss://x.dev"}"#;
        assert!(serde_json::from_str::<Config>(old).is_ok());
    }

    #[test]
    fn a_failed_save_keeps_the_group_and_leaves_nothing_behind() {
        let dir = std::env::temp_dir().join(format!(
            "copyblip-config-atomic-{}",
            hex::encode(rand::random::<[u8; 8]>())
        ));
        let mut config = Config::new(&[1; 32]);
        config.save(&dir, false).unwrap();
        config.auto_update = false;
        config.update(&dir).unwrap();
        assert!(!Config::load(&dir).unwrap().auto_update);
        // A folder in the way makes the final rename fail.
        let blocked = dir.join("blocked");
        fs::create_dir_all(blocked.join("child")).unwrap();
        assert!(write_private_durable(&blocked, b"new").is_err());
        let mut names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["blocked", "config.json", "device-id"]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn saved_device_id_survives_leave_and_rejoin() {
        let dir = std::env::temp_dir().join(format!(
            "copyblip-device-id-{}",
            hex::encode(rand::random::<[u8; 8]>())
        ));
        let first = Config::new(&[1; 32]);
        first.save(&dir, false).unwrap();

        // Simulate Leave Group removing config.json while keeping device-id.
        fs::remove_file(dir.join("config.json")).unwrap();
        let rejoined = Config::from_invite(&hex::encode([1; 32]))
            .unwrap()
            .with_saved_device(&dir);
        assert_eq!(rejoined.device, first.device);

        // Existing installs predating device-id still preserve their ID on --force.
        rejoined.save(&dir, true).unwrap();
        fs::remove_file(dir.join(DEVICE_ID_FILE)).unwrap();
        let forced = Config::from_invite(&hex::encode([2; 32]))
            .unwrap()
            .with_saved_device(&dir);
        assert_eq!(forced.device, first.device);

        // Live config.json takes precedence over a stale device-id sidecar.
        fs::write(dir.join(DEVICE_ID_FILE), "stale-sidecar-id").unwrap();
        let from_config = Config::from_invite(&hex::encode([2; 32]))
            .unwrap()
            .with_saved_device(&dir);
        assert_eq!(from_config.device, first.device);

        // Switching groups with --force clears old devices, tombstones, and history.
        fs::write(dir.join("devices.json"), "{}").unwrap();
        fs::write(dir.join("forgotten.json"), "{}").unwrap();
        fs::create_dir_all(dir.join("history")).unwrap();
        fs::write(dir.join("history/clip"), "old").unwrap();
        from_config.save(&dir, true).unwrap();
        assert!(!dir.join("devices.json").exists());
        assert!(!dir.join("forgotten.json").exists());
        assert!(!dir.join("history").exists());
        assert_eq!(read_device_id(&dir).as_deref(), Some(first.device.as_str()));

        // Malformed device-id files are ignored.
        fs::remove_file(dir.join("config.json")).unwrap();
        fs::write(dir.join(DEVICE_ID_FILE), "../bad id\n").unwrap();
        let fresh = Config::new(&[3; 32]).with_saved_device(&dir);
        assert_ne!(fresh.device, "../bad id");
        assert!(is_valid_device_id(&fresh.device));

        fs::remove_dir_all(dir).unwrap();
    }
}
