use crate::utils::schema::{RoamTuning, WantedSettings};
use anyhow::{Context, Result, anyhow};
use fs2::FileExt;
use nix::fcntl::{OFlag, open, openat, renameat};
use nix::sys::stat::{Mode, fstat, mkdirat};
use nix::unistd::{Gid, Uid, UnlinkatFlags, User, fchown, unlinkat};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;
use tokio::process::Command;
use tokio::task;
use tracing::{debug, error, info, warn};

fn open_ssh_dir(home: &Path, uid: u32, gid: u32) -> Result<OwnedFd> {
    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let home_fd = open(home, flags, Mode::empty())
        .with_context(|| format!("opening home directory {}", home.display()))?;

    match mkdirat(&home_fd, ".ssh", Mode::from_bits_truncate(0o700)) {
        Ok(()) => {}
        Err(nix::errno::Errno::EEXIST) => {}
        Err(err) => return Err(err).context("creating .ssh directory"),
    }

    let ssh_fd = match openat(&home_fd, ".ssh", flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(nix::errno::Errno::ELOOP | nix::errno::Errno::ENOTDIR) => {
            anyhow::bail!(
                "refusing {}: not a directory or a symlink",
                home.join(".ssh").display()
            );
        }
        Err(err) => {
            return Err(err).with_context(|| format!("opening {}", home.join(".ssh").display()));
        }
    };
    let metadata = fstat(&ssh_fd).context("checking .ssh directory ownership")?;
    if metadata.st_uid != uid && metadata.st_uid != 0 {
        anyhow::bail!(
            "refusing {}: owned by uid {}, expected uid {} or 0",
            home.join(".ssh").display(),
            metadata.st_uid,
            uid
        );
    }

    let ssh_file = File::from(ssh_fd);
    ssh_file
        .set_permissions(std::fs::Permissions::from_mode(0o700))
        .context("setting .ssh directory permissions")?;
    fchown(
        &ssh_file,
        Some(Uid::from_raw(uid)),
        Some(Gid::from_raw(gid)),
    )
    .context("setting .ssh directory ownership")?;

    Ok(ssh_file.into())
}

fn resolve_ssh_dir(login: &str) -> Result<(OwnedFd, u32, u32)> {
    let entry = User::from_name(login)
        .with_context(|| format!("looking up user {login}"))?
        .ok_or_else(|| anyhow!("user {login} not found"))?;

    let uid = entry.uid.as_raw();
    let gid = entry.gid.as_raw();
    let canonical_home = entry
        .dir
        .canonicalize()
        .with_context(|| format!("canonicalizing home directory {}", entry.dir.display()))?;
    if !canonical_home.starts_with("/home") {
        anyhow::bail!("refusing to touch {:?}", canonical_home);
    }

    let ssh_fd = open_ssh_dir(&canonical_home, uid, gid)?;
    Ok((ssh_fd, uid, gid))
}

pub async fn ensure_ssh_dir(login: &str) -> Result<()> {
    let login = login.to_owned();

    let (ssh_fd, _, _) = task::spawn_blocking(move || resolve_ssh_dir(&login)).await??;
    drop(ssh_fd);
    Ok(())
}

fn open_authorized_keys_lock(dir: &OwnedFd) -> Result<File> {
    let fd = openat(
        dir,
        "authorized_keys.lock",
        OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::from_bits_truncate(0o600),
    )
    .context("opening authorized_keys lock")?;
    let lock = File::from(fd);
    lock.lock_exclusive().context("locking authorized_keys")?;
    Ok(lock)
}

fn read_authorized_keys(dir: &OwnedFd) -> Result<Option<Vec<String>>> {
    let fd = match openat(
        dir,
        "authorized_keys",
        OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(nix::errno::Errno::ENOENT) => return Ok(None),
        Err(err) => return Err(err).context("opening authorized_keys"),
    };

    let file = File::from(fd);
    let metadata = file.metadata().context("checking authorized_keys file")?;
    if !metadata.file_type().is_file() {
        anyhow::bail!("authorized_keys is not a regular file");
    }

    BufReader::new(file)
        .lines()
        .collect::<std::io::Result<Vec<_>>>()
        .map(Some)
        .context("reading authorized_keys")
}

