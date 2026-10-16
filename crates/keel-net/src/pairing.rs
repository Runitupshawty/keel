use crate::{
    node::{now, random},
    scope::valid_label,
    wire, Node, Peer, ALPN,
};
use anyhow::{ensure, Context, Result};
use hmac::{Hmac, Mac};
use iroh::{endpoint::Connection, Endpoint, EndpointAddr, SecretKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{fmt, str::FromStr, sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

const LIFETIME: Duration = Duration::from_secs(600);
/// How long a new code waits for a relay before it is shown without one (local
/// discovery on): the code then works on the same network only, until the relay
/// connects.
const OFFLINE_RELAY_WAIT: Duration = Duration::from_secs(5);
const SHORT: &str = "keel1-";
/// Most addresses a ticket or identity may carry. What this node builds is trimmed
/// to it, so its own codes and identities always decode.
const MAX_ADDRS: usize = 32;
const TICKET: &str = "keel-ticket1-";

/// A bearer invitation. Display shows the 128-bit short form; Debug is redacted.
/// Generated invitations retain a full ticket for offline/QR use. A parsed short
/// form only knows the rendezvous id and needs address lookup (global, or mDNS on
/// the same network); its `ticket` method therefore returns that same short form.
#[derive(Clone)]
pub struct PairCode(String);
impl fmt::Debug for PairCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PairCode([redacted])")
    }
}
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Ticket {
    pub secret: [u8; 16],
    pub addr: EndpointAddr,
    pub expires: i64,
}
/// `addr` with at most `MAX_ADDRS` addresses (relay addresses sort first, so they stay).
fn capped(mut addr: EndpointAddr) -> EndpointAddr {
    while addr.addrs.len() > MAX_ADDRS {
        addr.addrs.pop_last();
    }
    addr
}
fn key(secret: &[u8; 16]) -> SecretKey {
    let mut hash = Sha256::new();
    hash.update(b"keel/net/1 rendezvous");
    hash.update(secret);
    SecretKey::from_bytes(&hash.finalize().into())
}
impl PairCode {
    /// Full generated ticket, suitable for QR. Treat this and Display as secrets.
    pub fn ticket(&self) -> String {
        self.0.clone()
    }
    pub(crate) fn encode(ticket: &Ticket) -> Result<Self> {
        let ticket = Ticket {
            addr: capped(ticket.addr.clone()),
            ..ticket.clone()
        };
        Ok(Self(format!(
            "{TICKET}{}",
            data_encoding::BASE32_NOPAD
                .encode(&wire::encode(&ticket)?)
                .to_ascii_lowercase()
        )))
    }
    pub(crate) fn decode(&self) -> Result<Ticket> {
        if let Some(encoded) = self.0.strip_prefix(TICKET) {
            let ticket: Ticket = wire::decode(
                &data_encoding::BASE32_NOPAD.decode(encoded.to_ascii_uppercase().as_bytes())?,
            )?;
            ensure!(
                ticket.addr.id == key(&ticket.secret).public(),
                "invalid invitation"
            );
            ensure!(ticket.addr.addrs.len() <= MAX_ADDRS, "invalid invitation");
            Ok(ticket)
        } else {
            let encoded = self
                .0
                .strip_prefix(SHORT)
                .context("invalid invitation")?
                .replace('-', "");
            let secret: [u8; 16] = data_encoding::BASE32_NOPAD
                .decode(encoded.to_ascii_uppercase().as_bytes())?
                .try_into()
                .map_err(|_| anyhow::anyhow!("invalid invitation"))?;
            Ok(Ticket {
                addr: EndpointAddr::new(key(&secret).public()),
                secret,
                expires: 0,
            })
        }
    }
}
impl fmt::Display for PairCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ticket = self.decode().map_err(|_| fmt::Error)?;
        let text = data_encoding::BASE32_NOPAD
            .encode(&ticket.secret)
            .to_ascii_lowercase();
        write!(
            f,
            "{SHORT}{}-{}-{}-{}",
            &text[..7],
            &text[7..14],
            &text[14..20],
            &text[20..]
        )
    }
}
impl FromStr for PairCode {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        ensure!(s.len() <= 16 * 1024, "invalid invitation");
        let code = Self(s.trim().to_ascii_lowercase());
        code.decode()
            .map_err(|_| anyhow::anyhow!("invalid invitation"))?;
        Ok(code)
    }
}

