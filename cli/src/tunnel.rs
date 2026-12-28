use anyhow::{Context, Result};
use russh::keys::*;
use russh::*;
use std::convert::TryFrom;
use std::path::Path;
use std::time::Duration;
use std::{
    env,
    sync::{Arc, Mutex},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::ToSocketAddrs;

struct Client {
    expected_host_key: Option<ssh_key::Fingerprint>,
    presented_host_key: Arc<Mutex<Option<ssh_key::Fingerprint>>>,
}

// More SSH event handlers
// can be defined in this trait
// In this example, we're only using Channel, so these aren't needed.
impl client::Handler for Client {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &ssh_key::PublicKey,
    ) -> Result<bool, Self::Error> {
        let fingerprint = server_public_key.fingerprint(HashAlg::Sha256);
        let mut presented_host_key = match self.presented_host_key.lock() {
            Ok(presented_host_key) => presented_host_key,
            Err(poisoned) => poisoned.into_inner(),
        };
        *presented_host_key = Some(fingerprint);
        Ok(host_key_matches(self.expected_host_key, fingerprint))
    }
}

/// This struct is a convenience wrapper
/// around a russh client
/// that handles the input/output event loop
pub struct Session {
    session: client::Handle<Client>,
    server_host_key_fingerprint: String,
}

fn host_key_matches(
    expected: Option<ssh_key::Fingerprint>,
    presented: ssh_key::Fingerprint,
) -> bool {
    expected.is_none_or(|expected| expected == presented)
}

pub fn parse_tunnel_host_key_pin(value: &str) -> Result<ssh_key::Fingerprint> {
    if value.starts_with("SHA256:") {
        let fingerprint = value
            .parse::<ssh_key::Fingerprint>()
            .context("Expected a valid SHA256 tunnel host key fingerprint")?;
        if !fingerprint.is_sha256() {
            anyhow::bail!("Expected a valid SHA256 tunnel host key fingerprint");
        }
        return Ok(fingerprint);
    }

    let public_key = ssh_key::PublicKey::from_openssh(value)
        .context("Expected a SHA256 fingerprint or an OpenSSH public key")?;
    Ok(public_key.fingerprint(HashAlg::Sha256))
}

fn read_presented_host_key(
    presented_host_key: &Mutex<Option<ssh_key::Fingerprint>>,
) -> Option<ssh_key::Fingerprint> {
    match presented_host_key.lock() {
        Ok(presented_host_key) => *presented_host_key,
        Err(poisoned) => *poisoned.into_inner(),
    }
}

fn ssh_term(term: Option<&str>) -> &str {
    match term {
        Some("xterm-ghostty") => "xterm-256color",
        Some(term) => term,
        None => "xterm",
    }
}

impl Session {
    pub async fn connect<P: AsRef<Path>, A: ToSocketAddrs>(
        key_path: P,
        user: impl Into<String>,
        openssh_cert_path: Option<P>,
        addrs: A,
        expected_host_key: Option<ssh_key::Fingerprint>,
        host: impl Into<String>,
    ) -> Result<Self> {
        let key_pair = load_secret_key(key_path, None)?;
        let host = host.into();

        // load ssh certificate
        let mut openssh_cert = None;
        if let Some(cert_path) = openssh_cert_path {
            openssh_cert = Some(load_openssh_certificate(cert_path)?);
        }

        let config = client::Config {
            inactivity_timeout: Some(Duration::from_secs(300)),
            ..<_>::default()
        };

        let config = Arc::new(config);
        let presented_host_key = Arc::new(Mutex::new(None));
        let sh = Client {
            expected_host_key,
            presented_host_key: Arc::clone(&presented_host_key),
        };

        let mut session = match client::connect(config, addrs, sh).await {
            Ok(session) => session,
            Err(error) => {
                if let (Some(expected), Some(presented)) = (
                    expected_host_key,
                    read_presented_host_key(&presented_host_key),
                ) && !host_key_matches(Some(expected), presented)
                {
                    anyhow::bail!(
                        "tunnel server host key mismatch for {host}: expected {expected}, got {presented}; possible man-in-the-middle. If the server key legitimately changed, update tunnel_host_key in ~/.smith/config.toml"
                    );
                }
                return Err(error.into());
            }
        };

        let auth_res = match openssh_cert {
            Some(cert) => {
                session
                    .authenticate_openssh_cert(user, Arc::new(key_pair), cert)
                    .await?
            }
            None => {
                session
                    .authenticate_publickey(
                        user,
                        PrivateKeyWithHashAlg::new(
                            Arc::new(key_pair),
                            session.best_supported_rsa_hash().await?.flatten(),
                        ),
                    )
                    .await?
            }
        };

        if !auth_res.success() {
            anyhow::bail!("SSH authentication failed");
        }

        let server_host_key_fingerprint = read_presented_host_key(&presented_host_key)
            .ok_or_else(|| anyhow::anyhow!("SSH server did not present a host key"))?;

        Ok(Self {
            session,
            server_host_key_fingerprint: server_host_key_fingerprint.to_string(),
        })
    }

