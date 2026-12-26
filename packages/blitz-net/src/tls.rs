//! Native trust anchors and nagoya socket transport.
//!
//! DNS always runs on a nagoya worker, including when the fetch future is
//! polled directly by a caller or a local reactor.

use super::{Error, pool::Origin};
use blitz_traits::tls_policy::TlsPolicyError;
use bytes::BytesMut;
use nago_rustls::{
    TlsSession,
    rustls::{ClientConfig, ClientConnection, RootCertStore},
    rustls_pki_types::ServerName,
};
use nagoya::{net::TcpStream, reactor::Handle};
use ps_rustcrypto::policy;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
};

const READ_CHUNK: usize = 16 * 1024;

pub(super) fn default_config() -> Result<Arc<ClientConfig>, Error> {
    static CONFIG: OnceLock<Result<Arc<ClientConfig>, String>> = OnceLock::new();
    match CONFIG.get_or_init(|| native_roots().and_then(build_config)) {
        Ok(config) => Ok(config.clone()),
        Err(error) => Err(Error::Tls(error.clone())),
    }
}

/// Cached native OS trust anchors, loaded once per process.
pub fn native_root_store() -> Result<RootCertStore, String> {
    static ROOTS: OnceLock<Result<RootCertStore, String>> = OnceLock::new();
    ROOTS.get_or_init(load_native_root_store).clone()
}

fn load_native_root_store() -> Result<RootCertStore, String> {
    let native = rustls_native_certs::load_native_certs();
    let mut roots = RootCertStore::empty();
    let (accepted, rejected) = roots.add_parsable_certificates(native.certs);
    if accepted == 0 {
        return Err(format!(
            "no usable native TLS trust anchors: {} loading errors, {rejected} rejected certificates",
            native.errors.len(),
        ));
    }
    if !native.errors.is_empty() || rejected != 0 {
        eprintln!(
            "TLS trust store: {} loading errors, {rejected} rejected certificates",
            native.errors.len(),
        );
    }
    Ok(roots)
}

fn native_roots() -> Result<RootCertStore, String> {
    #[cfg_attr(
        not(all(feature = "sandbox2-witness", debug_assertions)),
        allow(unused_mut)
    )]
    let mut roots = native_root_store()?;
    #[cfg(all(feature = "sandbox2-witness", debug_assertions))]
    crate::chacha_policy::add_witness_roots(&mut roots)?;
    Ok(roots)
}

/// The native roots that are also built-in public roots, matched by subject
/// and key. Like Chrome, CT is enforced only on chains ending in one of
/// these; locally added anchors (enterprise or test CAs) skip it.
fn public_roots(native: &RootCertStore) -> RootCertStore {
    let mut public = RootCertStore::empty();
    public.roots = native
        .roots
        .iter()
        .filter(|root| {
            webpki_roots::TLS_SERVER_ROOTS.iter().any(|built_in| {
                root.subject.as_ref() == built_in.subject.as_ref()
                    && root.subject_public_key_info.as_ref()
                        == built_in.subject_public_key_info.as_ref()
            })
        })
        .cloned()
        .collect();
    public
}

/// HTTP/2 preferred; HTTP/1.1 for servers that do not offer it.
pub(super) fn alpn() -> Vec<Vec<u8>> {
    vec![b"h2".to_vec(), b"http/1.1".to_vec()]
}

fn build_config(roots: RootCertStore) -> Result<Arc<ClientConfig>, String> {
    let public = public_roots(&roots);
    let provider = crate::chacha_provider();
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        .map_err(|error| error.to_string())?
        .dangerous()
        .with_custom_certificate_verifier(crate::certificate_verifier(roots, public)?)
        .with_no_client_auth();
    config.alpn_protocols = alpn();
    #[cfg(all(feature = "sandbox2-witness", debug_assertions))]
    if std::env::var("SANDBOX2_TLS_DEFECT").ok().as_deref() == Some("chacha-load") {
        // Plant a real incompatible ALPN in the production TLS entry point.
        config.alpn_protocols = vec![b"sandbox2-incompatible".to_vec()];
    }
    Ok(Arc::new(config))
}