fn write_authorized_keys(dir: &OwnedFd, uid: u32, gid: u32, lines: &[String]) -> Result<()> {
    let temp_name = format!(".authorized_keys.{}.tmp", uuid::Uuid::new_v4());
    let fd = openat(
        dir,
        temp_name.as_str(),
        OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::from_bits_truncate(0o600),
    )
    .context("creating temporary authorized_keys file")?;
    let mut temp_file = File::from(fd);

    let result = (|| -> Result<()> {
        for line in lines {
            writeln!(temp_file, "{line}")?;
        }
        temp_file
            .set_permissions(std::fs::Permissions::from_mode(0o600))
            .context("setting authorized_keys permissions")?;
        fchown(
            &temp_file,
            Some(Uid::from_raw(uid)),
            Some(Gid::from_raw(gid)),
        )
        .context("setting authorized_keys ownership")?;
        temp_file.sync_all().context("syncing authorized_keys")?;
        renameat(dir, temp_name.as_str(), dir, "authorized_keys")
            .context("replacing authorized_keys")?;
        Ok(())
    })();

    if let Err(err) = result {
        if let Err(unlink_err) = unlinkat(dir, temp_name.as_str(), UnlinkatFlags::NoRemoveDir) {
            error!("failed to remove temporary authorized_keys file {temp_name}: {unlink_err}");
        }
        return Err(err);
    }

    Ok(())
}

fn add_key_in(dir: &OwnedFd, uid: u32, gid: u32, pubkey: &str, tag: &str) -> Result<()> {
    let _lock = open_authorized_keys_lock(dir)?;
    let mut lines = read_authorized_keys(dir)?.unwrap_or_default();
    if lines.iter().any(|line| line.starts_with(pubkey)) {
        return Ok(());
    }

    lines.push(format!("{pubkey} {tag}"));
    write_authorized_keys(dir, uid, gid, &lines)
}

fn remove_key_in(dir: &OwnedFd, uid: u32, gid: u32, tag: &str) -> Result<()> {
    let _lock = open_authorized_keys_lock(dir)?;
    let Some(existing_lines) = read_authorized_keys(dir)? else {
        return Ok(());
    };

    let mut found = false;
    let lines = existing_lines
        .into_iter()
        .filter(|line| {
            let remove = line
                .split_whitespace()
                .last()
                .is_some_and(|last_part| last_part == tag);
            found |= remove;
            !remove
        })
        .collect::<Vec<_>>();
    if found {
        write_authorized_keys(dir, uid, gid, &lines)?;
    }
    Ok(())
}

pub async fn add_key(user: &str, pubkey: &str, tag: String) -> Result<()> {
    if !pubkey.starts_with("ssh-rsa ") && !pubkey.starts_with("ssh-ed25519 ") {
        return Err(anyhow!("Invalid SSH public key format"));
    }

    let user = user.to_owned();
    let pubkey = pubkey.to_owned();
    task::spawn_blocking(move || {
        let (dir, uid, gid) = resolve_ssh_dir(&user)?;
        add_key_in(&dir, uid, gid, &pubkey, &tag)
    })
    .await?
}

pub async fn remove_key(user: &str, tag: &str) -> Result<()> {
    info!("Removing key for user {user} with tag {tag}");
    let user = user.to_owned();
    let tag = tag.to_owned();
    task::spawn_blocking(move || {
        let (dir, uid, gid) = resolve_ssh_dir(&user)?;
        remove_key_in(&dir, uid, gid, &tag)
    })
    .await?
}

