use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;
use std::sync::Arc;

use rustls::ServerConfig;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use sha2::{Digest, Sha256};

use crate::Error;
use crate::config::TlsSource;

const CERT_FILE: &str = "tls-cert.pem";
const KEY_FILE: &str = "tls-key.pem";
const META_FILE: &str = "tls-cert.json";
const CA_CERT_FILE: &str = "tls-ca-cert.pem";
const CA_KEY_FILE: &str = "tls-ca-key.pem";
const CA_META_FILE: &str = "tls-ca.json";
/// Apple devices refuse a server certificate that lives longer than this in total, also one from a
/// CA the user installed.
const MAX_LIFETIME: time::Duration = time::Duration::days(825);
/// How far a new server certificate's start is set back, for devices whose clock is behind.
const BACKDATE: time::Duration = time::Duration::days(1);
/// From now; with [`BACKDATE`] this stays under [`MAX_LIFETIME`].
const VALIDITY: time::Duration = time::Duration::days(820);
const CA_VALIDITY: time::Duration = time::Duration::days(3650);
/// The CA is replaced when it has less than this left, so it outlives every certificate it issues.
/// Raising it would replace CAs that devices already trust.
const CA_RENEW_BEFORE: time::Duration = time::Duration::days(825);
const RENEW_BEFORE: time::Duration = time::Duration::days(30);
/// LAN addresses in one certificate, those of now and earlier ones together.
const MAX_LAN_IPS: usize = 16;

pub struct LoadedTls {
    pub config: Arc<ServerConfig>,
    /// The certificate in use.
    pub certs: Arc<CertStore>,
}

pub fn load(source: &TlsSource, data_dir: &Path) -> Result<LoadedTls, Error> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let store = |(cert, key): (Vec<u8>, Vec<u8>)| CertStore::new(&provider, &cert, &key);
    let certs = match source {
        TlsSource::Files { cert, key } => store((std::fs::read(cert)?, std::fs::read(key)?))?,
        TlsSource::SelfSigned { hostnames, lan_ips } => {
            let ca = local_ca(data_dir)?;
            let mut certs = store(leaf(data_dir, hostnames, lan_ips, &ca)?)?;
            certs.current.info.self_signed = true;
            certs.ca = Some(ca.der);
            certs
        }
    };
    let certs = Arc::new(certs);
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| Error::Tls(e.to_string()))?
        .with_no_client_auth()
        .with_cert_resolver(certs.clone());
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(LoadedTls {
        config: Arc::new(config),
        certs,
    })
}

/// The certificate the server presents.
#[derive(Debug)]
pub struct CertStore {
    current: Current,
    /// The host's own CA certificate (DER), when it issued the server certificate.
    ca: Option<Vec<u8>>,
}

#[derive(Debug)]
struct Current {
    key: Arc<CertifiedKey>,
    info: CertInfo,
}

/// What the host shows about a certificate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CertInfo {
    /// SHA-256 of the leaf certificate, colon-separated hex, as browsers show it.
    pub fingerprint: String,
    /// Validity, in Unix seconds.
    pub not_before: i64,
    pub not_after: i64,
    /// Issued by the host itself: browsers warn until its CA is trusted.
    pub self_signed: bool,
}

impl CertStore {
    fn new(provider: &CryptoProvider, cert_pem: &[u8], key_pem: &[u8]) -> Result<Self, Error> {
        Ok(Self {
            current: parse(provider, cert_pem, key_pem)?,
            ca: None,
        })
    }

    pub fn info(&self) -> CertInfo {
        self.current.info.clone()
    }

    /// The host CA certificate in DER, for devices to install and trust.
    pub fn ca_der(&self) -> Option<&[u8]> {
        self.ca.as_deref()
    }
}

impl ResolvesServerCert for CertStore {
    fn resolve(&self, _hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(self.current.key.clone())
    }
}