/// Connection counters and the latest TLS policy refusal for each host.
static HOSTS: Mutex<Option<HashMap<String, HostStats>>> = Mutex::new(None);

/// Connection counters for one host, since the process started.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct HostStats {
    /// New TCP connections opened, TLS attempts included.
    pub connections: u32,
    /// Handshakes refused under the strict TLS policy.
    pub refusals: u32,
    /// TLS handshakes that completed under the strict policy.
    pub handshakes: u32,
    /// The latest TLS policy refusal, cleared by the next TLS attempt.
    pub last_tls_policy_error: Option<TlsPolicyError>,
    /// The protocol the latest connection to this host settled on: `h2`,
    /// `h2 (coalesced)` onto another host's connection, or `http/1.1`.
    pub last_alpn: Option<&'static str>,
}

fn update(host: &str, change: impl FnOnce(&mut HostStats)) -> HostStats {
    let Ok(mut map) = HOSTS.lock() else {
        return HostStats::default();
    };
    let stats = map
        .get_or_insert_with(HashMap::new)
        .entry(host.to_ascii_lowercase())
        .or_default();
    change(stats);
    *stats
}

pub(super) fn record_alpn(host: &str, alpn: &'static str) {
    update(host, |stats| stats.last_alpn = Some(alpn));
}

/// Connection counters for every host contacted so far, sorted by host.
pub fn connection_stats() -> Vec<(String, HostStats)> {
    let mut all: Vec<_> = HOSTS
        .lock()
        .ok()
        .and_then(|map| {
            map.as_ref()
                .map(|map| map.iter().map(|(h, s)| (h.clone(), *s)).collect())
        })
        .unwrap_or_default();
    all.sort_by(|a, b| a.0.cmp(&b.0));
    all
}

pub(super) async fn open(
    origin: &Origin,
    handle: &Handle,
    config: Arc<ClientConfig>,
    addresses: &[nagoya::reactor::socket::Addr],
) -> Result<Transport, Error> {
    if !origin.tls {
        return Ok(Transport::Plain(connect(origin, handle, addresses).await?));
    }
    update(&origin.host, |stats| stats.last_tls_policy_error = None);
    // One connection and one policy. A refusal is terminal for this request.
    match handshake(origin, handle, config, addresses).await {
        Ok(tls) => {
            update(&origin.host, |stats| stats.handshakes += 1);
            Ok(Transport::Tls(tls))
        }
        Err(error) => {
            if let Error::TlsPolicy(reason) = &error {
                update(&origin.host, |stats| {
                    stats.refusals += 1;
                    stats.last_tls_policy_error = Some(*reason);
                });
            }
            // Resource loads may discard the returned error, so log it here.
            info(format_args!("TLS {}: {error}", origin.host));
            Err(error)
        }
    }
}

fn info(message: std::fmt::Arguments<'_>) {
    #[cfg(feature = "tracing")]
    tracing::info!("{message}");
    #[cfg(not(feature = "tracing"))]
    eprintln!("info: {message}");
}

const DNS_ATTEMPTS: u32 = 4;
/// A fresh answer is reused without asking again: a page opens many fetches to one
/// host at once, and a burst of identical lookups is what a VPN resolver drops.
const DNS_FRESH: std::time::Duration = std::time::Duration::from_secs(300);
/// An older answer still beats failing the fetch when every new lookup is lost.
const DNS_STALE: std::time::Duration = std::time::Duration::from_secs(30 * 60);

type DnsAnswer = (std::time::Instant, Vec<nagoya::reactor::socket::Addr>);

fn dns_cache()
-> &'static std::sync::Mutex<std::collections::HashMap<(std::sync::Arc<str>, u16), DnsAnswer>> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<(std::sync::Arc<str>, u16), DnsAnswer>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn cached_answer(
    key: &(std::sync::Arc<str>, u16),
    max_age: std::time::Duration,
) -> Option<Vec<nagoya::reactor::socket::Addr>> {
    let cache = dns_cache().lock().ok()?;
    let (at, addresses) = cache.get(key)?;
    (at.elapsed() <= max_age).then(|| addresses.clone())
}

