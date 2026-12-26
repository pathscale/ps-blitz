//! One ChaCha20-Poly1305 offer and ECC-only authentication for HTTPS and WSS.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

#[cfg(not(feature = "rsa-verify"))]
use ps_rustcrypto::policy::EccOnlyVerifier;
#[cfg(not(feature = "rsa-verify"))]
use ps_rustcrypto::policy::ct::CtVerifier;
#[cfg(not(feature = "rsa-verify"))]
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{RootCertStore, crypto::CryptoProvider};

const CERT_CACHE_MAX_ENTRIES: usize = 256;
const CERT_CACHE_TTL: Duration = Duration::from_secs(10 * 60);

#[derive(Clone, Eq, PartialEq, Hash)]
struct CertCacheKey {
    server_name: String,
    end_entity: Vec<u8>,
    intermediates: Vec<Vec<u8>>,
}

impl CertCacheKey {
    fn new(
        server_name: &ServerName<'_>,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
    ) -> Self {
        Self {
            server_name: server_name.to_str().into_owned(),
            end_entity: end_entity.as_ref().to_vec(),
            intermediates: intermediates.iter().map(|c| c.as_ref().to_vec()).collect(),
        }
    }
}

#[derive(Default)]
struct CertCache {
    entries: HashMap<CertCacheKey, Instant>,
    order: VecDeque<CertCacheKey>,
}

pub struct CachedServerCertVerifier {
    inner: Arc<dyn ServerCertVerifier>,
    cache: Mutex<CertCache>,
}

impl CachedServerCertVerifier {
    pub fn new(inner: Arc<dyn ServerCertVerifier>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            cache: Mutex::new(CertCache::default()),
        })
    }
}

impl fmt::Debug for CachedServerCertVerifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CachedServerCertVerifier")
            .field("inner", &self.inner)
            .finish()
    }
}

impl ServerCertVerifier for CachedServerCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let key = CertCacheKey::new(server_name, end_entity, intermediates);
        if let Ok(cache) = self.cache.lock()
            && let Some(verified_at) = cache.entries.get(&key)
            && verified_at.elapsed() < CERT_CACHE_TTL
        {
            return Ok(ServerCertVerified::assertion());
        }

        let verified = self.inner.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        )?;

        if let Ok(mut cache) = self.cache.lock() {
            let now_instant = Instant::now();
            if cache.entries.len() >= CERT_CACHE_MAX_ENTRIES {
                cache
                    .entries
                    .retain(|_, ts| now_instant.saturating_duration_since(*ts) < CERT_CACHE_TTL);
                while cache.entries.len() >= CERT_CACHE_MAX_ENTRIES {
                    if let Some(oldest) = cache.order.pop_front() {
                        cache.entries.remove(&oldest);
                    } else {
                        break;
                    }
                }
            }
            if cache.entries.insert(key.clone(), now_instant).is_none() {
                cache.order.push_back(key);
            }
        }

        Ok(verified)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

#[cfg(not(feature = "rsa-verify"))]
pub fn chacha_provider() -> Arc<CryptoProvider> {
    static PROVIDER: OnceLock<Arc<CryptoProvider>> = OnceLock::new();
    Arc::clone(PROVIDER.get_or_init(|| {
        let mut provider = ps_rustcrypto::provider();
        provider.cipher_suites = vec![
            ps_rustcrypto::TLS13_CHACHA20_POLY1305_SHA256,
            ps_rustcrypto::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256,
        ];
        Arc::new(provider)
    }))
}

/// The rsa-verify profile: ChaCha20-Poly1305 only, with RSA-PSS handshake
/// signatures and RSA certificate signatures verified.
#[cfg(all(feature = "rsa-verify", not(feature = "legacy-bullshit")))]
pub fn chacha_provider() -> Arc<CryptoProvider> {
    static PROVIDER: OnceLock<Arc<CryptoProvider>> = OnceLock::new();
    Arc::clone(PROVIDER.get_or_init(|| {
        let mut provider = ps_rustcrypto::provider_with_rsa_pss();
        provider.cipher_suites = vec![
            ps_rustcrypto::TLS13_CHACHA20_POLY1305_SHA256,
            ps_rustcrypto::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256,
        ];
        Arc::new(provider)
    }))
}

/// The legacy-bullshit profile: ChaCha20-Poly1305 first, then
/// TLS_AES_128_GCM_SHA256, with RSA-PSS handshake signatures and RSA
/// certificate signatures verified.
#[cfg(feature = "legacy-bullshit")]
pub fn chacha_provider() -> Arc<CryptoProvider> {
    static AES_128_GCM: rustls::Tls13CipherSuite =
        legacy_bullshit::tls13::rustls_suite_from_chacha20(ps_rustcrypto::TLS13_CHACHA20_POLY1305_SHA256);
    static PROVIDER: OnceLock<Arc<CryptoProvider>> = OnceLock::new();
    Arc::clone(PROVIDER.get_or_init(|| {
        let mut provider = ps_rustcrypto::provider_with_rsa_pss();
        provider.cipher_suites = vec![
            ps_rustcrypto::TLS13_CHACHA20_POLY1305_SHA256,
            rustls::SupportedCipherSuite::Tls13(&AES_128_GCM),
            ps_rustcrypto::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256,
        ];
        Arc::new(provider)
    }))
}

/// Normal path/hostname/time validation with CT on public trust anchors.
#[cfg(not(feature = "rsa-verify"))]
pub fn certificate_verifier(
    roots: RootCertStore,
    public: RootCertStore,
) -> Result<Arc<dyn ServerCertVerifier>, String> {
    let inner = EccOnlyVerifier::new(roots).map_err(|error| error.to_string())?;
    let verifier = if public.is_empty() {
        CtVerifier::without_public_roots(inner)
    } else {
        // CT checks this subset only after the ECC-only verifier accepts the chain.
        // The base provider cannot validate a chain under an RSA public anchor.
        let public = WebPkiServerVerifier::builder_with_provider(Arc::new(public), chacha_provider())
            .build()
            .map_err(|error| error.to_string())?;
        CtVerifier::public_only(inner, public)
    };
    Ok(CachedServerCertVerifier::new(verifier))
}

/// The rsa-verify profile: every native anchor, RSA chains included,
/// with CT on public trust anchors.
#[cfg(feature = "rsa-verify")]
pub fn certificate_verifier(
    roots: RootCertStore,
    public: RootCertStore,
) -> Result<Arc<dyn ServerCertVerifier>, String> {
    let verifier = ps_rustcrypto::fallback::rsa_fallback_ct_verifier(roots, public)
        .map_err(|error| error.to_string())?;
    Ok(CachedServerCertVerifier::new(verifier))
}

/// Load trusted platform configuration before the process loses file rights.
pub fn prepare_native_tls() -> Result<(), String> {
    super::h1::prepare_native_tls()
}

#[cfg(all(feature = "sandbox2-witness", debug_assertions))]
pub(super) fn add_witness_roots(roots: &mut RootCertStore) -> Result<(), String> {
    use rustls::pki_types::{CertificateDer, pem::PemObject};
    if let Some(path) = std::env::var_os("SANDBOX2_TLS_CA_FILE") {
        for certificate in CertificateDer::pem_file_iter(path).map_err(|error| error.to_string())? {
            roots
                .add(certificate.map_err(|error| error.to_string())?)
                .map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}
