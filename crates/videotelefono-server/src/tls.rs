//! TLS for the standalone binary: a persistent self-signed certificate and a
//! redirect for plain-HTTP requests that hit the TLS port.

use std::{future::Future, net::IpAddr, path::Path, pin::Pin, time::Duration};

use axum_server::tls_rustls::RustlsConfig;
use tokio::{io::AsyncWriteExt, net::TcpStream};

const CERT_DIR: &str = "cert";
const PEEK_TIMEOUT: Duration = Duration::from_secs(10);

pub fn lan_ips() -> Vec<IpAddr> {
    let mut ips: Vec<IpAddr> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|iface| !iface.is_loopback())
        .map(|iface| iface.ip())
        .filter(IpAddr::is_ipv4)
        .collect();
    ips.sort();
    ips.dedup();
    ips
}

/// Browsers only expose camera and microphone on secure origins, so even a
/// LAN-only server needs TLS. The certificate is kept on disk so the browser
/// exception survives restarts, and is regenerated when the LAN addresses
/// change.
pub async fn load_or_create_cert(lan_ips: &[IpAddr]) -> Result<RustlsConfig, Box<dyn std::error::Error>> {
    let dir = Path::new(CERT_DIR);
    let (cert_path, key_path, sans_path) =
        (dir.join("cert.pem"), dir.join("key.pem"), dir.join("sans.txt"));

    let mut sans = vec!["localhost".to_owned(), "127.0.0.1".to_owned()];
    sans.extend(lan_ips.iter().map(IpAddr::to_string));
    let sans_text = sans.join("\n");

    let reusable = cert_path.exists()
        && key_path.exists()
        && std::fs::read_to_string(&sans_path).is_ok_and(|saved| saved == sans_text);
    if !reusable {
        let rcgen::CertifiedKey { cert, signing_key } = rcgen::generate_simple_self_signed(sans)?;
        std::fs::create_dir_all(dir)?;
        std::fs::write(&cert_path, cert.pem())?;
        write_private(&key_path, &signing_key.serialize_pem())?;
        std::fs::write(&sans_path, &sans_text)?;
        println!("Generated a new self-signed certificate in ./{CERT_DIR}/");
    }
    Ok(RustlsConfig::from_pem_file(cert_path, key_path).await?)
}

/// Runs before the TLS handshake. Typing the address without `https://`
/// (the default on phones) sends plain HTTP to the TLS port, which browsers
/// report as an invalid response; answer those with a redirect instead.
#[derive(Clone)]
pub struct RedirectPlainHttp;

impl<S: Send + 'static> axum_server::accept::Accept<TcpStream, S> for RedirectPlainHttp {
    type Stream = TcpStream;
    type Service = S;
    type Future = Pin<Box<dyn Future<Output = std::io::Result<(TcpStream, S)>> + Send>>;

    fn accept(&self, mut stream: TcpStream, service: S) -> Self::Future {
        Box::pin(async move {
            let mut buf = [0u8; 2048];
            let n = tokio::time::timeout(PEEK_TIMEOUT, stream.peek(&mut buf))
                .await
                .map_err(|_| std::io::Error::from(std::io::ErrorKind::TimedOut))??;
            // Every TLS connection starts with a handshake record (type 0x16).
            if n == 0 || buf[0] == 0x16 {
                return Ok((stream, service));
            }
            if let Some(location) = https_location(&String::from_utf8_lossy(&buf[..n])) {
                let response = format!(
                    "HTTP/1.1 307 Temporary Redirect\r\nLocation: {location}\r\n\
                     Content-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
            Err(std::io::Error::other("plain HTTP on the TLS port"))
        })
    }
}

/// Builds the `https://` equivalent of a plain HTTP request's target.
fn https_location(request: &str) -> Option<String> {
    let mut lines = request.lines();
    let path = lines.next()?.split_whitespace().nth(1)?;
    let host = lines.find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case("host").then(|| value.trim())
    })?;
    let valid = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_graphic());
    (valid(host) && valid(path) && path.starts_with('/')).then(|| format!("https://{host}{path}"))
}

fn write_private(path: &Path, contents: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(contents.as_bytes())
}