/// sshd drop-in that disables every password-style SSH login, leaving only
/// key-based auth. Kept in the dedicated drop-in dir (not the main config) so
/// it survives openssh-server upgrades and is trivially attributable/removable.
const SSH_HARDEN_DROPIN: &str = "/etc/ssh/sshd_config.d/10-smith-harden.conf";
const SSH_HARDEN_BODY: &str = "# Managed by smithd - do not edit.\n\
# Disables shared-password SSH logins; key-based auth only.\n\
PasswordAuthentication no\n\
KbdInteractiveAuthentication no\n\
ChallengeResponseAuthentication no\n";
/// Marker prepended to directives we comment out in the fallback path, so the
/// edit is attributable and our own re-runs stay idempotent.
const SSH_HARDEN_MARKER: &str = "# disabled by smithd";

/// Disable password-based SSH authentication on this device (key-only).
///
/// Safe to call on every boot: it only reloads sshd when it actually changed
/// something, validates via `sshd -T` before reloading, and refuses to act if
/// public-key auth isn't available (which would otherwise lock everyone out).
pub async fn disable_ssh_password_auth() -> Result<()> {
    let mut changed = write_ssh_harden_dropin().await?;

    // The effective config (after all includes) is the only real source of
    // truth — drop-in precedence depends on file ordering we don't control.
    let mut effective = sshd_effective_config().await?;

    // Something earlier in the include order still permits passwords: neutralize
    // the conflicting directives so our drop-in becomes authoritative.
    if effective.get("passwordauthentication").map(String::as_str) == Some("yes") {
        warn!(
            "sshd still permits password auth after drop-in; neutralizing conflicting directives"
        );
        if neutralize_ssh_conflicts().await? {
            changed = true;
            effective = sshd_effective_config().await?;
        }
    }

    // Never trade a shared password for a total lockout: if key auth isn't on,
    // leave password auth as-is and shout about it instead.
    if effective.get("pubkeyauthentication").map(String::as_str) != Some("yes") {
        error!(
            "Refusing to disable SSH passwords: PubkeyAuthentication is not enabled; \
             doing so would lock out all access to this device"
        );
        return Ok(());
    }

    if effective.get("passwordauthentication").map(String::as_str) != Some("no") {
        error!("Could not disable SSH password authentication; effective config still permits it");
        return Ok(());
    }

    if changed {
        reload_sshd().await?;
        info!("Disabled SSH password authentication and reloaded sshd");
    } else {
        info!("SSH password authentication already disabled");
    }

    Ok(())
}

/// Write the hardening drop-in atomically. Returns whether the on-disk content
/// changed (so callers can skip an unnecessary sshd reload).
async fn write_ssh_harden_dropin() -> Result<bool> {
    let path = Path::new(SSH_HARDEN_DROPIN);

    if let Ok(existing) = tokio::fs::read_to_string(path).await
        && existing == SSH_HARDEN_BODY
    {
        return Ok(false);
    }

    if let Some(dir) = path.parent() {
        tokio::fs::create_dir_all(dir)
            .await
            .with_context(|| format!("creating {dir:?}"))?;
    }

    write_file_atomic(path, SSH_HARDEN_BODY, 0o644).await?;
    Ok(true)
}

/// Parse `sshd -T` into a map of effective directive -> value (both lowercased).
async fn sshd_effective_config() -> Result<HashMap<String, String>> {
    let output = Command::new("sshd")
        .arg("-T")
        .output()
        .await
        .context("running `sshd -T`")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow!("`sshd -T` failed: {}", stderr.trim()));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut config = HashMap::new();
    for line in stdout.lines() {
        if let Some((key, value)) = line.split_once(' ') {
            config.insert(key.to_ascii_lowercase(), value.trim().to_ascii_lowercase());
        }
    }
    Ok(config)
}