/// One `host:port` the embedder sends to a loopback socket instead of the
/// address DNS gives, like curl's `--connect-to`. The request keeps its URL,
/// `Host`, TLS server name, origin and cookies; only the dialled socket changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectOverride {
    pub host: String,
    pub port: u16,
    pub to: std::net::SocketAddr,
}

static CONNECT_OVERRIDES: OnceLock<Vec<ConnectOverride>> = OnceLock::new();

/// Installs the process's connect overrides, once, before the first fetch.
/// Only loopback targets are accepted: this exists so a local fixture server
/// can answer for a real host name, never to steer traffic off the machine.
pub fn set_connect_overrides(overrides: Vec<ConnectOverride>) -> Result<(), String> {
    if let Some(bad) = overrides.iter().find(|entry| !entry.to.ip().is_loopback()) {
        return Err(format!(
            "connect override for {}:{} targets {}, which is not loopback",
            bad.host, bad.port, bad.to
        ));
    }
    let normalised = overrides
        .into_iter()
        .map(|entry| ConnectOverride {
            host: entry.host.to_ascii_lowercase(),
            ..entry
        })
        .collect();
    CONNECT_OVERRIDES
        .set(normalised)
        .map_err(|_| "connect overrides are already set".to_owned())
}

/// Parses `host:port:ip:port` entries separated by commas (curl's
/// `--connect-to` form; an IPv6 target is written in brackets).
pub fn parse_connect_overrides(spec: &str) -> Result<Vec<ConnectOverride>, String> {
    spec.split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            let mut parts = entry.splitn(3, ':');
            let (Some(host), Some(port), Some(target)) = (parts.next(), parts.next(), parts.next())
            else {
                return Err(format!(
                    "connect override `{entry}` is not host:port:ip:port"
                ));
            };
            let port = port
                .parse()
                .map_err(|_| format!("connect override `{entry}` has an invalid port"))?;
            let to = target
                .parse()
                .map_err(|_| format!("connect override `{entry}` has an invalid target"))?;
            Ok(ConnectOverride {
                host: host.to_owned(),
                port,
                to,
            })
        })
        .collect()
}

fn connect_override(origin: &Origin) -> Option<nagoya::reactor::socket::Addr> {
    let entry = CONNECT_OVERRIDES
        .get()?
        .iter()
        .find(|entry| entry.port == origin.port && entry.host.eq_ignore_ascii_case(&origin.host))?;
    Some(match entry.to {
        std::net::SocketAddr::V4(address) => {
            nagoya::reactor::socket::Addr::V4(address.ip().octets(), address.port())
        }
        std::net::SocketAddr::V6(address) => {
            nagoya::reactor::socket::Addr::V6(address.ip().octets(), address.port())
        }
    })
}

#[cfg(target_os = "macos")]
fn is_public_dns_candidate(host: &str) -> bool {
    if !host.contains('.') || host.ends_with(".local") || host.eq_ignore_ascii_case("localhost") {
        return false;
    }
    host.parse::<std::net::IpAddr>().is_err()
}

#[cfg(target_os = "macos")]
fn encode_dns_a_query(host: &str, txid: u16) -> Option<Vec<u8>> {
    let mut buf = Vec::with_capacity(64);
    buf.extend_from_slice(&txid.to_be_bytes());
    buf.extend_from_slice(&[0x01, 0x00]); // RD=1 (standard recursive query)
    buf.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT=1
    buf.extend_from_slice(&0u16.to_be_bytes()); // ANCOUNT=0
    buf.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT=0
    buf.extend_from_slice(&0u16.to_be_bytes()); // ARCOUNT=0
    for label in host.trim_end_matches('.').split('.') {
        let bytes = label.as_bytes();
        if bytes.is_empty() || bytes.len() > 63 {
            return None;
        }
        buf.push(bytes.len() as u8);
        buf.extend_from_slice(bytes);
    }
    buf.push(0); // root label
    buf.extend_from_slice(&1u16.to_be_bytes()); // QTYPE=A
    buf.extend_from_slice(&1u16.to_be_bytes()); // QCLASS=IN
    Some(buf)
}

