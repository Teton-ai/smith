//! LAN reachability rounds. The api picks the peers each device probes; every device in a
//! round listens on `PORT` so its peers can reach it.

use crate::session::SessionHandle;
use crate::utils::network::NetworkClient;
use crate::utils::schema::{LanPeer, LanProbeOutcome, LanProbeReport, LanProbeResult, LanRound};
use futures::StreamExt;
use std::io::ErrorKind;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, sleep_until, timeout};
use tracing::{error, info, warn};

/// Fixed, so a firewall rule can allow it once p2p serves files on it.
pub const PORT: u16 = 40474;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const ANSWER_TIMEOUT: Duration = Duration::from_secs(3);
/// A refused peer may not have opened its listener yet.
const REFUSED_RETRY: Duration = Duration::from_secs(10);
const REPORT_ATTEMPTS: u32 = 3;
const REPORT_RETRY: Duration = Duration::from_secs(10);
/// Mixed LANs probe every pair, which can be many peers.
const MAX_CONCURRENT_PROBES: usize = 32;

/// Runs each round once. The api sends a round on every poll while it runs, and only
/// starts the LAN's next round after this one ended, so a new round replaces the old one.
#[derive(Default)]
pub struct Rounds {
    current: Option<(i32, JoinHandle<()>)>,
}

impl Rounds {
    pub fn on_poll(&mut self, round: LanRound, reporter: Reporter) {
        if self.current.as_ref().is_some_and(|(id, _)| *id == round.id) {
            return;
        }
        if let Some((_, task)) = self.current.take() {
            task.abort();
        }
        info!(
            round = round.id,
            peers = round.peers.len(),
            "Starting LAN round"
        );
        let id = round.id;
        self.current = Some((id, tokio::spawn(run(round, reporter))));
    }
}

/// Sends the round's results to the api, with the same credentials as the poll.
pub struct Reporter {
    pub hostname: String,
    pub session: SessionHandle,
    pub token: Option<String>,
}

impl Reporter {
    async fn send(self, report: LanProbeReport) {
        let mut client = NetworkClient::new();
        client.set_hostname(self.hostname.clone());
        for attempt in 1..=REPORT_ATTEMPTS {
            let token = self
                .session
                .bearer_token()
                .await
                .or_else(|| self.token.clone())
                .unwrap_or_default();
            match client
                .send_compressed_post(&token, "/lan/probes", &report)
                .await
            {
                Ok((status, _)) if status.is_success() => return,
                // The round ended or the device left it; sending again won't help.
                Ok((status, _)) if status.is_client_error() => {
                    warn!(round = report.round_id, %status, "LAN round report rejected");
                    return;
                }
                Ok((status, _)) => {
                    warn!(round = report.round_id, %status, "LAN round report failed")
                }
                Err(err) => warn!(round = report.round_id, "LAN round report failed: {err}"),
            }
            if attempt < REPORT_ATTEMPTS {
                sleep(REPORT_RETRY).await;
            }
        }
        error!(
            round = report.round_id,
            "Gave up sending the LAN round report"
        );
    }
}

async fn run(round: LanRound, reporter: Reporter) {
    let serial = crate::utils::system::get_serial_number();
    let now = Instant::now();
    let probe_at = now + Duration::from_secs(round.probe_in_secs);
    let listen_until = now + Duration::from_secs(round.listen_for_secs);

    let probe_and_report = async {
        sleep_until(probe_at).await;
        // Owned peers: a stream over borrowed ones isn't `Send` enough for `tokio::spawn`.
        let results = futures::stream::iter(round.peers.clone())
            .map(|peer| async move { probe_until(&peer, listen_until).await })
            .buffer_unordered(MAX_CONCURRENT_PROBES)
            .collect()
            .await;
        reporter
            .send(LanProbeReport {
                round_id: round.id,
                results,
            })
            .await;
    };
    // Joined rather than spawned, so replacing the round also closes the listener.
    tokio::join!(
        listen(round.address, &serial, listen_until),
        probe_and_report
    );
}

/// Answers each connection with this device's serial, so a prober can tell it reached
/// the device it meant to and not whatever now holds the address.
/// Only on the LAN address, so other interfaces (such as a modem's) never expose the port.
async fn listen(address: IpAddr, serial: &str, until: Instant) {
    let listener = match TcpListener::bind((address, PORT)).await {
        Ok(listener) => listener,
        Err(err) => {
            error!(%address, port = PORT, "Failed to open the LAN listener: {err}");
            return;
        }
    };
    let answer = format!("smith {serial}\n");
    let accept = async {
        loop {
            match listener.accept().await {
                Ok((mut stream, peer)) => {
                    match timeout(ANSWER_TIMEOUT, stream.write_all(answer.as_bytes())).await {
                        Ok(Ok(())) => {}
                        Ok(Err(err)) => warn!(%peer, "Failed to answer a LAN probe: {err}"),
                        Err(_) => warn!(%peer, "Timed out answering a LAN probe"),
                    }
                }
                Err(err) => {
                    warn!("LAN listener failed to accept: {err}");
                    sleep(Duration::from_millis(100)).await;
                }
            }
        }
    };
    tokio::select! {
        () = sleep_until(until) => {}
        () = accept => {}
    }
}

async fn probe_until(peer: &LanPeer, until: Instant) -> LanProbeResult {
    let target = SocketAddr::new(peer.address, PORT);
    loop {
        let outcome = probe(target, &peer.serial_number).await;
        if outcome != LanProbeOutcome::Refused || Instant::now() + REFUSED_RETRY >= until {
            return LanProbeResult {
                serial_number: peer.serial_number.clone(),
                outcome,
            };
        }
        sleep(REFUSED_RETRY).await;
    }
}

async fn probe(target: SocketAddr, serial: &str) -> LanProbeOutcome {
    let stream = match timeout(CONNECT_TIMEOUT, TcpStream::connect(target)).await {
        Ok(Ok(stream)) => stream,
        Err(_) => return LanProbeOutcome::Timeout,
        Ok(Err(err)) => {
            return match err.kind() {
                ErrorKind::ConnectionRefused => LanProbeOutcome::Refused,
                ErrorKind::TimedOut => LanProbeOutcome::Timeout,
                ErrorKind::HostUnreachable | ErrorKind::NetworkUnreachable => {
                    LanProbeOutcome::Unreachable
                }
                _ => {
                    warn!(%target, "LAN probe failed: {err}");
                    LanProbeOutcome::Unreachable
                }
            };
        }
    };

    let mut line = String::new();
    let mut reader = BufReader::new(stream.take(128));
    match timeout(ANSWER_TIMEOUT, reader.read_line(&mut line)).await {
        Ok(Ok(_)) if line.trim_end().strip_prefix("smith ") == Some(serial) => LanProbeOutcome::Ok,
        _ => LanProbeOutcome::WrongPeer,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn tells_the_peer_from_whatever_else_answers() -> anyhow::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let target = listener.local_addr()?;
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                if let Err(err) = stream.write_all(b"smith TT-1\n").await {
                    warn!("test listener: {err}");
                }
            }
        });
        assert_eq!(probe(target, "TT-1").await, LanProbeOutcome::Ok);
        assert_eq!(probe(target, "TT-2").await, LanProbeOutcome::WrongPeer);

        let closed = TcpListener::bind("127.0.0.1:0").await?.local_addr()?;
        assert_eq!(probe(closed, "TT-1").await, LanProbeOutcome::Refused);
        Ok(())
    }
}