pub(crate) struct Invitation {
    pub endpoint: Endpoint,
    pub stop: CancellationToken,
}
/// Unauthenticated pairing handshakes in progress at once. Another joiner waits up to
/// `PROOF_WAIT` for a slot and is refused only then; the joiner retries a refusal.
const MAX_PAIRING_ATTEMPTS: usize = 4;
/// How long a joiner waits before it tries a host that refused or reset it again.
const RETRY_WAIT: Duration = Duration::from_millis(250);
/// How long a joiner has to connect, and then to prove it knows the code, before its
/// handshake slot goes to the next one (a device on the network cannot keep them busy).
pub(crate) const PROOF_WAIT: Duration = Duration::from_secs(2);

/// A free handshake slot, waiting up to `PROOF_WAIT` for one; None when none frees up.
async fn take_slot(
    slots: &Arc<tokio::sync::Semaphore>,
) -> Option<tokio::sync::OwnedSemaphorePermit> {
    tokio::time::timeout(PROOF_WAIT, slots.clone().acquire_owned())
        .await
        .ok()?
        .ok()
}

/// A host whose handshake slots stay busy refuses the connection, and a restarted one
/// resets it: both are worth another try, unlike a wrong code or a rejected proof.
fn busy_or_reset(e: &(dyn std::error::Error + 'static)) -> bool {
    use iroh::endpoint::{ConnectionError, TransportErrorCode};
    std::iter::successors(Some(e), |e| e.source()).any(|e| {
        matches!(
            e.downcast_ref::<ConnectionError>(),
            Some(ConnectionError::Reset)
        ) || matches!(
            e.downcast_ref::<ConnectionError>(),
            Some(ConnectionError::ConnectionClosed(c))
                if c.error_code == TransportErrorCode::CONNECTION_REFUSED
        )
    })
}
#[derive(Clone, Serialize, Deserialize)]
struct Identity {
    addr: EndpointAddr,
    label: String,
    nonce: [u8; 32],
}
/// The host's first message: a fresh nonce and the expiry, nothing identifying.
#[derive(Serialize, Deserialize)]
struct Offer {
    nonce: [u8; 32],
    expires: i64,
}
/// Sent only after the joiner proved it knows the code; the proof also confirms
/// that the host committed the pairing.
#[derive(Serialize, Deserialize)]
struct Accepted {
    host: Identity,
    proof: [u8; 32],
}
#[derive(Serialize)]
struct Transcript<'a> {
    joiner: &'a Identity,
    offer: &'a [u8; 32],
    host: Option<&'a Identity>,
    expires: i64,
}
impl Transcript<'_> {
    fn bytes(&self) -> Result<Vec<u8>> {
        wire::encode(self)
    }
}

fn proof(secret: &[u8; 16], role: &[u8], transcript: &[u8]) -> [u8; 32] {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).expect("HMAC accepts any key length");
    mac.update(b"keel/net/1 pair");
    mac.update(role);
    mac.update(transcript);
    mac.finalize().into_bytes().into()
}
fn verify(secret: &[u8; 16], role: &[u8], transcript: &[u8], tag: &[u8; 32]) -> Result<()> {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).expect("HMAC accepts any key length");
    mac.update(b"keel/net/1 pair");
    mac.update(role);
    mac.update(transcript);
    mac.verify_slice(tag)
        .map_err(|_| anyhow::anyhow!("pairing authentication failed"))
}
impl Node {
    fn identity(&self) -> Result<Identity> {
        Ok(Identity {
            addr: capped(self.endpoint.addr()),
            label: self.label(),
            nonce: random()?,
        })
    }