/// Fallback: comment out password-auth directives in the main config and any
/// other drop-ins so our drop-in wins regardless of include ordering. Returns
/// whether any file was modified.
async fn neutralize_ssh_conflicts() -> Result<bool> {
    const KEYWORDS: [&str; 3] = [
        "passwordauthentication",
        "kbdinteractiveauthentication",
        "challengeresponseauthentication",
    ];

    let mut files = vec![PathBuf::from("/etc/ssh/sshd_config")];
    if let Ok(mut entries) = tokio::fs::read_dir("/etc/ssh/sshd_config.d").await {
        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("conf")
                && path != Path::new(SSH_HARDEN_DROPIN)
            {
                files.push(path);
            }
        }
    }

    let mut changed = false;
    for file in files {
        changed |= comment_ssh_directives(&file, &KEYWORDS).await?;
    }
    Ok(changed)
}

/// Comment out any active line whose first token is one of `keywords`.
async fn comment_ssh_directives(path: &Path, keywords: &[&str]) -> Result<bool> {
    let content = match tokio::fs::read_to_string(path).await {
        Ok(content) => content,
        Err(_) => return Ok(false),
    };

    let mut changed = false;
    let mut out = String::with_capacity(content.len());
    for line in content.lines() {
        let trimmed = line.trim_start();
        let is_active_directive = !trimmed.starts_with('#')
            && trimmed
                .split_whitespace()
                .next()
                .is_some_and(|kw| keywords.contains(&kw.to_ascii_lowercase().as_str()));

        if is_active_directive {
            out.push_str(SSH_HARDEN_MARKER);
            out.push(' ');
            changed = true;
        }
        out.push_str(line);
        out.push('\n');
    }

    if changed {
        write_file_atomic(path, &out, 0o644).await?;
    }
    Ok(changed)
}

/// Reload sshd, tolerating the Debian (`ssh`) vs other (`sshd`) unit naming.
async fn reload_sshd() -> Result<()> {
    for service in ["ssh", "sshd"] {
        match Command::new("systemctl")
            .arg("reload")
            .arg(service)
            .output()
            .await
        {
            Ok(output) if output.status.success() => return Ok(()),
            Ok(output) => debug!(
                "`systemctl reload {service}` failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ),
            Err(err) => debug!("could not run `systemctl reload {service}`: {err}"),
        }
    }
    Err(anyhow!(
        "failed to reload sshd via systemctl (tried ssh and sshd)"
    ))
}

/// Atomically replace `path` with `contents` at the given mode, via a temp file
/// in the same directory (same pattern as the authorized_keys writers above).
pub(crate) async fn write_file_atomic(path: &Path, contents: &str, mode: u32) -> Result<()> {
    let path = path.to_owned();
    let contents = contents.to_owned();
    task::spawn_blocking(move || -> Result<()> {
        use std::io::Write;

        let dir = path
            .parent()
            .ok_or_else(|| anyhow!("path {path:?} has no parent directory"))?;
        let mut tmp = NamedTempFile::new_in(dir)?;
        tmp.write_all(contents.as_bytes())?;
        tmp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(mode))?;
        // Flush data + metadata to disk before the atomic rename, so a crash
        // can't leave a renamed-but-empty file at `path`.
        tmp.as_file().sync_all()?;
        tmp.persist(&path)?;
        Ok(())
    })
    .await?
}

const LAST_APPLIED_PATH: &str = "/etc/smith/last-applied-networks.json";

pub async fn load_last_applied_networks() -> Result<Vec<String>> {
    match tokio::fs::read_to_string(LAST_APPLIED_PATH).await {
        Ok(contents) => {
            serde_json::from_str(&contents).with_context(|| format!("parsing {LAST_APPLIED_PATH}"))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(e).with_context(|| format!("reading {LAST_APPLIED_PATH}")),
    }
}

pub async fn save_last_applied_networks(ssids: &[String]) -> Result<()> {
    tokio::fs::create_dir_all("/etc/smith")
        .await
        .context("creating /etc/smith")?;
    let json = serde_json::to_string(ssids).context("serializing last-applied networks")?;
    write_file_atomic(Path::new(LAST_APPLIED_PATH), &json, 0o600).await
}

const SETTINGS_PATH: &str = "/etc/smith/settings.json";
const SETTINGS_STATE_PATH: &str = "/etc/smith/settings-state.json";

/// The last `ApplySettings` received. Written only when one arrives; the
/// settings actor enforces it on every check and applies it at boot.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct StoredSettings {
    pub version: i32,
    pub settings: WantedSettings,
}