#[cfg(target_os = "macos")]
fn skip_dns_name(packet: &[u8], mut offset: usize) -> Option<usize> {
    let mut jumps = 0u8;
    while offset < packet.len() {
        let len = packet[offset];
        if len == 0 {
            return Some(offset + 1);
        }
        if len & 0xC0 == 0xC0 {
            return (offset + 2 <= packet.len()).then_some(offset + 2);
        }
        if len & 0xC0 != 0 || jumps > 32 {
            return None;
        }
        offset = offset.checked_add(1 + usize::from(len))?;
        jumps += 1;
    }
    None
}

#[cfg(target_os = "macos")]
fn parse_dns_a_response(
    packet: &[u8],
    txid: u16,
    port: u16,
) -> Option<Vec<nagoya::reactor::socket::Addr>> {
    if packet.len() < 12 {
        return None;
    }
    if u16::from_be_bytes([packet[0], packet[1]]) != txid {
        return None;
    }
    let flags = u16::from_be_bytes([packet[2], packet[3]]);
    // Must be a response (QR=1) with RCODE=0 (NoError) and not truncated (TC=0).
    if (flags & 0x8000) == 0 || (flags & 0x0200) != 0 || (flags & 0x000F) != 0 {
        return None;
    }
    let qdcount = u16::from_be_bytes([packet[4], packet[5]]);
    let ancount = u16::from_be_bytes([packet[6], packet[7]]);
    if ancount == 0 {
        return None;
    }
    let mut offset = 12usize;
    for _ in 0..qdcount {
        offset = skip_dns_name(packet, offset)?;
        offset = offset.checked_add(4)?;
        if offset > packet.len() {
            return None;
        }
    }
    let mut out = Vec::new();
    for _ in 0..ancount {
        offset = skip_dns_name(packet, offset)?;
        if offset + 10 > packet.len() {
            break;
        }
        let rtype = u16::from_be_bytes([packet[offset], packet[offset + 1]]);
        let rclass = u16::from_be_bytes([packet[offset + 2], packet[offset + 3]]);
        let rdlength = usize::from(u16::from_be_bytes([packet[offset + 8], packet[offset + 9]]));
        offset += 10;
        if offset + rdlength > packet.len() {
            break;
        }
        if rtype == 1 && rclass == 1 && rdlength == 4 {
            out.push(nagoya::reactor::socket::Addr::V4(
                [
                    packet[offset],
                    packet[offset + 1],
                    packet[offset + 2],
                    packet[offset + 3],
                ],
                port,
            ));
        }
        offset += rdlength;
    }
    (!out.is_empty()).then_some(out)
}

#[cfg(target_os = "macos")]
fn query_public_dns_udp(
    server: std::net::SocketAddr,
    host: &str,
    port: u16,
    txid: u16,
) -> Option<Vec<nagoya::reactor::socket::Addr>> {
    let query = encode_dns_a_query(host, txid)?;
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket
        .set_read_timeout(Some(std::time::Duration::from_millis(1200)))
        .ok()?;
    socket.send_to(&query, server).ok()?;
    let mut reply = [0u8; 512];
    let (len, from) = socket.recv_from(&mut reply).ok()?;
    if from != server {
        return None;
    }
    parse_dns_a_response(&reply[..len], txid, port)
}