fn parse(provider: &CryptoProvider, cert_pem: &[u8], key_pem: &[u8]) -> Result<Current, Error> {
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(cert_pem)
        .collect::<Result<_, _>>()
        .map_err(|e| Error::Tls(format!("certificate: {e}")))?;
    let leaf = certs
        .first()
        .ok_or_else(|| Error::Tls("no certificate in PEM".into()))?;
    let info = cert_info(leaf)?;
    let key =
        PrivateKeyDer::from_pem_slice(key_pem).map_err(|e| Error::Tls(format!("key: {e}")))?;
    let key = provider
        .key_provider
        .load_private_key(key)
        .map_err(|e| Error::Tls(format!("key: {e}")))?;
    let key = CertifiedKey::new(certs, key);
    key.keys_match()
        .map_err(|e| Error::Tls(format!("the key is not the certificate's: {e}")))?;
    Ok(Current {
        key: Arc::new(key),
        info,
    })
}

pub(crate) fn cert_info(leaf: &CertificateDer<'_>) -> Result<CertInfo, Error> {
    let (_, cert) = x509_parser::parse_x509_certificate(leaf.as_ref())
        .map_err(|e| Error::Tls(format!("certificate: {e}")))?;
    let validity = cert.validity();
    Ok(CertInfo {
        fingerprint: fingerprint(leaf),
        not_before: validity.not_before.timestamp(),
        not_after: validity.not_after.timestamp(),
        self_signed: cert.issuer() == cert.subject(),
    })
}

/// The host's certificate authority, created once and kept across server certificate renewals.
struct LocalCa {
    params: rcgen::CertificateParams,
    key: rcgen::KeyPair,
    pem: String,
    der: Vec<u8>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct CaMeta {
    name: String,
    not_before: i64,
    not_after: i64,
}

fn ca_params(meta: &CaMeta) -> Result<rcgen::CertificateParams, Error> {
    let mut params = rcgen::CertificateParams::default();
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, meta.name.clone());
    params
        .distinguished_name
        .push(rcgen::DnType::OrganizationName, "web-stream");
    params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Constrained(0));
    params.key_usages = vec![
        rcgen::KeyUsagePurpose::KeyCertSign,
        rcgen::KeyUsagePurpose::CrlSign,
        rcgen::KeyUsagePurpose::DigitalSignature,
    ];
    params.not_before = time::OffsetDateTime::from_unix_timestamp(meta.not_before)
        .map_err(|e| Error::Tls(e.to_string()))?;
    params.not_after = time::OffsetDateTime::from_unix_timestamp(meta.not_after)
        .map_err(|e| Error::Tls(e.to_string()))?;
    Ok(params)
}

/// Loads the host CA, or creates it on first run or near its expiry.
fn local_ca(data_dir: &Path) -> Result<LocalCa, Error> {
    let cert_path = data_dir.join(CA_CERT_FILE);
    let key_path = data_dir.join(CA_KEY_FILE);
    let meta_path = data_dir.join(CA_META_FILE);
    let now = time::OffsetDateTime::now_utc();
    let stored: Option<CaMeta> = std::fs::read(&meta_path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok());
    if let Some(meta) = stored.filter(|m| m.not_after > (now + CA_RENEW_BEFORE).unix_timestamp()) {
        if let (Ok(pem), Ok(key)) = (
            std::fs::read_to_string(&cert_path),
            std::fs::read_to_string(&key_path),
        ) {
            let key = rcgen::KeyPair::from_pem(&key).map_err(|e| Error::Tls(e.to_string()))?;
            let der = CertificateDer::from_pem_slice(pem.as_bytes())
                .map_err(|e| Error::Tls(format!("CA certificate: {e}")))?
                .to_vec();
            return Ok(LocalCa {
                params: ca_params(&meta)?,
                key,
                pem,
                der,
            });
        }
    }

    let mut id = [0u8; 4];
    getrandom::fill(&mut id).map_err(|e| Error::Tls(e.to_string()))?;
    let meta = CaMeta {
        name: format!(
            "web-stream host CA {}",
            id.iter().map(|b| format!("{b:02X}")).collect::<String>()
        ),
        not_before: (now - time::Duration::days(1)).unix_timestamp(),
        not_after: (now + CA_VALIDITY).unix_timestamp(),
    };
    let params = ca_params(&meta)?;
    let key = rcgen::KeyPair::generate().map_err(|e| Error::Tls(e.to_string()))?;
    let cert = params
        .self_signed(&key)
        .map_err(|e| Error::Tls(e.to_string()))?;
    let pem = cert.pem();
    std::fs::create_dir_all(data_dir)?;
    crate::store::write_private(&key_path, key.serialize_pem().as_bytes())?;
    std::fs::write(&cert_path, pem.as_bytes())?;
    std::fs::write(
        &meta_path,
        serde_json::to_vec(&meta).expect("meta serializes"),
    )?;
    let _ = std::fs::remove_file(data_dir.join(META_FILE));
    tracing::info!("generated a new host certificate authority");
    Ok(LocalCa {
        params,
        key,
        pem,
        der: cert.der().to_vec(),
    })
}