/// What must survive a restart about the stored version, so a restart can
/// neither apply a reverted version at boot nor loop driver reloads. Kept for
/// one version only: a new `ApplySettings`, or a Re-apply of the same version,
/// starts a fresh state.
#[derive(Serialize, Deserialize, Default, Debug, Clone, PartialEq)]
#[serde(default)]
pub struct SettingsState {
    pub version: i32,
    pub reverted: bool,
    /// Driver reloads and NM re-activations done for this version.
    pub disruptions: u32,
    /// Saved with the disruption, before it runs, and cleared once a home poll
    /// succeeds after it. Still set at boot means smithd stopped before the
    /// api was reached again, so the version is reverted.
    pub backup: Option<SettingsBackup>,
}

/// The files a disruption is about to replace (`None` for absent ones) and
/// the step that takes them into use, redone after restoring them.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct SettingsBackup {
    pub driver: Option<String>,
    pub nm: Option<String>,
    pub disruption: Disruption,
    /// Running before the apply, written back after the revert: a driver
    /// reload resets the roam values and an activation the bgscan. `None`
    /// when the device did not report them.
    #[serde(default)]
    pub roam_flags: Option<i16>,
    #[serde(default)]
    pub roam_tuning: Option<RoamTuning>,
    #[serde(default)]
    pub bgscan: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disruption {
    ReloadDriver,
    ReactivateWifi,
}

pub async fn load_wanted_settings() -> Option<StoredSettings> {
    load_json(Path::new(SETTINGS_PATH)).await
}

pub async fn save_wanted_settings(settings: &StoredSettings) -> Result<()> {
    save_json(Path::new(SETTINGS_PATH), settings).await
}

/// `None` when missing: nothing was spent on the stored version yet. An
/// unreadable or corrupt file is an error rather than a fresh state, since a
/// fresh state would allow another reload and forget a revert.
pub async fn load_settings_state() -> Result<Option<SettingsState>> {
    read_json(Path::new(SETTINGS_STATE_PATH)).await
}

pub async fn save_settings_state(state: &SettingsState) -> Result<()> {
    save_json(Path::new(SETTINGS_STATE_PATH), state).await
}

/// A corrupt file is logged and treated as missing: the next `ApplySettings`
/// replaces it, and smithd must keep running meanwhile.
async fn load_json<T: DeserializeOwned>(path: &Path) -> Option<T> {
    read_json(path)
        .await
        .inspect_err(|err| error!("Ignoring {}: {err:#}", path.display()))
        .ok()
        .flatten()
}

async fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match tokio::fs::read_to_string(path).await {
        Ok(text) => serde_json::from_str(&text)
            .map(Some)
            .with_context(|| format!("parsing {}", path.display())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("reading {}", path.display())),
    }
}

async fn save_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(dir) = path.parent() {
        tokio::fs::create_dir_all(dir)
            .await
            .with_context(|| format!("creating {dir:?}"))?;
    }
    let json =
        serde_json::to_string(value).with_context(|| format!("serializing {}", path.display()))?;
    write_file_atomic(path, &json, 0o600).await
}

#[cfg(test)]
mod ssh_dir_tests {
    use super::*;
    use nix::unistd::{getgid, getuid};
    use std::os::unix::fs::{MetadataExt, symlink};

    fn target_owner() -> (u32, u32) {
        let uid = getuid().as_raw();
        if uid == 0 {
            (65534, 65534)
        } else {
            (uid, getgid().as_raw())
        }
    }