    pub async fn pair_code(&self) -> Result<PairCode> {
        ensure!(!self.stop.is_cancelled(), "node closed");
        // Never hold the pairing lock across network waits: close() needs it.
        let old = self.pairing.lock().await.take();
        if let Some(old) = old {
            old.stop.cancel();
            old.endpoint.close().await;
        }
        let secret = random()?;
        let endpoint = self.options.bind(key(&secret)).await?;
        if !matches!(self.options.relay_mode, iroh::RelayMode::Disabled) {
            // With local discovery the code also works on a network without internet,
            // so an unreachable relay only shortens the wait.
            let wait = if self.options.local_discovery {
                self.options.request_timeout.min(OFFLINE_RELAY_WAIT)
            } else {
                self.options.request_timeout
            };
            let online = tokio::select! {
                _ = self.stop.cancelled() => false,
                online = tokio::time::timeout(wait, endpoint.online()) => online.is_ok(),
            };
            if !online && (self.stop.is_cancelled() || !self.options.local_discovery) {
                endpoint.close().await;
                ensure!(!self.stop.is_cancelled(), "node closed");
                anyhow::bail!("pairing relay unavailable");
            }
        }
        let expires = now() + LIFETIME.as_secs() as i64;
        let deadline = tokio::time::Instant::now() + LIFETIME;
        let code = PairCode::encode(&Ticket {
            secret,
            addr: endpoint.addr(),
            expires,
        })?;
        let stop = self.stop.child_token();
        let mut active = self.pairing.lock().await;
        if self.stop.is_cancelled() {
            drop(active);
            endpoint.close().await;
            anyhow::bail!("node closed");
        }
        // A concurrent pair_code may have installed one; its loop closes it.
        if let Some(old) = active.replace(Invitation {
            endpoint: endpoint.clone(),
            stop: stop.clone(),
        }) {
            old.stop.cancel();
        }
        drop(active);
        let weak = self.weak.clone();
        // The mutex serializes successful proofs/commit, not network handshakes.
        let consumed = Arc::new(tokio::sync::Mutex::new(false));
        let attempts = Arc::new(tokio::sync::Semaphore::new(MAX_PAIRING_ATTEMPTS));
        let timeout = self.options.request_timeout;
        self.tasks.spawn(async move {
            loop {
                let incoming = tokio::select! { biased;
                    _ = stop.cancelled() => break,
                    _ = tokio::time::sleep_until(deadline) => break,
                    incoming = endpoint.accept() => match incoming { Some(i) => i, None => break }
                };
                let permit = tokio::select! { biased;
                    _ = stop.cancelled() => break,
                    permit = take_slot(&attempts) => permit,
                };
                let Some(permit) = permit else {
                    incoming.refuse();
                    continue;
                };
                let Some(node) = weak.upgrade() else { break };
                let consumed = consumed.clone(); let stop = stop.clone(); let weak = weak.clone();
                node.tasks.spawn(async move {
                    let _permit = permit;
                    let exchange = async {
                        let conn = tokio::time::timeout(PROOF_WAIT, incoming).await??;
                        let result = if let Some(node) = weak.upgrade() { node.accept_pair(&conn,secret,expires,deadline,consumed).await } else { anyhow::bail!("node closed") };
                        if result.is_err() { conn.close(1u8.into(),b"pairing failed"); }
                        result
                    };
                    tokio::select! { biased;
                        _ = stop.cancelled() => {},
                        // Single use: once a pairing completed, close the endpoint.
                        result = tokio::time::timeout_at(deadline.min(tokio::time::Instant::now()+timeout),exchange) => if matches!(result, Ok(Ok(()))) { stop.cancel(); },
                    }
                });
            }
            stop.cancel(); endpoint.close().await;
        });
        Ok(code)
    }