    pub fn server_host_key_fingerprint(&self) -> &str {
        &self.server_host_key_fingerprint
    }

    pub async fn call(&mut self) -> Result<u32> {
        let mut channel = self.session.channel_open_session().await?;

        // This example doesn't terminal resizing after the connection is established
        let (w, h) = termion::terminal_size()?;

        // Request an interactive PTY from the server
        let term = env::var("TERM").ok();
        channel
            .request_pty(
                false,
                ssh_term(term.as_deref()),
                w as u32,
                h as u32,
                0,
                0,
                &[], // ideally you want to pass the actual terminal modes here
            )
            .await?;
        channel.request_shell(true).await?;

        let code;
        let mut stdin = tokio_fd::AsyncFd::try_from(0)?;
        let mut stdout = tokio_fd::AsyncFd::try_from(1)?;
        let mut buf = vec![0; 1024];
        let mut stdin_closed = false;

        loop {
            // Handle one of the possible events:
            tokio::select! {
                // There's terminal input available from the user
                r = stdin.read(&mut buf), if !stdin_closed => {
                    match r {
                        Ok(0) => {
                            stdin_closed = true;
                            channel.eof().await?;
                        },
                        // Send it to the server
                        Ok(n) => channel.data(&buf[..n]).await?,
                        Err(e) => return Err(e.into()),
                    };
                },
                // There's an event available on the session channel
                Some(msg) = channel.wait() => {
                    match msg {
                        // Write data to the terminal
                        ChannelMsg::Data { ref data } => {
                            stdout.write_all(data).await?;
                            stdout.flush().await?;
                        }
                        // The command has returned an exit code
                        ChannelMsg::ExitStatus { exit_status } => {
                            code = exit_status;
                            if !stdin_closed {
                                channel.eof().await?;
                            }
                            break;
                        }
                        _ => {}
                    }
                },
            }
        }
        Ok(code)
    }

    pub async fn close(&mut self) -> Result<()> {
        self.session
            .disconnect(Disconnect::ByApplication, "", "English")
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{host_key_matches, parse_tunnel_host_key_pin, ssh_term};
    use russh::keys::*;

    #[test]
    fn uses_remote_compatible_term_for_ghostty() {
        assert_eq!(ssh_term(Some("xterm-ghostty")), "xterm-256color");
        assert_eq!(ssh_term(Some("screen-256color")), "screen-256color");
        assert_eq!(ssh_term(None), "xterm");
    }

    #[test]
    fn accepts_matching_host_key_and_rejects_mismatches() -> anyhow::Result<()> {
        let private_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)?;
        let fingerprint = private_key.public_key().fingerprint(HashAlg::Sha256);
        let other_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)?;
        let other_fingerprint = other_key.public_key().fingerprint(HashAlg::Sha256);

        assert!(host_key_matches(Some(fingerprint), fingerprint));
        assert!(!host_key_matches(Some(fingerprint), other_fingerprint));
        assert!(host_key_matches(None, fingerprint));
        Ok(())
    }

    #[test]
    fn parses_sha256_fingerprint_and_openssh_public_key_pins() -> anyhow::Result<()> {
        let private_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)?;
        let public_key = private_key.public_key();
        let fingerprint = public_key.fingerprint(HashAlg::Sha256);
        let openssh_key = format!("{} test-key", public_key.to_openssh()?);

        assert_eq!(
            parse_tunnel_host_key_pin(&fingerprint.to_string())?,
            fingerprint
        );
        assert_eq!(parse_tunnel_host_key_pin(&openssh_key)?, fingerprint);
        Ok(())
    }

    #[test]
    fn rejects_garbage_host_key_pins() {
        assert!(parse_tunnel_host_key_pin("not a host key").is_err());
        assert!(parse_tunnel_host_key_pin("SHA256:not-base64").is_err());
    }
}