#[cfg(target_os = "macos")]
fn resolve_macos_raced(
    host: &str,
    port: u16,
) -> Result<Vec<nagoya::reactor::socket::Addr>, Error> {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs};
    use std::sync::Condvar;

    let system_lookup = |h: &str, p: u16| -> Result<Vec<nagoya::reactor::socket::Addr>, Error> {
        match (h, p).to_socket_addrs() {
            Ok(addrs) => Ok(addrs
                .map(|sa| match sa {
                    SocketAddr::V4(v4) => {
                        nagoya::reactor::socket::Addr::V4(v4.ip().octets(), v4.port())
                    }
                    SocketAddr::V6(v6) => {
                        if v6.scope_id() != 0 {
                            nagoya::reactor::socket::Addr::V6Scoped(
                                v6.ip().octets(),
                                v6.port(),
                                v6.scope_id(),
                            )
                        } else {
                            nagoya::reactor::socket::Addr::V6(v6.ip().octets(), v6.port())
                        }
                    }
                })
                .collect()),
            Err(error) => Err(Error::Dns(error.to_string())),
        }
    };

    if !is_public_dns_candidate(host) {
        return system_lookup(host, port);
    }

    // Race system DNS against Cloudflare (1.1.1.1) and Google (8.8.8.8) public
    // anycast resolvers concurrently; first non-empty answer wins. Only public
    // IPs are contacted directly so macOS Local Network TCC is never triggered.
    struct RaceState {
        winner: Option<Vec<nagoya::reactor::socket::Addr>>,
        system_err: Option<Error>,
        finished: usize,
    }
    let state = Arc::new((
        Mutex::new(RaceState {
            winner: None,
            system_err: None,
            finished: 0,
        }),
        Condvar::new(),
    ));
    let total_racers = 3usize;
    static TXID: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0x4100);

    // Racer 1: macOS system resolver (instant when mDNSResponder cache is warm).
    {
        let state = Arc::clone(&state);
        let host = host.to_owned();
        std::thread::spawn(move || {
            let res = system_lookup(&host, port);
            let (lock, cv) = &*state;
            if let Ok(mut guard) = lock.lock() {
                match res {
                    Ok(addrs) if !addrs.is_empty() && guard.winner.is_none() => {
                        guard.winner = Some(addrs);
                    }
                    Err(err) => {
                        guard.system_err = Some(err);
                    }
                    _ => {}
                }
                guard.finished += 1;
                cv.notify_all();
            }
        });
    }

    // Racers 2 & 3: Public UDP DNS (1.1.1.1:53 and 8.8.8.8:53).
    for ip in [Ipv4Addr::new(1, 1, 1, 1), Ipv4Addr::new(8, 8, 8, 8)] {
        let state = Arc::clone(&state);
        let host = host.to_owned();
        let txid = TXID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        std::thread::spawn(move || {
            let server = SocketAddr::new(IpAddr::V4(ip), 53);
            let res = query_public_dns_udp(server, &host, port, txid);
            let (lock, cv) = &*state;
            if let Ok(mut guard) = lock.lock() {
                if let Some(addrs) = res
                    && !addrs.is_empty()
                    && guard.winner.is_none()
                {
                    guard.winner = Some(addrs);
                }
                guard.finished += 1;
                cv.notify_all();
            }
        });
    }

    let (lock, cv) = &*state;
    let mut guard = lock
        .lock()
        .map_err(|_| Error::Dns("dns race mutex poisoned".to_owned()))?;
    while guard.winner.is_none() && guard.finished < total_racers {
        guard = cv
            .wait(guard)
            .map_err(|_| Error::Dns("dns race condvar poisoned".to_owned()))?;
    }
    if let Some(addrs) = guard.winner.take() {
        Ok(addrs)
    } else if let Some(err) = guard.system_err.take() {
        Err(err)
    } else {
        Ok(Vec::new())
    }
}