    #[test]
    fn refuses_symlinked_ssh_dir_without_changing_target() {
        let home = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        std::fs::set_permissions(target.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let before = std::fs::metadata(target.path()).unwrap();
        symlink(target.path(), home.path().join(".ssh")).unwrap();

        let (uid, gid) = target_owner();
        assert!(open_ssh_dir(home.path(), uid, gid).is_err());

        let after = std::fs::metadata(target.path()).unwrap();
        assert_eq!(after.uid(), before.uid());
        assert_eq!(after.gid(), before.gid());
        assert_eq!(after.permissions().mode(), before.permissions().mode());
    }

    #[test]
    fn refuses_regular_file_as_ssh_dir() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join(".ssh"), "not a directory").unwrap();

        let (uid, gid) = target_owner();
        assert!(open_ssh_dir(home.path(), uid, gid).is_err());
    }

    #[test]
    fn creates_missing_ssh_dir_and_restricts_existing_permissions() {
        let home = tempfile::tempdir().unwrap();
        let (uid, gid) = target_owner();

        let dir = open_ssh_dir(home.path(), uid, gid).unwrap();
        drop(dir);
        assert!(home.path().join(".ssh").is_dir());
        assert_eq!(
            std::fs::metadata(home.path().join(".ssh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );

        let existing_home = tempfile::tempdir().unwrap();
        std::fs::create_dir(existing_home.path().join(".ssh")).unwrap();
        std::fs::set_permissions(
            existing_home.path().join(".ssh"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let dir = open_ssh_dir(existing_home.path(), uid, gid).unwrap();
        drop(dir);
        assert_eq!(
            std::fs::metadata(existing_home.path().join(".ssh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }

    #[test]
    fn add_and_remove_key_round_trip_without_leaving_temp_files() {
        let home = tempfile::tempdir().unwrap();
        let (uid, gid) = target_owner();
        let dir = open_ssh_dir(home.path(), uid, gid).unwrap();
        let key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAA";

        add_key_in(&dir, uid, gid, key, "tunnel").unwrap();
        let auth_keys = home.path().join(".ssh/authorized_keys");
        assert_eq!(
            std::fs::read_to_string(&auth_keys).unwrap(),
            format!("{key} tunnel\n")
        );
        assert_eq!(
            std::fs::metadata(&auth_keys).unwrap().permissions().mode() & 0o777,
            0o600
        );

        add_key_in(&dir, uid, gid, key, "tunnel").unwrap();
        assert_eq!(
            std::fs::read_to_string(&auth_keys).unwrap(),
            format!("{key} tunnel\n")
        );
        remove_key_in(&dir, uid, gid, "tunnel").unwrap();
        assert_eq!(std::fs::read_to_string(&auth_keys).unwrap(), "");
        assert!(
            std::fs::read_dir(home.path().join(".ssh"))
                .unwrap()
                .all(|entry| {
                    let name = entry.unwrap().file_name();
                    let name = name.to_string_lossy();
                    !name.starts_with(".authorized_keys.") || !name.ends_with(".tmp")
                })
        );
    }

    #[test]
    fn refuses_authorized_keys_symlink_without_changing_target() {
        let home = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_file = outside.path().join("known");
        std::fs::write(&outside_file, "outside contents\n").unwrap();
        std::fs::set_permissions(&outside_file, std::fs::Permissions::from_mode(0o644)).unwrap();
        let before = std::fs::metadata(&outside_file).unwrap();
        let (uid, gid) = target_owner();
        let dir = open_ssh_dir(home.path(), uid, gid).unwrap();
        symlink(&outside_file, home.path().join(".ssh/authorized_keys")).unwrap();

        assert!(
            add_key_in(
                &dir,
                uid,
                gid,
                "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAA",
                "tunnel"
            )
            .is_err()
        );

        let after = std::fs::metadata(&outside_file).unwrap();
        assert_eq!(
            std::fs::read_to_string(&outside_file).unwrap(),
            "outside contents\n"
        );
        assert_eq!(after.uid(), before.uid());
        assert_eq!(after.gid(), before.gid());
        assert_eq!(after.permissions().mode(), before.permissions().mode());
    }
}

const EXTERNAL_BLOB_VOLUME: &str = "/mnt/crypt_UDA";
const EXTERNAL_BLOB_VOLUME_MIN_BYTES: u64 = 30 * 1024 * 1024 * 1024;

/// Package blobs go on the UDA volume when it is mounted and large enough,
/// otherwise under `packages_dir` on rootfs.
pub fn resolve_blobs_dir(packages_dir: &Path) -> PathBuf {
    match external_blobs_dir(
        Path::new(EXTERNAL_BLOB_VOLUME),
        EXTERNAL_BLOB_VOLUME_MIN_BYTES,
    ) {
        Ok(dir) => {
            info!(?dir, "using external volume for package blobs");
            dir
        }
        Err(reason) => {
            info!(%reason, "using rootfs for package blobs");
            packages_dir.join("blobs")
        }
    }
}

fn external_blobs_dir(volume: &Path, min_bytes: u64) -> Result<PathBuf> {
    use std::os::unix::fs::MetadataExt;

    let metadata =
        std::fs::metadata(volume).with_context(|| format!("stat {}", volume.display()))?;
    let parent = volume
        .parent()
        .ok_or_else(|| anyhow!("{} has no parent", volume.display()))?;
    if metadata.dev() == std::fs::metadata(parent)?.dev() {
        anyhow::bail!("{} is not a mount point", volume.display());
    }

    let total = fs2::total_space(volume)?;
    if total < min_bytes {
        anyhow::bail!(
            "{} is {total} bytes, below the {min_bytes} byte minimum",
            volume.display()
        );
    }

    Ok(volume.join("smith").join("packages").join("blobs"))
}

#[cfg(test)]
mod blob_dir_tests {
    use super::*;

    #[test]
    fn plain_directory_is_not_used_as_blob_volume() -> Result<()> {
        let temp = tempfile::tempdir()?;
        match external_blobs_dir(temp.path(), 0) {
            Ok(dir) => anyhow::bail!("unexpectedly accepted {}", dir.display()),
            Err(err) => assert!(err.to_string().contains("not a mount point")),
        }
        Ok(())
    }

    #[test]
    fn missing_volume_is_rejected() {
        assert!(external_blobs_dir(Path::new("/nonexistent/smith-volume"), 0).is_err());
    }
}

#[cfg(test)]
mod settings_file_tests {
    use super::*;
    use crate::utils::schema::Managed;

    #[tokio::test]
    async fn settings_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("smith/settings.json");
        let stored = StoredSettings {
            version: 3,
            settings: WantedSettings {
                wireless_mode: Some(Managed::Set(95)),
                bgscan: Some(Managed::Unmanaged),
                ..Default::default()
            },
        };
        save_json(&path, &stored).await.unwrap();
        assert_eq!(load_json::<StoredSettings>(&path).await, Some(stored));

        let state = SettingsState {
            version: 3,
            reverted: false,
            disruptions: 1,
            backup: Some(SettingsBackup {
                driver: None,
                nm: Some("[device]\nwifi.scan-rand-mac-address=no\n".to_owned()),
                disruption: Disruption::ReactivateWifi,
                roam_flags: Some(3),
                roam_tuning: None,
                bgscan: Some("simple:30:-70:86400".to_owned()),
            }),
        };
        let path = tmp.path().join("settings-state.json");
        save_json(&path, &state).await.unwrap();
        assert_eq!(
            read_json::<SettingsState>(&path).await.unwrap(),
            Some(state)
        );
    }

    #[tokio::test]
    async fn a_missing_settings_file_reads_as_none() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("settings.json");
        assert_eq!(load_json::<StoredSettings>(&path).await, None);
    }

    #[tokio::test]
    async fn a_corrupt_state_file_is_an_error_not_a_fresh_state() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("settings-state.json");
        std::fs::write(&path, "{\"disruptions\": ").unwrap();
        assert!(read_json::<SettingsState>(&path).await.is_err());
    }

    #[tokio::test]
    async fn a_corrupt_settings_file_reads_as_none() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("settings.json");
        std::fs::write(&path, "{\"version\": ").unwrap();
        assert_eq!(load_json::<StoredSettings>(&path).await, None);
    }
}