/// Adds the private IPv4 addresses in `ips` to `names`, up to [`MAX_LAN_IPS`] in the whole list.
/// Anyone who can open the port can read the certificate, so public addresses stay out of it.
fn add_lan_ips(names: &mut Vec<String>, ips: impl IntoIterator<Item = Ipv4Addr>) {
    let private = |n: &String| n.parse().is_ok_and(|ip: Ipv4Addr| ip.is_private());
    let mut count = names.iter().filter(|n| private(n)).count();
    for ip in ips.into_iter().filter(Ipv4Addr::is_private) {
        let name = ip.to_string();
        if count < MAX_LAN_IPS && !names.contains(&name) {
            names.push(name);
            count += 1;
        }
    }
}

/// How long the first certificate in `pem` is valid in total. None if it can't be read.
fn lifetime(pem: &[u8]) -> Option<time::Duration> {
    let cert = CertificateDer::from_pem_slice(pem).ok()?;
    let info = cert_info(&cert).ok()?;
    Some(time::Duration::seconds(info.not_after - info.not_before))
}

/// The server certificate and its chain, issued by the host CA.
///
/// The stored one stays while it covers every name needed now. Each reissue makes browsers that
/// accepted the certificate by hand warn again, so an address that is missing (a service that
/// starts before the network is up, a laptop away from home) is no reason for one, and a reissue
/// keeps the addresses listed before.
fn leaf(
    data_dir: &Path,
    hostnames: &[String],
    lan_ips: &[IpAddr],
    ca: &LocalCa,
) -> Result<(Vec<u8>, Vec<u8>), Error> {
    let cert_path = data_dir.join(CERT_FILE);
    let key_path = data_dir.join(KEY_FILE);
    let meta_path = data_dir.join(META_FILE);
    let mut names = vec!["localhost".to_string(), "127.0.0.1".to_string()];
    names.extend(hostnames.iter().cloned());
    add_lan_ips(
        &mut names,
        lan_ips.iter().filter_map(|ip| match ip {
            IpAddr::V4(v4) => Some(*v4),
            IpAddr::V6(_) => None,
        }),
    );
    let now = time::OffsetDateTime::now_utc();

    let stored: Option<CertMeta> = std::fs::read(&meta_path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok());
    let current = stored.as_ref().is_some_and(|m| {
        names.iter().all(|n| m.names.contains(n))
            && m.not_after > (now + RENEW_BEFORE).unix_timestamp()
            && m.ca.as_deref() == Some(ca.pem.as_str())
    });
    if current && cert_path.exists() && key_path.exists() {
        let cert = std::fs::read(&cert_path)?;
        // Versions before this limit issued certificates for 826 days.
        if lifetime(&cert).is_none_or(|l| l <= MAX_LIFETIME) {
            return Ok((cert, std::fs::read(key_path)?));
        }
    }
    if let Some(m) = &stored {
        add_lan_ips(&mut names, m.names.iter().filter_map(|n| n.parse().ok()));
    }

    let mut params =
        rcgen::CertificateParams::new(names.clone()).map_err(|e| Error::Tls(e.to_string()))?;
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "web-stream host");
    params.not_before = now - BACKDATE;
    params.not_after = now + VALIDITY;
    params.is_ca = rcgen::IsCa::ExplicitNoCa;
    params.key_usages = vec![
        rcgen::KeyUsagePurpose::DigitalSignature,
        rcgen::KeyUsagePurpose::KeyEncipherment,
    ];
    params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
    params.use_authority_key_identifier_extension = true;
    let key = rcgen::KeyPair::generate().map_err(|e| Error::Tls(e.to_string()))?;
    let issuer = rcgen::Issuer::from_params(&ca.params, &ca.key);
    let cert = params
        .signed_by(&key, &issuer)
        .map_err(|e| Error::Tls(e.to_string()))?;
    let chain = format!("{}{}", cert.pem(), ca.pem);
    let key = key.serialize_pem();
    std::fs::create_dir_all(data_dir)?;
    crate::store::write_private(&key_path, key.as_bytes())?;
    std::fs::write(&cert_path, chain.as_bytes())?;
    let meta = CertMeta {
        names,
        not_after: params.not_after.unix_timestamp(),
        ca: Some(ca.pem.clone()),
    };
    std::fs::write(
        &meta_path,
        serde_json::to_vec(&meta).expect("meta serializes"),
    )?;
    tracing::info!("issued a new TLS certificate");
    Ok((chain.into_bytes(), key.into_bytes()))
}