pub(super) async fn resolve_addresses(
    origin: &Origin,
    initiator: &blitz_traits::net::Initiator,
) -> Result<Vec<nagoya::reactor::socket::Addr>, Error> {
    // An embedder-installed override answers before DNS and skips the
    // private-address check: the embedder chose this loopback target on purpose.
    if let Some(address) = connect_override(origin) {
        return Ok(vec![address]);
    }
    let key = (origin.host.clone(), origin.port);
    if let Some(addresses) = cached_answer(&key, DNS_FRESH) {
        validate_resolved_addresses(&addresses, initiator)?;
        return Ok(addresses);
    }
    // One lookup per host at a time: a page asks for many resources on one host at
    // once, and each used to miss the cache and send its own query. Later callers wait
    // for the first and take its cached answer.
    let gate = {
        static GATES: std::sync::OnceLock<
            Mutex<std::collections::HashMap<(String, u16), Arc<nagoya::sync::Semaphore>>>,
        > = std::sync::OnceLock::new();
        let mut gates = GATES
            .get_or_init(Default::default)
            .lock()
            .map_err(|_| Error::Dns("resolver gate poisoned".to_owned()))?;
        Arc::clone(
            gates
                .entry((origin.host.to_string(), origin.port))
                .or_insert_with(|| Arc::new(nagoya::sync::Semaphore::new(1))),
        )
    };
    let _permit = gate.acquire().await;
    if let Some(addresses) = cached_answer(&key, DNS_FRESH) {
        validate_resolved_addresses(&addresses, initiator)?;
        return Ok(addresses);
    }
    // A lookup lost to a dropped UDP answer fails the whole fetch (a page's script among
    // them), so a failed or empty answer is asked again a few times before giving up,
    // then falls back to the last good answer for this host.
    let dns_started = std::time::Instant::now();
    let mut attempt = 0;
    let addresses = loop {
        attempt += 1;
        let host = origin.host.clone();
        let port = origin.port;
        let result = nagoya::spawn(async move {
            #[cfg(target_os = "macos")]
            {
                resolve_macos_raced(&host, port)
            }
            #[cfg(not(target_os = "macos"))]
            {
                nagoya::net::resolve(&host, port).map_err(|error| Error::Dns(error.to_string()))
            }
        })
        .await
        .ok_or_else(|| Error::Dns("resolver task was cancelled".to_owned()))?;
        match result {
            // A and AAAA go out as separate datagrams, so losing one leaves half an
            // answer. With only the v6 half on a machine without a v6 route every
            // connect fails, and the cache would keep that for DNS_FRESH. A v6-only
            // answer is asked once more; a host that really has no A record keeps it.
            Ok(addresses)
                if attempt == 1
                    && !addresses.is_empty()
                    && !addresses.iter().any(|address| {
                        matches!(address, nagoya::reactor::socket::Addr::V4(..))
                    }) => {}
            Ok(addresses) if !addresses.is_empty() => break addresses,
            Ok(_) | Err(Error::Dns(_)) if attempt < DNS_ATTEMPTS => {
                // Concurrent lookups of one host can fail together; space the retries.
                nagoya::sleep(std::time::Duration::from_millis(150 * u64::from(attempt))).await;
            }
            Ok(_) | Err(Error::Dns(_)) if cached_answer(&key, DNS_STALE).is_some() => {
                break cached_answer(&key, DNS_STALE).unwrap_or_default();
            }
            other => break other?,
        }
    };
    info(format_args!(
        "net {}: dns {} ms ({} address(es), {attempt} attempt(s))",
        origin.host,
        dns_started.elapsed().as_millis(),
        addresses.len()
    ));
    if let Ok(mut cache) = dns_cache().lock() {
        cache.insert(key, (std::time::Instant::now(), addresses.clone()));
    }

    // Return the checked candidates to the transport, which dials these
    // socket addresses directly without resolving the hostname again.
    validate_resolved_addresses(&addresses, initiator)?;
    Ok(addresses)
}

fn validate_resolved_addresses(
    addresses: &[nagoya::reactor::socket::Addr],
    initiator: &blitz_traits::net::Initiator,
) -> Result<(), Error> {
    if addresses.is_empty() {
        return Err(Error::Dns("resolver returned no addresses".into()));
    }
    for address in addresses {
        use nagoya::reactor::socket::Addr;
        let ip = match address {
            Addr::V4(bytes, _) => std::net::IpAddr::from(*bytes),
            Addr::V6(bytes, _) | Addr::V6Scoped(bytes, _, _) => std::net::IpAddr::from(*bytes),
            Addr::Path(_) => return Err(Error::Blocked("resource-private-address".into())),
        };
        initiator.check_address(ip).map_err(Error::Blocked)?;
    }
    Ok(())
}

async fn connect(
    origin: &Origin,
    handle: &Handle,
    addresses: &[nagoya::reactor::socket::Addr],
) -> Result<TcpStream, Error> {
    let stats = update(&origin.host, |stats| stats.connections += 1);
    info(format_args!(
        "net {}: new connection #{} (tls {})",
        origin.host, stats.connections, origin.tls
    ));
    nagoya::net::connect_any(addresses, handle)
        .await
        .map_err(|error| {
            // No address took the connection, so the answer itself may be the fault
            // (half of it lost, or stale). Drop it so the next fetch asks again.
            if let Ok(mut cache) = dns_cache().lock() {
                cache.remove(&(origin.host.clone(), origin.port));
            }
            Error::Io(format!(
                "connect ({} address(es)): {error}",
                addresses.len()
            ))
        })
}

