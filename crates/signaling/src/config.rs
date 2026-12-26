use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::time::Duration;

/// Settings for the embedded HTTPS server.
#[derive(Debug, Clone)]
pub struct SignalingConfig {
    /// Address the HTTPS listener binds to.
    pub bind: SocketAddr,
    /// Where the TLS certificate (when self-signed) and paired devices are kept.
    pub data_dir: PathBuf,
    /// Directory with the web client.
    pub web_root: Option<PathBuf>,
    /// The web client built into the binary, as (path, contents).
    pub embedded_web: &'static [(&'static str, &'static [u8])],
    pub tls: TlsSource,
    /// External TURN servers handed to the browser.
    pub turn: Vec<TurnServer>,
    /// A paired device unused for this long is revoked.
    pub device_idle_expiry: Duration,
    /// Extra origins allowed to call the API besides the host's own, for example a name behind a
    /// reverse proxy.
    pub extra_origins: Vec<String>,
}

impl SignalingConfig {
    pub fn new(bind: SocketAddr, data_dir: PathBuf) -> Self {
        Self {
            bind,
            data_dir,
            web_root: None,
            embedded_web: &[],
            tls: TlsSource::SelfSigned {
                hostnames: Vec::new(),
                lan_ips: Vec::new(),
            },
            turn: Vec::new(),
            device_idle_expiry: Duration::from_secs(30 * 24 * 3600),
            extra_origins: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub enum TlsSource {
    /// Generate a certificate on first run and keep it in `data_dir`.
    SelfSigned {
        hostnames: Vec<String>,
        /// This machine's addresses now, where other devices can reach it. The private IPv4 ones
        /// go into the certificate, so a phone that trusts the host CA accepts
        /// `https://<LAN address>`. One that is not listed yet means a new certificate, so leave
        /// out those that come and go.
        lan_ips: Vec<IpAddr>,
    },
    /// PEM files.
    Files { cert: PathBuf, key: PathBuf },
}

/// A TURN server using the shared-secret REST credential scheme (coturn `use-auth-secret`).
#[derive(Clone)]
pub struct TurnServer {
    pub urls: Vec<String>,
    pub shared_secret: String,
    /// How long issued credentials stay valid.
    pub ttl: Duration,
}

impl std::fmt::Debug for TurnServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnServer")
            .field("urls", &self.urls)
            .field("shared_secret", &"<redacted>")
            .field("ttl", &self.ttl)
            .finish()
    }
}
