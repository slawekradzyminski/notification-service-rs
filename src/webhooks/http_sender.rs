//! A minimal HTTP/1.1 POST over a socket connected to an address the URL policy vetted,
//! presenting the original host name in `Host` and TLS SNI (with normal certificate and host
//! name verification). An HTTP client that resolves names itself could not be pinned to the
//! vetted address. Redirects are never followed, the whole exchange shares one deadline, response
//! headers are capped at 8 KB and at most 4 KB of the body is read.

use std::fmt::Write as _;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::Instant;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig, RootCertStore};

use crate::webhooks::url_policy::Target;

pub const MAX_HEADER_BYTES: usize = 8 * 1024;
pub const MAX_BODY_BYTES: usize = 4 * 1024;
const MAX_INFORMATIONAL_RESPONSES: usize = 5;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub body: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum SendError {
    Timeout,
    /// `<ErrorClass>: <message>` (`ConnectException`, `IOException`, ...), the delivery log's
    /// established `lastError` format.
    Failed(String),
}

trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

#[derive(Clone)]
pub struct HttpSender {
    tls: TlsConnector,
}

impl Default for HttpSender {
    fn default() -> Self {
        let roots = RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        Self::with_roots(roots)
    }
}

impl HttpSender {
    pub fn with_roots(roots: RootCertStore) -> Self {
        #[expect(
            deprecated,
            reason = "ring stays the TLS provider; moving to aws-lc-rs (post-quantum key exchange) is a separate change"
        )]
        let provider = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
        let config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("ring supports the default TLS versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        Self {
            tls: TlsConnector::from(Arc::new(config)),
        }
    }

    /// # Errors
    ///
    /// [`SendError::Timeout`] when the deadline passes before the response head arrived, otherwise
    /// [`SendError::Failed`] with the cause.
    pub async fn post(
        &self,
        target: &Target,
        headers: &[(String, String)],
        body: &str,
        timeout: Duration,
    ) -> Result<Response, SendError> {
        let deadline = Instant::now() + timeout;
        match tokio::time::timeout_at(deadline, self.exchange(target, headers, body, deadline))
            .await
        {
            Ok(result) => result,
            Err(_) => Err(SendError::Timeout),
        }
    }

    async fn exchange(
        &self,
        target: &Target,
        headers: &[(String, String)],
        body: &str,
        deadline: Instant,
    ) -> Result<Response, SendError> {
        let mut stream = self.open(target).await?;
        let mut request = request_head(target, headers, body.len()).into_bytes();
        request.extend_from_slice(body.as_bytes());
        stream.write_all(&request).await.map_err(|e| io_error(&e))?;
        stream.flush().await.map_err(|e| io_error(&e))?;
        read_response(&mut stream, deadline).await
    }

    async fn open(&self, target: &Target) -> Result<Box<dyn Stream>, SendError> {
        let plain = connect(&target.addresses, target.port).await?;
        if !target.https {
            return Ok(Box::new(plain));
        }
        let name = match target.host.parse::<IpAddr>() {
            Ok(ip) => ServerName::IpAddress(ip.into()),
            Err(_) => ServerName::try_from(target.host.clone())
                .map_err(|e| SendError::Failed(format!("SSLHandshakeException: {e}")))?,
        };
        let tls = self
            .tls
            .connect(name, plain)
            .await
            .map_err(|e| SendError::Failed(format!("SSLHandshakeException: {e}")))?;
        Ok(Box::new(tls))
    }
}

async fn connect(addresses: &[IpAddr], port: u16) -> Result<TcpStream, SendError> {
    let mut last = None;
    for address in addresses {
        match TcpStream::connect(SocketAddr::new(*address, port)).await {
            Ok(stream) => return Ok(stream),
            Err(e) => last = Some(e),
        }
    }
    Err(last.map_or_else(
        || SendError::Failed("IOException: No address to connect to".into()),
        |e| io_error(&e),
    ))
}

fn io_error(error: &std::io::Error) -> SendError {
    use std::io::ErrorKind;
    let class = match error.kind() {
        ErrorKind::ConnectionRefused => {
            return SendError::Failed("ConnectException: Connection refused".into());
        }
        ErrorKind::TimedOut => return SendError::Timeout,
        ErrorKind::ConnectionReset => "SocketException",
        _ => "IOException",
    };
    SendError::Failed(format!("{class}: {error}"))
}