#[derive(serde::Serialize, serde::Deserialize)]
struct CertMeta {
    names: Vec<String>,
    not_after: i64,
    /// The CA certificate (PEM) that issued it.
    #[serde(default)]
    ca: Option<String>,
}

/// Names a host by its CA certificate (DER): the start of the SHA-256, in hex. The CA outlives
/// restarts, new addresses and new server certificates, so the id does too.
pub(crate) fn host_id(ca_der: &[u8]) -> String {
    Sha256::digest(ca_der)[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub(crate) fn fingerprint(cert: &CertificateDer<'_>) -> String {
    let digest = Sha256::digest(cert.as_ref());
    digest
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn self_signed_is_stable_across_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let source = TlsSource::SelfSigned {
            hostnames: vec!["192.168.1.20".into()],
            lan_ips: Vec::new(),
        };
        let first = load(&source, dir.path()).unwrap().certs.info();
        let second = load(&source, dir.path()).unwrap().certs.info();
        assert_eq!(first.fingerprint, second.fingerprint);
        assert_eq!(first.fingerprint.len(), 32 * 3 - 1);
        assert!(first.self_signed);

        let ca = load(&source, dir.path())
            .unwrap()
            .certs
            .ca_der()
            .unwrap()
            .to_vec();
        let renamed = TlsSource::SelfSigned {
            hostnames: vec!["host.example".into()],
            lan_ips: Vec::new(),
        };
        let reissued = load(&renamed, dir.path()).unwrap();
        assert_ne!(reissued.certs.info().fingerprint, first.fingerprint);
        assert_eq!(reissued.certs.ca_der().unwrap(), &ca[..]);
    }

    #[test]
    fn server_certificate_is_issued_by_the_host_ca() {
        let dir = tempfile::tempdir().unwrap();
        let source = TlsSource::SelfSigned {
            hostnames: vec!["192.168.1.20".into()],
            lan_ips: vec!["10.0.0.7".parse().unwrap()],
        };
        let loaded = load(&source, dir.path()).unwrap();
        let chain = std::fs::read(dir.path().join(CERT_FILE)).unwrap();
        let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(&chain)
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(certs.len(), 2);
        assert_eq!(certs[1].as_ref(), loaded.certs.ca_der().unwrap());
        let (_, leaf) = x509_parser::parse_x509_certificate(certs[0].as_ref()).unwrap();
        let (_, ca) = x509_parser::parse_x509_certificate(certs[1].as_ref()).unwrap();
        assert_eq!(leaf.issuer(), ca.subject());
        assert!(ca.is_ca());
        assert!(!leaf.is_ca());
        let eku = leaf.extended_key_usage().unwrap().unwrap();
        assert!(eku.value.server_auth);
        let mut roots = rustls::RootCertStore::empty();
        roots.add(certs[1].clone()).unwrap();
        let verifier = rustls::client::WebPkiServerVerifier::builder_with_provider(
            Arc::new(roots),
            Arc::new(rustls::crypto::ring::default_provider()),
        )
        .build()
        .unwrap();
        use rustls::client::danger::ServerCertVerifier;
        let verify = |name: &str| {
            let name = rustls::pki_types::ServerName::try_from(name.to_string()).unwrap();
            let now = rustls::pki_types::UnixTime::now();
            verifier.verify_server_cert(&certs[0], &[], &name, &[], now)
        };
        for name in ["localhost", "127.0.0.1", "192.168.1.20", "10.0.0.7"] {
            verify(name).unwrap_or_else(|e| panic!("{name}: {e}"));
        }
        assert!(verify("10.0.0.8").is_err());
    }

    /// Loads as a host with these names and addresses does, and returns what it presents.
    fn start(dir: &Path, hostnames: &[&str], lan_ips: &[&str]) -> Arc<CertStore> {
        let source = TlsSource::SelfSigned {
            hostnames: hostnames.iter().map(|h| h.to_string()).collect(),
            lan_ips: lan_ips.iter().map(|ip| ip.parse().unwrap()).collect(),
        };
        load(&source, dir).unwrap().certs
    }

    /// The names in the certificate itself, after localhost and 127.0.0.1.
    fn names(certs: &CertStore) -> Vec<String> {
        let (_, leaf) = x509_parser::parse_x509_certificate(&certs.current.key.cert[0]).unwrap();
        let san = leaf.subject_alternative_name().unwrap().unwrap();
        let names: Vec<String> = san
            .value
            .general_names
            .iter()
            .map(|n| match n {
                x509_parser::extensions::GeneralName::DNSName(name) => name.to_string(),
                x509_parser::extensions::GeneralName::IPAddress(ip) => {
                    Ipv4Addr::from(<[u8; 4]>::try_from(*ip).unwrap()).to_string()
                }
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(names[..2], ["localhost", "127.0.0.1"]);
        names[2..].to_vec()
    }

    #[test]
    fn the_host_id_outlives_server_certificates_and_differs_between_hosts() {
        let dir = tempfile::tempdir().unwrap();
        let id = |certs: &CertStore| host_id(certs.ca_der().unwrap());
        let first = start(dir.path(), &[], &[]);
        assert_eq!(id(&first).len(), 32);
        let ca = first.ca_der().unwrap();
        let whole = fingerprint(&CertificateDer::from(ca)).replace(':', "");
        assert_eq!(id(&first), whole[..32].to_lowercase());

        assert_eq!(id(&start(dir.path(), &[], &[])), id(&first));
        let renamed = start(dir.path(), &["host.example"], &["192.168.1.20"]);
        assert_ne!(renamed.info().fingerprint, first.info().fingerprint);
        assert_eq!(id(&renamed), id(&first));

        let other = tempfile::tempdir().unwrap();
        assert_ne!(id(&start(other.path(), &[], &[])), id(&first));
    }

    #[test]
    fn a_new_certificate_is_short_enough_for_apple_devices() {
        let dir = tempfile::tempdir().unwrap();
        start(dir.path(), &[], &[]);
        let days = lifetime(&std::fs::read(dir.path().join(CERT_FILE)).unwrap())
            .unwrap()
            .whole_days();
        assert_eq!(days, 821);
    }

    #[test]
    fn a_certificate_from_before_the_limit_is_reissued_once_by_the_same_ca() {
        let dir = tempfile::tempdir().unwrap();
        let ca = start(dir.path(), &[], &[]).ca_der().unwrap().to_vec();
        // As earlier versions issued it: 826 days in total.
        let issuer = local_ca(dir.path()).unwrap();
        let now = time::OffsetDateTime::now_utc();
        let names = vec!["localhost".to_string(), "127.0.0.1".to_string()];
        let mut params = rcgen::CertificateParams::new(names.clone()).unwrap();
        params.not_before = now - time::Duration::days(1);
        params.not_after = now + time::Duration::days(825);
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = params
            .signed_by(
                &key,
                &rcgen::Issuer::from_params(&issuer.params, &issuer.key),
            )
            .unwrap();
        let old = fingerprint(cert.der());
        let meta = CertMeta {
            names,
            not_after: params.not_after.unix_timestamp(),
            ca: Some(issuer.pem.clone()),
        };
        let write = |file: &str, bytes: &[u8]| std::fs::write(dir.path().join(file), bytes);
        write(
            CERT_FILE,
            format!("{}{}", cert.pem(), issuer.pem).as_bytes(),
        )
        .unwrap();
        write(KEY_FILE, key.serialize_pem().as_bytes()).unwrap();
        write(META_FILE, &serde_json::to_vec(&meta).unwrap()).unwrap();
        write("devices.json", b"paired").unwrap();

        let reissued = start(dir.path(), &[], &[]);
        assert_ne!(reissued.info().fingerprint, old);
        assert_eq!(reissued.ca_der().unwrap(), &ca[..]);
        assert_eq!(
            std::fs::read(dir.path().join("devices.json")).unwrap(),
            b"paired"
        );
        assert_eq!(start(dir.path(), &[], &[]).info(), reissued.info());
    }

    #[test]
    fn only_a_new_lan_address_reissues_and_earlier_ones_stay() {
        let dir = tempfile::tempdir().unwrap();
        let home = start(dir.path(), &[], &["192.168.1.20", "10.0.0.7"]);
        assert_eq!(names(&home), ["192.168.1.20", "10.0.0.7"]);
        for fewer in [&["10.0.0.7"][..], &[], &["10.0.0.7", "192.168.1.20"]] {
            assert_eq!(start(dir.path(), &[], fewer).info(), home.info());
        }

        let away = start(dir.path(), &[], &["172.16.0.9"]);
        assert_ne!(away.info().fingerprint, home.info().fingerprint);
        assert_eq!(away.ca_der(), home.ca_der());
        assert_eq!(names(&away), ["172.16.0.9", "192.168.1.20", "10.0.0.7"]);
        let back = start(dir.path(), &[], &["192.168.1.20"]);
        assert_eq!(back.info(), away.info());
    }

    #[test]
    fn a_host_name_no_longer_configured_goes_with_the_next_reissue() {
        let dir = tempfile::tempdir().unwrap();
        let named = start(dir.path(), &["host.example"], &["192.168.1.20"]);
        assert_eq!(
            start(dir.path(), &[], &["192.168.1.20"]).info(),
            named.info()
        );
        let next = start(dir.path(), &["new.example"], &[]);
        assert_eq!(names(&next), ["new.example", "192.168.1.20"]);
    }

    #[test]
    fn only_private_ipv4_addresses_are_listed() {
        let dir = tempfile::tempdir().unwrap();
        let ips = ["203.0.113.5", "100.101.102.103", "fd00::1", "192.168.1.20"];
        let certs = start(dir.path(), &["198.51.100.1"], &ips);
        assert_eq!(names(&certs), ["198.51.100.1", "192.168.1.20"]);
    }

    #[test]
    fn at_most_16_lan_addresses_are_kept_those_of_now_first() {
        let dir = tempfile::tempdir().unwrap();
        let ips = |net: u8, count: u8| -> Vec<String> {
            (1..=count).map(|n| format!("10.0.{net}.{n}")).collect()
        };
        let started = |ips: &[String]| {
            let ips: Vec<&str> = ips.iter().map(String::as_str).collect();
            start(dir.path(), &["host.example"], &ips)
        };
        started(&ips(1, 10));
        let union = names(&started(&ips(2, 10)));
        assert_eq!(union[0], "host.example");
        assert_eq!(union[1..11], ips(2, 10));
        assert_eq!(union[11..], ips(1, 6));

        let many = started(&ips(3, 20));
        assert_eq!(names(&many)[1..], ips(3, 16));
        assert_eq!(started(&ips(3, 20)).info(), many.info());
    }
}