/// One TLS connection attempt, retaining the reason for any policy refusal.
async fn handshake(
    origin: &Origin,
    handle: &Handle,
    config: Arc<ClientConfig>,
    addresses: &[nagoya::reactor::socket::Addr],
) -> Result<Box<TlsSession<TcpStream>>, Error> {
    let connect_started = std::time::Instant::now();
    let stream = connect(origin, handle, addresses).await?;
    let connect_ms = connect_started.elapsed().as_millis();
    let name = ServerName::try_from(origin.host.to_string())
        .map_err(|_| Error::InvalidRequest("invalid TLS server name"))?;
    let session =
        ClientConnection::new(config, name).map_err(|error| Error::Tls(error.to_string()))?;
    let mut tls = TlsSession::client(stream, session);
    let tls_started = std::time::Instant::now();
    if let Err(errno) = tls.handshake().await {
        return Err(handshake_failure(tls.tls_error(), errno));
    }
    info(format_args!(
        "net {}: connect {connect_ms} ms, tls {} ms",
        origin.host,
        tls_started.elapsed().as_millis()
    ));
    if tls
        .alpn_protocol()
        .is_some_and(|protocol| protocol != b"http/1.1" && protocol != b"h2")
    {
        return Err(Error::Tls(
            "peer negotiated an unsupported ALPN protocol".to_owned(),
        ));
    }
    #[cfg(all(feature = "sandbox2-witness", debug_assertions))]
    if std::env::var("SANDBOX2_TLS_DEFECT").ok().as_deref() == Some("chacha-load") {
        // Plant the acceptance defect after a real successful handshake.
        return Err(Error::TlsPolicy(TlsPolicyError::CipherSuite));
    }
    Ok(Box::new(tls))
}

/// Preserve the observed reason without probing a second, weaker connection.
///
/// An alert 40 or 71 does not say whether the server needs RSA, AES, or some
/// other algorithm. Report the rejected profile without inventing that fact.
fn handshake_failure(
    error: Option<&nago_rustls::rustls::Error>,
    errno: impl std::fmt::Display,
) -> Error {
    use nago_rustls::rustls::Error as TlsError;
    use nago_rustls::rustls::{
        AlertDescription, CertificateError, PeerIncompatible, PeerMisbehaved,
    };

    let reason = match error {
        Some(error) if policy::is_rsa_refusal(error) => TlsPolicyError::RsaCertificateChain,
        Some(error) if policy::is_key_type_refusal(error) => TlsPolicyError::CertificateKey,
        Some(TlsError::InvalidCertificate(
            CertificateError::UnsupportedSignatureAlgorithmContext { .. }
            | CertificateError::UnsupportedSignatureAlgorithmForPublicKeyContext { .. },
        )) => TlsPolicyError::CertificateSignature,
        Some(TlsError::PeerMisbehaved(PeerMisbehaved::SelectedUnofferedCipherSuite)) => {
            TlsPolicyError::CipherSuite
        }
        Some(TlsError::PeerMisbehaved(
            PeerMisbehaved::SignedHandshakeWithUnadvertisedSigScheme,
        ))
        | Some(TlsError::PeerIncompatible(PeerIncompatible::NoSignatureSchemesInCommon)) => {
            TlsPolicyError::HandshakeSignature
        }
        Some(TlsError::AlertReceived(AlertDescription::HandshakeFailure)) => {
            TlsPolicyError::PeerRejectedAlgorithms { alert: 40 }
        }
        Some(TlsError::AlertReceived(AlertDescription::InsufficientSecurity)) => {
            TlsPolicyError::PeerRejectedAlgorithms { alert: 71 }
        }
        Some(error) if policy::ct::is_not_logged(error) => {
            return Error::Tls("certificate not publicly logged".to_owned());
        }
        Some(error) => return Error::Tls(format!("handshake: {error}")),
        None => return Error::Tls(format!("handshake: {errno}")),
    };
    Error::TlsPolicy(reason)
}