/// `POST <path?query> HTTP/1.1`, `Host`, the given headers in order, `Content-Length`,
/// `Connection: close`.
pub fn request_head(
    target: &Target,
    headers: &[(String, String)],
    content_length: usize,
) -> String {
    let host = if target.host.contains(':') {
        format!("[{}]", target.host)
    } else {
        target.host.clone()
    };
    let default_port = if target.https { 443 } else { 80 };
    let host_header = if target.port == default_port {
        host
    } else {
        format!("{host}:{}", target.port)
    };
    let mut head = format!(
        "POST {} HTTP/1.1\r\nHost: {host_header}\r\n",
        target.request_target
    );
    for (name, value) in headers {
        let _ = write!(head, "{name}: {value}\r\n");
    }
    let _ = write!(
        head,
        "Content-Length: {content_length}\r\nConnection: close\r\n\r\n"
    );
    head
}

async fn read_head<S: AsyncRead + Unpin + ?Sized>(stream: &mut S) -> Result<String, SendError> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        let read = stream.read(&mut byte).await.map_err(|e| io_error(&e))?;
        if read == 0 {
            return Err(SendError::Failed(
                "IOException: Connection closed before the response headers ended".into(),
            ));
        }
        head.push(byte[0]);
        if head.len() > MAX_HEADER_BYTES {
            return Err(SendError::Failed(format!(
                "IOException: Response headers exceed {MAX_HEADER_BYTES} bytes"
            )));
        }
    }
    // ISO-8859-1: every byte is one character.
    Ok(head.iter().map(|b| char::from(*b)).collect())
}

/// The status code of a `HTTP/1.x <code> ...` status line.
///
/// # Errors
///
/// A malformed status line or code.
pub fn status_code(head: &str) -> Result<u16, SendError> {
    let line = head.lines().next().unwrap_or_default();
    let mut parts = line.splitn(3, ' ');
    let version = parts.next().unwrap_or_default();
    let code = parts.next();
    let (true, Some(code)) = (version.starts_with("HTTP/1."), code) else {
        return Err(SendError::Failed(
            "IOException: Malformed HTTP status line".into(),
        ));
    };
    match code.parse::<u16>() {
        Ok(status) if (100..=599).contains(&status) => Ok(status),
        _ => Err(SendError::Failed(
            "IOException: Malformed HTTP status code".into(),
        )),
    }
}

async fn read_response<S: AsyncRead + Unpin + ?Sized>(
    stream: &mut S,
    deadline: Instant,
) -> Result<Response, SendError> {
    let mut head = read_head(stream).await?;
    let mut status = status_code(&head)?;
    let mut informational = 0;
    while status < 200 {
        informational += 1;
        if informational > MAX_INFORMATIONAL_RESPONSES {
            return Err(SendError::Failed(
                "IOException: Too many informational responses".into(),
            ));
        }
        head = read_head(stream).await?;
        status = status_code(&head)?;
    }
    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    for line in head.lines().skip(1) {
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim().to_ascii_lowercase();
            if name == "content-length" {
                content_length = value.trim().parse().ok();
            } else if name == "transfer-encoding" {
                chunked = value.to_ascii_lowercase().contains("chunked");
            }
        }
    }
    let limit = content_length.map_or(MAX_BODY_BYTES, |length| length.min(MAX_BODY_BYTES));
    let mut body = Vec::new();
    let mut buffer = [0u8; 1024];
    // The body is best effort: what arrived before the deadline is kept.
    while body.len() < limit {
        let wanted = buffer.len().min(limit - body.len());
        match tokio::time::timeout_at(deadline, stream.read(&mut buffer[..wanted])).await {
            Ok(Ok(read)) if read > 0 => body.extend_from_slice(&buffer[..read]),
            _ => break,
        }
    }
    let bytes = if chunked {
        dechunk(&body).unwrap_or(body)
    } else {
        body
    };
    Ok(Response {
        status,
        body: String::from_utf8_lossy(&bytes).into_owned(),
    })
}