    /// Host side. The rendezvous id is public (address lookup), so nothing about
    /// this device is sent until the joiner has proved it knows the code.
    async fn accept_pair(
        &self,
        conn: &Connection,
        secret: [u8; 16],
        expires: i64,
        deadline: tokio::time::Instant,
        consumed: Arc<tokio::sync::Mutex<bool>>,
    ) -> Result<()> {
        // Up to the joiner's proof the slot is bounded by `PROOF_WAIT`.
        let (mut send, _recv, joiner, offer, tag) = tokio::time::timeout(PROOF_WAIT, async {
            let (mut send, mut recv) = conn.accept_bi().await?;
            let joiner: Identity = wire::recv(&mut recv).await?;
            ensure!(
                joiner.addr.id == conn.remote_id()
                    && joiner.addr.addrs.len() <= MAX_ADDRS
                    && valid_label(&joiner.label),
                "invalid peer identity"
            );
            ensure!(
                !*consumed.lock().await && tokio::time::Instant::now() < deadline,
                "invitation unavailable"
            );
            let offer: [u8; 32] = random()?;
            wire::send(
                &mut send,
                &Offer {
                    nonce: offer,
                    expires,
                },
            )
            .await?;
            let tag: [u8; 32] = wire::recv(&mut recv).await?;
            anyhow::Ok((send, recv, joiner, offer, tag))
        })
        .await
        .map_err(|_| anyhow::anyhow!("the joiner's proof came too late"))??;
        let mut transcript = Transcript {
            joiner: &joiner,
            offer: &offer,
            host: None,
            expires,
        };
        verify(&secret, b"joiner", &transcript.bytes()?, &tag)?;
        let host = self.identity()?;
        {
            let mut used = consumed.lock().await;
            ensure!(
                !*used && tokio::time::Instant::now() < deadline,
                "invitation unavailable"
            );
            self.paired(joiner.addr.clone(), joiner.label.clone())?;
            *used = true;
        }
        transcript.host = Some(&host);
        let proof = proof(&secret, b"committed", &transcript.bytes()?);
        wire::send(&mut send, &Accepted { host, proof }).await?;
        send.finish()?;
        // Keep the QUIC handle alive until the joiner receives the final proof.
        let _ = send.stopped().await;
        Ok(())
    }

