use super::{conn::Client, Endpoint, RemoteAuth};
use anyhow::{Context, Result};
use russh::{
    client::Handle,
    keys::{
        agent::{client::AgentClient, AgentIdentity},
        PrivateKey, PrivateKeyWithHashAlg,
    },
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

/// Keyring service shared with settings. Account is `<host id>:password` or `:passphrase`.
/// SFTP and FTP remotes share it.
pub const KEYRING_SERVICE: &str = "Keel SFTP";

/// `KEEL_NET_SECRET=memory` (tests, trials): remote passwords live in this process only,
/// like the device identity, and never reach the OS keychain.
fn in_memory() -> Option<&'static parking_lot::Mutex<std::collections::HashMap<String, String>>> {
    static MEMORY: std::sync::LazyLock<
        parking_lot::Mutex<std::collections::HashMap<String, String>>,
    > = std::sync::LazyLock::new(Default::default);
    (std::env::var("KEEL_NET_SECRET").as_deref() == Ok("memory")).then(|| &*MEMORY)
}

/// Stores a password (`kind` "password") or key passphrase ("passphrase") for a host in the
/// OS keychain. Blocks on the keychain: call off the UI thread.
pub fn store_secret(host_id: &str, kind: &str, secret: &str) -> Result<()> {
    if let Some(memory) = in_memory() {
        memory
            .lock()
            .insert(format!("{host_id}:{kind}"), secret.to_owned());
        return Ok(());
    }
    keyring::Entry::new(KEYRING_SERVICE, &format!("{host_id}:{kind}"))?
        .set_password(secret)
        .context("could not write to the OS keychain")
}

/// Removes a host's stored password and passphrase, if any. Blocks: worker threads only.
pub fn forget_secrets(host_id: &str) {
    for kind in ["password", "passphrase"] {
        if let Some(memory) = in_memory() {
            memory.lock().remove(&format!("{host_id}:{kind}"));
            continue;
        }
        if let Ok(entry) = keyring::Entry::new(KEYRING_SERVICE, &format!("{host_id}:{kind}")) {
            let _ = entry.delete_credential();
        }
    }
}

/// A stored secret (`kind` "password" or "passphrase"). Blocks on the keychain: workers only.
pub fn load_secret(host_id: &str, kind: &str) -> Result<String> {
    let account = format!("{host_id}:{kind}");
    if let Some(memory) = in_memory() {
        return memory.lock().get(&account).cloned().context(
            "required credential unavailable in the in-memory keychain (KEEL_NET_SECRET=memory)",
        );
    }
    keyring::Entry::new(KEYRING_SERVICE, &account)?
        .get_password()
        .map_err(|_| anyhow::anyhow!("required credential unavailable in OS keychain"))
}

/// Existing identities in `~/.ssh`, in the order they will be tried.
pub fn default_key_files() -> Vec<PathBuf> {
    let Some(ssh) = dirs::home_dir().map(|h| h.join(".ssh")) else {
        return Vec::new();
    };
    key_files_in(&ssh)
}

fn key_files_in(ssh: &Path) -> Vec<PathBuf> {
    [
        "id_ed25519",
        "id_ecdsa",
        "id_rsa",
        "id_mldsa44_ed25519",
        "id_mldsa87_p384",
    ]
    .into_iter()
    .map(|name| ssh.join(name))
    .filter(|p| p.is_file())
    .collect()
}

async fn secret(host_id: &str, kind: &'static str) -> Result<String> {
    let host_id = host_id.to_owned();
    tokio::task::spawn_blocking(move || load_secret(&host_id, kind))
        .await
        .context("keychain worker failed")?
}

/// Signs in to one hop. `host_id` names the remote's keychain entries.
pub(super) async fn authenticate(
    session: &mut Handle<Client>,
    host_id: &str,
    host: &Endpoint,
) -> Result<()> {
    let success = match &host.auth {
        RemoteAuth::PasswordInKeyring => session
            .authenticate_password(&host.user, secret(host_id, "password").await?)
            .await?
            .success(),
        RemoteAuth::KeyFile {
            path,
            passphrase_in_keyring,
        } => {
            // A password remote's jump host: the agent's keys first, then key files, like ssh.
            let agent = match host.agent_first {
                true => with_agent(session, host).await,
                false => Ok(false),
            };
            match agent {
                Ok(true) => true,
                agent => with_key_files(session, host_id, host, path, *passphrase_in_keyring)
                    .await
                    .map_err(|e| match agent {
                        Err(a) => anyhow::anyhow!("{e:#} (SSH agent: {a:#})"),
                        Ok(_) => e,
                    })?,
            }
        }
        RemoteAuth::Agent => with_agent(session, host).await?,
    };
    anyhow::ensure!(success, "SSH authentication rejected");
    Ok(())
}

fn load_key(path: &Path, passphrase: Option<&str>) -> Result<PrivateKey> {
    use russh::keys::{ssh_key, Error};

    let text = super::ssh_config::read_small(path)?.context("no such key file")?;
    russh::keys::decode_secret_key(&text, passphrase).map_err(|err| match err {
        Error::KeyIsEncrypted => anyhow::anyhow!("SSH private key requires a passphrase"),
        Error::SshKey(ssh_key::Error::Crypto) if passphrase.is_some() => {
            anyhow::anyhow!("incorrect passphrase or corrupt SSH private key")
        }
        _ => anyhow::anyhow!("invalid or unsupported SSH private key format"),
    })
}