/// Why a chunked body could not be decoded; the raw bytes are kept as the snippet instead.
#[derive(Debug, PartialEq, Eq)]
pub enum DechunkError {
    /// A chunk-size line that is not hexadecimal.
    MalformedSize,
    /// A chunk size larger than the body the sender ever reads ([`MAX_BODY_BYTES`]).
    OversizedChunk,
}

/// Best-effort decoding of a (possibly truncated) chunked body, for the response snippet only.
/// The input is at most [`MAX_BODY_BYTES`] long, so a chunk that claims more is a lie by the
/// receiver; every offset is checked, so no chunk size can overflow or slice out of bounds.
///
/// # Errors
///
/// A chunk-size line that is not hexadecimal or exceeds [`MAX_BODY_BYTES`].
pub fn dechunk(raw: &[u8]) -> Result<Vec<u8>, DechunkError> {
    let mut out = Vec::new();
    let mut position = 0;
    while position < raw.len() {
        let Some(line_end) = raw[position..]
            .windows(2)
            .position(|w| w == b"\r\n")
            .map(|offset| position + offset)
        else {
            break;
        };
        let size_line: String = raw[position..line_end]
            .iter()
            .map(|b| char::from(*b))
            .collect();
        let size_text = size_line.split(';').next().unwrap_or_default().trim();
        if size_text.is_empty() || !size_text.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(DechunkError::MalformedSize);
        }
        // Leading zeros are legal; anything that does not fit (or exceeds the cap) is refused.
        let size = usize::from_str_radix(size_text, 16)
            .ok()
            .filter(|size| *size <= MAX_BODY_BYTES)
            .ok_or(DechunkError::OversizedChunk)?;
        if size == 0 {
            break;
        }
        let start = line_end + 2;
        let end = start.saturating_add(size).min(raw.len());
        out.extend_from_slice(&raw[start..end]);
        if out.len() >= MAX_BODY_BYTES {
            out.truncate(MAX_BODY_BYTES);
            break;
        }
        position = end.saturating_add(2);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(https: bool, port: u16) -> Target {
        Target {
            https,
            host: "hooks.example.com".into(),
            port,
            addresses: vec!["127.0.0.1".parse().unwrap()],
            request_target: "/orders?x=1".into(),
        }
    }

    #[test]
    fn writes_a_minimal_request_head() {
        let head = request_head(
            &target(true, 443),
            &[("X-Webhook-Event".into(), "order.created".into())],
            12,
        );
        assert_eq!(
            head,
            "POST /orders?x=1 HTTP/1.1\r\nHost: hooks.example.com\r\nX-Webhook-Event: order.created\r\nContent-Length: 12\r\nConnection: close\r\n\r\n"
        );
        assert!(
            request_head(&target(false, 8080), &[], 0).contains("Host: hooks.example.com:8080\r\n")
        );
        let mut ipv6 = target(false, 80);
        ipv6.host = "2606:4700::1111".into();
        assert!(request_head(&ipv6, &[], 0).contains("Host: [2606:4700::1111]\r\n"));
    }

    #[test]
    fn parses_status_lines() {
        assert_eq!(status_code("HTTP/1.1 204 No Content\r\n"), Ok(204));
        assert_eq!(status_code("HTTP/1.0 200\r\n"), Ok(200));
        assert!(status_code("SPDY/3 200 OK").is_err());
        assert!(status_code("HTTP/1.1 abc OK").is_err());
        assert!(status_code("HTTP/1.1 999 Odd").is_err());
    }

    #[test]
    fn dechunks_truncated_bodies_best_effort() {
        assert_eq!(
            dechunk(b"5\r\nhello\r\n6;x=y\r\n world\r\n0\r\n\r\n").unwrap(),
            b"hello world"
        );
        assert_eq!(dechunk(b"5\r\nhel").unwrap(), b"hel");
        assert_eq!(dechunk(b"zz\r\nhello"), Err(DechunkError::MalformedSize));
        assert_eq!(dechunk(b"+5\r\nhello"), Err(DechunkError::MalformedSize));
    }

    #[test]
    fn refuses_chunk_sizes_that_overflow_or_exceed_the_cap() {
        // Used to panic: `start + size` overflowed (or wrapped and sliced out of bounds).
        for size in [
            "ffffffffffffffff",
            "fffffffffffffffff",
            "1001",
            "7fffffffffffffff",
        ] {
            let raw = format!("{size}\r\nhello\r\n0\r\n\r\n");
            assert_eq!(
                dechunk(raw.as_bytes()),
                Err(DechunkError::OversizedChunk),
                "{size}"
            );
        }
        assert_eq!(dechunk(b"1000\r\nhello").unwrap(), b"hello");
    }

    #[tokio::test]
    async fn a_lying_chunk_size_keeps_the_raw_body_as_the_snippet() {
        let raw =
            b"HTTP/1.1 500 Oops\r\nTransfer-Encoding: chunked\r\n\r\nffffffffffffffff\r\nboom\r\n";
        let mut stream: &[u8] = raw;
        let deadline = Instant::now() + Duration::from_secs(5);
        let response = read_response(&mut stream, deadline).await.unwrap();
        assert_eq!(response.status, 500);
        assert_eq!(response.body, "ffffffffffffffff\r\nboom\r\n");
    }

    async fn respond(raw: &[u8]) -> Result<Response, SendError> {
        let mut stream: &[u8] = raw;
        read_response(&mut stream, Instant::now() + Duration::from_secs(5)).await
    }

    #[tokio::test]
    async fn reads_status_and_body_up_to_the_content_length() {
        let response = respond(b"HTTP/1.1 201 Created\r\nContent-Length: 2\r\n\r\nokEXTRA")
            .await
            .unwrap();
        assert_eq!(
            response,
            Response {
                status: 201,
                body: "ok".into()
            }
        );
        let no_length = respond(b"HTTP/1.1 200 OK\r\n\r\nall of it").await.unwrap();
        assert_eq!(no_length.body, "all of it");
    }

    #[tokio::test]
    async fn header_names_are_case_insensitive() {
        let response = respond(b"HTTP/1.1 200 OK\r\nCONTENT-LENGTH: 1\r\n\r\nab")
            .await
            .unwrap();
        assert_eq!(response.body, "a");
        let chunked = respond(
            b"HTTP/1.1 200 OK\r\ntransfer-encoding: gzip, Chunked\r\n\r\n2\r\nhi\r\n0\r\n\r\n",
        )
        .await
        .unwrap();
        assert_eq!(chunked.body, "hi");
    }

    #[tokio::test]
    async fn an_unparseable_content_length_reads_to_the_cap() {
        let response = respond(b"HTTP/1.1 200 OK\r\nContent-Length: lots\r\n\r\nbody")
            .await
            .unwrap();
        assert_eq!(response.body, "body");
    }

    #[tokio::test]
    async fn bodies_are_capped_at_4_kb() {
        let mut raw = b"HTTP/1.1 500 Error\r\nContent-Length: 10000\r\n\r\n".to_vec();
        raw.extend(std::iter::repeat_n(b'x', 10_000));
        assert_eq!(respond(&raw).await.unwrap().body.len(), MAX_BODY_BYTES);
    }

    #[tokio::test]
    async fn invalid_utf8_bodies_are_read_lossily() {
        let response = respond(b"HTTP/1.1 200 OK\r\n\r\nA\xffB").await.unwrap();
        assert_eq!(response.body, "A\u{FFFD}B");
    }

    #[tokio::test]
    async fn informational_responses_are_skipped_up_to_a_limit() {
        let response = respond(
            b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 103 Early Hints\r\n\r\nHTTP/1.1 204 No Content\r\n\r\n",
        )
        .await
        .unwrap();
        assert_eq!(response.status, 204);
        let too_many = "HTTP/1.1 100 Continue\r\n\r\n".repeat(6) + "HTTP/1.1 200 OK\r\n\r\n";
        assert_eq!(
            respond(too_many.as_bytes()).await,
            Err(SendError::Failed(
                "IOException: Too many informational responses".into()
            ))
        );
    }

    #[tokio::test]
    async fn incomplete_or_oversized_heads_fail() {
        assert_eq!(
            respond(b"HTTP/1.1 200 OK\r\nX: y\r\n").await,
            Err(SendError::Failed(
                "IOException: Connection closed before the response headers ended".into()
            ))
        );
        assert!(respond(b"").await.is_err());
        let mut huge = b"HTTP/1.1 200 OK\r\nX: ".to_vec();
        huge.extend(std::iter::repeat_n(b'a', MAX_HEADER_BYTES));
        huge.extend_from_slice(b"\r\n\r\n");
        assert_eq!(
            respond(&huge).await,
            Err(SendError::Failed(
                "IOException: Response headers exceed 8192 bytes".into()
            ))
        );
        assert_eq!(
            respond(b"garbage\r\n\r\n").await,
            Err(SendError::Failed(
                "IOException: Malformed HTTP status line".into()
            ))
        );
    }

    #[test]
    fn status_codes_must_be_between_100_and_599() {
        assert_eq!(status_code("HTTP/1.1 100 Continue"), Ok(100));
        assert_eq!(status_code("HTTP/1.1 599"), Ok(599));
        for line in [
            "HTTP/1.1 99 Low",
            "HTTP/1.1 600 High",
            "HTTP/1.1",
            "HTTP/2 200 OK",
            "",
        ] {
            assert!(status_code(line).is_err(), "{line}");
        }
        assert_eq!(
            status_code("HTTP/1.1 abc"),
            Err(SendError::Failed(
                "IOException: Malformed HTTP status code".into()
            ))
        );
    }

    #[test]
    fn non_default_ports_appear_in_the_host_header() {
        assert!(request_head(&target(true, 80), &[], 0).contains("Host: hooks.example.com:80\r\n"));
        assert!(request_head(&target(false, 80), &[], 0).contains("Host: hooks.example.com\r\n"));
        let mut ipv6 = target(true, 8443);
        ipv6.host = "2606:4700::1111".into();
        assert!(request_head(&ipv6, &[], 0).contains("Host: [2606:4700::1111]:8443\r\n"));
    }

    #[test]
    fn headers_are_written_in_the_given_order() {
        let head = request_head(
            &target(true, 443),
            &[("B".into(), "2".into()), ("A".into(), "1".into())],
            0,
        );
        let b = head.find("B: 2").unwrap();
        let a = head.find("A: 1").unwrap();
        assert!(b < a);
        assert!(head.ends_with("Content-Length: 0\r\nConnection: close\r\n\r\n"));
    }

    #[test]
    fn chunk_extensions_and_leading_zeros_are_accepted() {
        assert_eq!(dechunk(b"0005\r\nhello\r\n0\r\n\r\n").unwrap(), b"hello");
        assert_eq!(
            dechunk(b"A ; name=v\r\n0123456789\r\n0\r\n").unwrap(),
            b"0123456789"
        );
        assert_eq!(dechunk(b"").unwrap(), b"");
        assert_eq!(dechunk(b"5").unwrap(), b"", "no size line end yet");
        assert_eq!(dechunk(b";x\r\nhello"), Err(DechunkError::MalformedSize));
    }

    #[test]
    fn decoded_bodies_never_exceed_the_cap() {
        let mut raw = Vec::new();
        for _ in 0..3 {
            raw.extend_from_slice(b"800\r\n");
            raw.extend(std::iter::repeat_n(b'z', 0x800));
            raw.extend_from_slice(b"\r\n");
        }
        assert_eq!(dechunk(&raw).unwrap().len(), MAX_BODY_BYTES);
    }

    #[test]
    fn io_errors_are_named_with_their_error_class() {
        use std::io::{Error, ErrorKind};
        assert_eq!(
            io_error(&Error::new(ErrorKind::ConnectionRefused, "x")),
            SendError::Failed("ConnectException: Connection refused".into())
        );
        assert_eq!(
            io_error(&Error::new(ErrorKind::TimedOut, "x")),
            SendError::Timeout
        );
        assert_eq!(
            io_error(&Error::new(ErrorKind::ConnectionReset, "reset by peer")),
            SendError::Failed("SocketException: reset by peer".into())
        );
        assert_eq!(
            io_error(&Error::other("boom")),
            SendError::Failed("IOException: boom".into())
        );
    }

    #[tokio::test]
    async fn connecting_without_addresses_fails() {
        assert_eq!(
            connect(&[], 443).await.unwrap_err(),
            SendError::Failed("IOException: No address to connect to".into())
        );
    }
}