    /// Joiner side. The joiner proves first: the rendezvous endpoint's TLS key
    /// is derived from the code, so only a code holder can be on the other end.
    pub async fn pair_with(&self, code: &PairCode) -> Result<Peer> {
        ensure!(!self.stop.is_cancelled(), "node closed");
        let ticket = code.decode()?;
        tokio::time::timeout(self.options.request_timeout, async {
            let conn = loop {
                match self.endpoint.connect(ticket.addr.clone(), ALPN).await {
                    Ok(conn) => break conn,
                    Err(e) if busy_or_reset(&e) => tokio::time::sleep(RETRY_WAIT).await,
                    Err(e) => return Err(e.into()),
                }
            };
            let result = async {
                let (mut send, mut recv) = conn.open_bi().await?;
                let joiner = self.identity()?;
                wire::send(&mut send, &joiner).await?;
                let offer: Offer = wire::recv(&mut recv).await?;
                ensure!(
                    ticket.expires == 0 || ticket.expires == offer.expires,
                    "invalid invitation"
                );
                let mut transcript = Transcript {
                    joiner: &joiner,
                    offer: &offer.nonce,
                    host: None,
                    expires: offer.expires,
                };
                let tag = proof(&ticket.secret, b"joiner", &transcript.bytes()?);
                wire::send(&mut send, &tag).await?;
                send.finish()?;
                let accepted: Accepted = wire::recv(&mut recv).await?;
                ensure!(
                    accepted.host.addr.addrs.len() <= MAX_ADDRS,
                    "invalid invitation"
                );
                transcript.host = Some(&accepted.host);
                verify(
                    &ticket.secret,
                    b"committed",
                    &transcript.bytes()?,
                    &accepted.proof,
                )?;
                self.paired(accepted.host.addr.clone(), accepted.host.label.clone())
            }
            .await;
            conn.close(0u8.into(), b"pairing finished");
            result
        })
        .await?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn inviter_monotonic_deadline_controls_expiry_despite_clock_skew() {
        for skew in [-3600, 3600] {
            let da = tempfile::tempdir().unwrap();
            let db = tempfile::tempdir().unwrap();
            let a = crate::tests::open(&da, Arc::default()).await;
            let b = crate::tests::open(&db, Arc::default()).await;
            let secret = random().unwrap();
            let ep = a
                .options
                .builder(key(&secret))
                .unwrap()
                .bind()
                .await
                .unwrap();
            let expires = now() + 600 + skew;
            let code = PairCode::encode(&Ticket {
                secret,
                addr: ep.addr(),
                expires,
            })
            .unwrap();
            let parsed: PairCode = code.ticket().parse().unwrap();
            let serving = ep.clone();
            let host = a.clone();
            let server = tokio::spawn(async move {
                let conn = serving.accept().await.unwrap().await.unwrap();
                host.accept_pair(
                    &conn,
                    secret,
                    expires,
                    tokio::time::Instant::now() + LIFETIME,
                    Arc::new(tokio::sync::Mutex::new(false)),
                )
                .await
                .unwrap();
            });
            assert_eq!(b.pair_with(&parsed).await.unwrap().id.0, a.id());
            server.await.unwrap();
            ep.close().await;
            a.close().await;
            b.close().await;
        }
    }

    #[tokio::test]
    async fn host_rejects_past_monotonic_deadline() {
        let da = tempfile::tempdir().unwrap();
        let db = tempfile::tempdir().unwrap();
        let a = crate::tests::open(&da, Arc::default()).await;
        let b = crate::tests::open(&db, Arc::default()).await;
        let secret = random().unwrap();
        let ep = a
            .options
            .builder(key(&secret))
            .unwrap()
            .bind()
            .await
            .unwrap();
        let expires = now() + 600;
        let code = PairCode::encode(&Ticket {
            secret,
            addr: ep.addr(),
            expires,
        })
        .unwrap();
        let serving = ep.clone();
        let host = a.clone();
        let server = tokio::spawn(async move {
            let conn = serving.accept().await.unwrap().await.unwrap();
            assert!(host
                .accept_pair(
                    &conn,
                    secret,
                    expires,
                    tokio::time::Instant::now(),
                    Arc::new(tokio::sync::Mutex::new(false))
                )
                .await
                .is_err());
            conn.close(1u8.into(), b"expired");
        });
        assert!(b.pair_with(&code).await.is_err());
        server.await.unwrap();
        ep.close().await;
        assert!(a.peers().is_empty());
        assert!(b.peers().is_empty());
        a.close().await;
        b.close().await;
    }

    #[tokio::test]
    async fn host_reveals_nothing_before_the_joiner_proves_the_code() {
        let da = tempfile::tempdir().unwrap();
        let db = tempfile::tempdir().unwrap();
        let a = crate::tests::open(&da, Arc::default()).await;
        let b = crate::tests::open(&db, Arc::default()).await;
        a.set_label("Hidden host");
        let secret = random().unwrap();
        let ep = a
            .options
            .builder(key(&secret))
            .unwrap()
            .bind()
            .await
            .unwrap();
        let serving = ep.clone();
        let host = a.clone();
        let server = tokio::spawn(async move {
            let conn = serving.accept().await.unwrap().await.unwrap();
            let result = host
                .accept_pair(
                    &conn,
                    secret,
                    now() + 600,
                    tokio::time::Instant::now() + LIFETIME,
                    Arc::new(tokio::sync::Mutex::new(false)),
                )
                .await;
            conn.close(1u8.into(), b"failed");
            result
        });
        // A joiner without the code: it can reach the public rendezvous id.
        let conn = b.endpoint.connect(ep.addr(), ALPN).await.unwrap();
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        wire::send(&mut send, &b.identity().unwrap()).await.unwrap();
        let first: ciborium::Value = wire::recv(&mut recv).await.unwrap();
        let keys: Vec<_> = first
            .as_map()
            .unwrap()
            .iter()
            .map(|(k, _)| k.as_text().unwrap().to_string())
            .collect();
        assert_eq!(keys, ["nonce", "expires"]);
        wire::send(&mut send, &[0u8; 32]).await.unwrap();
        assert!(wire::recv::<ciborium::Value>(&mut recv).await.is_err());
        assert!(server.await.unwrap().is_err());
        assert!(a.peers().is_empty());
        ep.close().await;
        a.close().await;
        b.close().await;
    }

    fn many_addrs(id: iroh::EndpointId, n: u16) -> EndpointAddr {
        let mut addr = EndpointAddr::new(id);
        for port in 1..=n {
            addr.addrs
                .insert(iroh::TransportAddr::Ip(std::net::SocketAddr::from((
                    [10, 0, 0, 1],
                    port,
                ))));
        }
        addr
    }

    #[test]
    fn a_ticket_with_many_addresses_still_encodes_and_round_trips() {
        let secret = random().unwrap();
        let code = PairCode::encode(&Ticket {
            secret,
            addr: many_addrs(key(&secret).public(), 40),
            expires: now() + 600,
        })
        .unwrap();
        let short = code.to_string();
        assert!(short.starts_with(SHORT));
        let parsed: PairCode = code.ticket().parse().unwrap();
        let ticket = parsed.decode().unwrap();
        assert_eq!(ticket.addr.addrs.len(), MAX_ADDRS);
        assert_eq!(ticket.secret, secret);
        let parsed: PairCode = short.parse().unwrap();
        assert_eq!(parsed.decode().unwrap().secret, secret);
    }

    #[test]
    fn identity_never_carries_more_than_the_cap() {
        let id = key(&random().unwrap()).public();
        assert_eq!(capped(many_addrs(id, 40)).addrs.len(), MAX_ADDRS);
        assert_eq!(capped(many_addrs(id, 3)).addrs.len(), 3);
    }

    #[tokio::test]
    async fn a_full_slot_set_waits_instead_of_refusing() {
        let slots = Arc::new(tokio::sync::Semaphore::new(MAX_PAIRING_ATTEMPTS));
        let mut held = Vec::new();
        for _ in 0..MAX_PAIRING_ATTEMPTS {
            held.push(take_slot(&slots).await.unwrap());
        }
        let freed = held.pop().unwrap();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            drop(freed);
        });
        let started = tokio::time::Instant::now();
        let fifth = take_slot(&slots).await;
        assert!(fifth.is_some());
        assert!(started.elapsed() < PROOF_WAIT);
        // With no slot freed in time, the wait ends in a refusal.
        assert!(take_slot(&slots).await.is_none());
    }

    #[tokio::test]
    async fn only_a_refused_or_reset_connection_is_retried() {
        use iroh::endpoint::ConnectionError;
        assert!(busy_or_reset(&ConnectionError::Reset));
        assert!(!busy_or_reset(&ConnectionError::TimedOut));
        // A host with every slot busy refuses: the joiner sees that through connect().
        let da = tempfile::tempdir().unwrap();
        let db = tempfile::tempdir().unwrap();
        let a = crate::tests::open(&da, Arc::default()).await;
        let b = crate::tests::open(&db, Arc::default()).await;
        let ep = a
            .options
            .builder(key(&random().unwrap()))
            .unwrap()
            .bind()
            .await
            .unwrap();
        let serving = ep.clone();
        let server = tokio::spawn(async move { serving.accept().await.unwrap().refuse() });
        let err = b.endpoint.connect(ep.addr(), ALPN).await.unwrap_err();
        assert!(busy_or_reset(&err), "{err:#}");
        server.await.unwrap();
        ep.close().await;
        a.close().await;
        b.close().await;
    }

    #[test]
    fn proofs_reject_wrong_secret_role_and_transcript() {
        let secret = random().unwrap();
        let wrong = random().unwrap();
        let tag = proof(&secret, b"host", b"transcript");
        assert!(verify(&secret, b"host", b"transcript", &tag).is_ok());
        assert!(verify(&wrong, b"host", b"transcript", &tag).is_err());
        assert!(verify(&secret, b"joiner", b"transcript", &tag).is_err());
        assert!(verify(&secret, b"host", b"altered", &tag).is_err());
    }
}