pub(super) enum Transport {
    Plain(TcpStream),
    Tls(Box<TlsSession<TcpStream>>),
}

impl Transport {
    pub async fn read_into(&mut self, buffer: &mut BytesMut) -> Result<usize, Error> {
        let start = buffer.len();
        buffer.resize(start + READ_CHUNK, 0);
        let result = match self {
            Self::Plain(stream) => stream.read(&mut buffer[start..]).await,
            Self::Tls(stream) => stream.read(&mut buffer[start..]).await,
        };
        match result {
            Ok(read) => {
                buffer.truncate(start + read);
                Ok(read)
            }
            Err(error) => {
                buffer.truncate(start);
                Err(Error::Io(error.to_string()))
            }
        }
    }

    pub async fn write_all(&mut self, bytes: &[u8]) -> Result<(), Error> {
        match self {
            Self::Plain(stream) => stream
                .write_all(bytes)
                .await
                .map_err(|error| Error::Write(error.to_string())),
            Self::Tls(stream) => stream
                .write_all(bytes)
                .await
                .map_err(|error| Error::Write(error.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use blitz_traits::net::{Initiator, ResourcePolicy, Url};
    use nagoya::reactor::socket::Addr;
    use rustls::{CipherSuite, SignatureScheme, server::Acceptor};
    use std::net::IpAddr;

    #[test]
    fn client_hello_offers_only_ecc_authentication_and_chacha() {
        let roots = RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        let config = build_config(roots).unwrap();
        let name = ServerName::try_from("example.com").unwrap();
        let mut client = ClientConnection::new(config, name).unwrap();
        let mut wire = Vec::new();
        client.write_tls(&mut wire).unwrap();
        let mut acceptor = Acceptor::default();
        acceptor.read_tls(&mut wire.as_slice()).unwrap();
        let accepted = acceptor.accept().unwrap().expect("complete ClientHello");
        let hello = accepted.client_hello();

        let suites: Vec<_> = hello
            .cipher_suites()
            .iter()
            .copied()
            .filter(|suite| *suite != CipherSuite::TLS_EMPTY_RENEGOTIATION_INFO_SCSV)
            .collect();
        assert_eq!(
            suites,
            [
                CipherSuite::TLS13_CHACHA20_POLY1305_SHA256,
                CipherSuite::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256,
            ],
        );
        assert_eq!(
            hello.signature_schemes(),
            [
                SignatureScheme::ECDSA_NISTP256_SHA256,
                SignatureScheme::ECDSA_NISTP384_SHA384,
                SignatureScheme::ED25519,
            ],
        );
    }

    #[test]
    fn public_https_dial_requires_every_candidate_to_be_public() {
        let resources = Arc::new(ResourcePolicy::default());
        let url = Url::parse("https://supplier.example/").unwrap();
        let scope = resources.public_https_document(url, &Initiator::Unknown, &[]);
        let address = |value: &str| match value.parse::<IpAddr>().unwrap() {
            IpAddr::V4(ip) => Addr::V4(ip.octets(), 443),
            IpAddr::V6(ip) => Addr::V6(ip.octets(), 443),
        };
        let public = address("8.8.8.8");
        assert!(validate_resolved_addresses(&[], &scope).is_err());
        assert!(validate_resolved_addresses(&[public, address("2606:4700::1")], &scope).is_ok());
        for denied in [
            "10.0.0.1",
            "100.64.0.1",
            "169.254.169.254",
            "192.0.2.1",
            "::ffff:127.0.0.1",
            "::ffff:192.0.2.1",
            "fd00::1",
            "2001:db8::1",
            "2002:0808:0808::1",
            "64:ff9b::808:808",
            "3fff::1",
        ] {
            assert!(
                matches!(
                    validate_resolved_addresses(&[public, address(denied)], &scope),
                    Err(Error::Blocked(_))
                ),
                "accepted {denied}"
            );
        }
    }
}