/// Offers `path`, else (empty) the config's IdentityFile entries that exist, else the
/// default keys, in order like `ssh` does. Whether one was accepted.
async fn with_key_files(
    session: &mut Handle<Client>,
    host_id: &str,
    host: &Endpoint,
    path: &Path,
    passphrase_in_keyring: bool,
) -> Result<bool> {
    let passphrase = if passphrase_in_keyring {
        Some(secret(host_id, "passphrase").await?)
    } else {
        None
    };
    let configured: Vec<PathBuf> = host
        .identity_files
        .iter()
        .filter(|p| p.is_file())
        .cloned()
        .collect();
    let paths = if !path.as_os_str().is_empty() {
        vec![path.to_owned()]
    } else if !configured.is_empty() {
        configured
    } else {
        default_key_files()
    };
    anyhow::ensure!(
        !paths.is_empty(),
        "no SSH key found (IdentityFile or default keys in ~/.ssh)"
    );
    let hash = session.best_supported_rsa_hash().await?.flatten();
    let mut loaded = false;
    let mut first_error = None;
    for path in paths {
        let passphrase = passphrase.clone();
        let result = tokio::task::spawn_blocking(move || {
            load_key(&path, passphrase.as_deref())
                .with_context(|| format!("could not load {}", path.display()))
        })
        .await
        .context("key worker failed")?;
        let key = match result {
            Ok(key) => key,
            Err(err) => {
                first_error.get_or_insert(err);
                continue;
            }
        };
        loaded = true;
        let key = PrivateKeyWithHashAlg::new(Arc::new(key), hash);
        if session
            .authenticate_publickey(&host.user, key)
            .await?
            .success()
        {
            return Ok(true);
        }
    }
    if let (false, Some(err)) = (loaded, first_error) {
        return Err(err);
    }
    Ok(false)
}

/// Offers the SSH agent's keys (with IdentitiesOnly, only those of an IdentityFile). Whether
/// one was accepted.
async fn with_agent(session: &mut Handle<Client>, host: &Endpoint) -> Result<bool> {
    #[cfg(windows)]
    let mut agent = AgentClient::connect_named_pipe(r"\\.\pipe\openssh-ssh-agent")
        .await
        .context(
            "SSH agent not reachable (start the OpenSSH Authentication Agent service, \
             or use a key file instead)",
        )?;
    #[cfg(unix)]
    let mut agent = AgentClient::connect_env()
        .await
        .context("SSH agent not reachable (SSH_AUTH_SOCK unset or stale)")?;
    let hash = session.best_supported_rsa_hash().await?.flatten();
    let mut keys = agent.request_identities().await?;
    anyhow::ensure!(!keys.is_empty(), "SSH agent has no keys loaded");
    // IdentitiesOnly: only the agent keys whose IdentityFile has a `.pub` beside it.
    if host.identities_only && !host.identity_files.is_empty() {
        filter_agent_keys(&mut keys, &host.identity_files);
        anyhow::ensure!(
            !keys.is_empty(),
            "IdentitiesOnly: no SSH agent key matches an IdentityFile (its .pub file)"
        );
    }
    for key in keys {
        let key = key.public_key().into_owned();
        if session
            .authenticate_publickey_with(&host.user, key, hash, &mut agent)
            .await?
            .success()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn filter_agent_keys(keys: &mut Vec<AgentIdentity>, identity_files: &[PathBuf]) {
    let allowed: Vec<_> = identity_files
        .iter()
        .filter_map(|p| {
            let mut pub_file = p.clone().into_os_string();
            pub_file.push(".pub");
            let text = super::ssh_config::read_small(pub_file.as_ref()).ok()??;
            // `type base64 comment`, or the base64 alone.
            let base64 = text.split_whitespace().take(2).last()?;
            russh::keys::parse_public_key_base64(base64).ok()
        })
        .collect();
    keys.retain(|k| {
        allowed
            .iter()
            .any(|a| a.key_data() == k.public_key().key_data())
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use russh::keys::{ssh_key::LineEnding, Algorithm};

    #[test]
    fn identities_only_matches_hybrid_agent_keys() {
        let dir = tempfile::tempdir().unwrap();
        let id = dir.path().join("identity");
        let public = dir.path().join("identity.pub");
        let other = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        for algorithm in [Algorithm::MlDsa44Ed25519, Algorithm::MlDsa87P384] {
            let key = PrivateKey::random(&mut rand::rng(), algorithm).unwrap();
            std::fs::write(&public, key.public_key().to_openssh().unwrap()).unwrap();
            let mut keys = vec![
                other.public_key().clone().into(),
                key.public_key().clone().into(),
            ];
            filter_agent_keys(&mut keys, std::slice::from_ref(&id));
            assert_eq!(keys.len(), 1);
            assert_eq!(keys[0].public_key().as_ref(), key.public_key());
            std::fs::remove_file(&public).unwrap();
            filter_agent_keys(&mut keys, std::slice::from_ref(&id));
            assert!(keys.is_empty());
        }
    }

    #[test]
    fn hybrid_identities_and_passphrase_errors() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("id_mldsa44_ed25519");
        let second = dir.path().join("id_mldsa87_p384");
        let key = PrivateKey::random(&mut rand::rng(), Algorithm::MlDsa44Ed25519).unwrap();
        let encrypted = key.encrypt(&mut rand::rng(), "test passphrase").unwrap();
        std::fs::write(&first, encrypted.to_openssh(LineEnding::LF).unwrap()).unwrap();
        std::fs::write(&second, "not a key").unwrap();
        assert_eq!(key_files_in(dir.path()), [first.clone(), second.clone()]);
        let decrypted = load_key(&first, Some("test passphrase")).unwrap();
        assert_eq!(decrypted.public_key(), key.public_key());
        let error = |path: &Path, pass| load_key(path, pass).unwrap_err().to_string();
        assert!(error(&first, None).contains("requires a passphrase"));
        assert!(error(&first, Some("wrong")).contains("incorrect passphrase"));
        assert!(error(&second, None).contains("unsupported"));
    }
}
