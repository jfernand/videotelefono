//! TLS for the standalone binary: a persistent self-signed certificate and a
//! redirect for plain-HTTP requests that hit the TLS port.

use std::{future::Future, net::IpAddr, path::Path, pin::Pin, time::Duration};

use axum_server::tls_rustls::RustlsConfig;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};

pub const CERT_DIR: &str = "cert";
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
pub async fn load_or_create_cert(
    dir: &Path,
    lan_ips: &[IpAddr],
) -> Result<RustlsConfig, Box<dyn std::error::Error>> {
    let (cert_path, key_path, sans_path) = (
        dir.join("cert.pem"),
        dir.join("key.pem"),
        dir.join("sans.txt"),
    );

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
        println!(
            "Generated a new self-signed certificate in {}",
            dir.display()
        );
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
            if n == 0 || is_tls(&buf[..n]) {
                return Ok((stream, service));
            }
            redirect(&mut stream, &buf[..n]).await;
            Err(std::io::Error::other("plain HTTP on the TLS port"))
        })
    }
}

/// Every TLS connection starts with a handshake record (type 0x16).
fn is_tls(first_bytes: &[u8]) -> bool {
    first_bytes.first() == Some(&0x16)
}

async fn redirect(stream: &mut TcpStream, request: &[u8]) {
    let Some(location) = https_location(&String::from_utf8_lossy(request)) else {
        return;
    };
    let response = format!(
        "HTTP/1.1 307 Temporary Redirect\r\nLocation: {location}\r\n\
         Content-Length: 0\r\nConnection: close\r\n\r\n"
    );
    // Consume the request first: closing a socket with unread data sends a
    // reset, which can make the browser discard the response.
    let mut sink = vec![0u8; request.len()];
    let _ = stream.read_exact(&mut sink).await;
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tls_is_told_apart_from_plain_http() {
        assert!(is_tls(&[0x16, 0x03, 0x01]));
        assert!(!is_tls(b"GET / HTTP/1.1"));
        assert!(!is_tls(&[]));
    }

    #[test]
    fn redirect_target_keeps_host_port_and_path() {
        let request = "GET /?room=a HTTP/1.1\r\nUser-Agent: x\r\nhOsT: 192.168.1.5:8443 \r\n\r\n";
        assert_eq!(
            https_location(request).as_deref(),
            Some("https://192.168.1.5:8443/?room=a")
        );
    }

    #[test]
    fn malformed_requests_get_no_redirect() {
        assert_eq!(https_location(""), None);
        assert_eq!(https_location("GET / HTTP/1.1\r\n\r\n"), None, "no Host");
        assert_eq!(https_location("GET\r\nHost: a\r\n"), None, "no path");
        assert_eq!(
            https_location("GET x HTTP/1.1\r\nHost: a\r\n"),
            None,
            "relative path"
        );
        assert_eq!(
            https_location("GET / HTTP/1.1\r\nHost: \r\n"),
            None,
            "empty host"
        );
        assert_eq!(
            https_location("GET / HTTP/1.1\r\nHost: a b\r\n"),
            None,
            "space in host"
        );
        assert_eq!(
            https_location("GET /\u{e9} HTTP/1.1\r\nHost: a\r\n"),
            None,
            "non-ASCII path"
        );
    }

    #[tokio::test]
    async fn certificate_is_reused_until_the_addresses_change() {
        let dir = tempfile::tempdir().unwrap();
        let read = |name: &str| std::fs::read_to_string(dir.path().join(name)).unwrap();
        let home: IpAddr = "192.168.1.5".parse().unwrap();

        load_or_create_cert(dir.path(), &[home]).await.unwrap();
        let (cert, key) = (read("cert.pem"), read("key.pem"));
        assert!(cert.contains("BEGIN CERTIFICATE") && key.contains("PRIVATE KEY"));
        assert_eq!(read("sans.txt"), "localhost\n127.0.0.1\n192.168.1.5");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join("key.pem"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "the private key is owner-only");
        }

        load_or_create_cert(dir.path(), &[home]).await.unwrap();
        assert_eq!(read("cert.pem"), cert, "same addresses: reused");

        std::fs::remove_file(dir.path().join("key.pem")).unwrap();
        load_or_create_cert(dir.path(), &[home]).await.unwrap();
        let regenerated = read("cert.pem");
        assert_ne!(regenerated, cert, "missing key: regenerated");

        load_or_create_cert(dir.path(), &[]).await.unwrap();
        assert_ne!(
            read("cert.pem"),
            regenerated,
            "addresses changed: regenerated"
        );
    }

    async fn accept_after(client_sends: &[u8]) -> (bool, String) {
        use axum_server::accept::Accept;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        client.write_all(client_sends).await.unwrap();
        let (server, _) = listener.accept().await.unwrap();
        let accepted = RedirectPlainHttp.accept(server, ()).await.is_ok();
        let mut reply = String::new();
        if !accepted {
            // A dropped connection may close with a reset rather than EOF.
            let _ = client.read_to_string(&mut reply).await;
        }
        (accepted, reply)
    }

    #[tokio::test]
    async fn plain_http_is_redirected_and_tls_is_let_through() {
        let (accepted, reply) = accept_after(b"GET /x HTTP/1.1\r\nHost: h:1\r\n\r\n").await;
        assert!(!accepted);
        assert!(reply.starts_with("HTTP/1.1 307 "), "{reply}");
        assert!(reply.contains("Location: https://h:1/x\r\n"));

        let (accepted, _) = accept_after(&[0x16, 0x03, 0x01, 0x00]).await;
        assert!(accepted);

        let (accepted, reply) = accept_after(b"nonsense").await;
        assert!(!accepted && reply.is_empty());
    }

    #[test]
    fn lan_addresses_exclude_loopback() {
        let ips = lan_ips();
        assert!(ips.iter().all(|ip| ip.is_ipv4() && !ip.is_loopback()));
        assert!(
            ips.windows(2).all(|pair| pair[0] < pair[1]),
            "sorted, no duplicates"
        );
    }
}
