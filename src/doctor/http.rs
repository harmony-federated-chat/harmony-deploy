// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Just enough HTTP/1.1 and TLS to ask a server a question and see its certificate.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::{WebPkiServerVerifier, verify_server_name};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::ParsedCertificate;
use rustls::{
    CertificateError, ClientConfig, ClientConnection, DigitallySignedStruct, RootCertStore,
    SignatureScheme, StreamOwned,
};

use super::sources::{Failure, Http, Rejected, Request, Response};

const CONNECT: Duration = Duration::from_secs(4);
const WAIT: Duration = Duration::from_secs(5);
/// For one question with everything that belongs to it.
const TOTAL: Duration = Duration::from_secs(10);
const LIMIT: usize = 256 * 1024;

/// A connection that ends at `until`, however slowly the other side sends.
pub(super) struct Timed {
    stream: TcpStream,
    until: Instant,
    /// The longest silence.
    wait: Duration,
}

impl Timed {
    pub(super) fn new(stream: TcpStream, until: Instant) -> Self {
        Self {
            stream,
            until,
            wait: WAIT,
        }
    }

    fn left(&self) -> std::io::Result<Option<Duration>> {
        let left = self.until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(late());
        }
        Ok(Some(left.min(self.wait)))
    }
}

fn late() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::TimedOut, "it took too long")
}

/// The system calls a limit that is over "temporarily unavailable".
fn in_time<T>(result: std::io::Result<T>) -> std::io::Result<T> {
    result.map_err(|e| match e.kind() {
        std::io::ErrorKind::WouldBlock => late(),
        _ => e,
    })
}

impl Read for Timed {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.stream.set_read_timeout(self.left()?)?;
        in_time(self.stream.read(buffer))
    }
}

impl Write for Timed {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.stream.set_write_timeout(self.left()?)?;
        in_time(self.stream.write(data))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.stream.flush()
    }
}

/// The usual check of certificates. It also notes whether a refused one is for the right name:
/// that tells a proxy with an old certificate from a router that answers in its place.
#[derive(Debug)]
struct Noting {
    usual: Arc<WebPkiServerVerifier>,
    for_the_name: Mutex<bool>,
}

impl ServerCertVerifier for Noting {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let fits = ParsedCertificate::try_from(end_entity)
            .and_then(|c| verify_server_name(&c, name))
            .is_ok();
        *self
            .for_the_name
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = fits;
        self.usual
            .verify_server_cert(end_entity, intermediates, name, ocsp, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.usual.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.usual.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.usual.supported_verify_schemes()
    }
}

pub struct Client {
    config: ClientConfig,
    usual: Arc<WebPkiServerVerifier>,
    /// Connections that go somewhere else, as `--connect` of curl.
    elsewhere: Vec<(SocketAddr, SocketAddr)>,
    total: Duration,
    wait: Duration,
    /// The longest answer that is read.
    limit: usize,
}

impl Client {
    /// For a program on the other side that takes long over one question, or says much.
    pub fn patient(mut self, total: Duration, limit: usize) -> Self {
        self.total = total;
        self.wait = total;
        self.limit = limit;
        self
    }

    /// Trusts the public authorities, and those in `ca`, a PEM file.
    pub fn new(
        ca: Option<&std::path::Path>,
        elsewhere: Vec<(SocketAddr, SocketAddr)>,
    ) -> crate::Result<Self> {
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        if let Some(path) = ca {
            let bad = |e: String| crate::Error(format!("Could not read {}: {e}", path.display()));
            for cert in CertificateDer::pem_file_iter(path).map_err(|e| bad(e.to_string()))? {
                roots
                    .add(cert.map_err(|e| bad(e.to_string()))?)
                    .map_err(|e| bad(e.to_string()))?;
            }
        }
        // `ring` builds into a static musl program with nothing but a C compiler. That it lacks
        // post-quantum key exchange does not matter for asking a server whether it is there.
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let bad = |e: String| crate::Error(format!("TLS: {e}"));
        let usual = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone())
            .build()
            .map_err(|e| bad(e.to_string()))?;
        let config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| bad(e.to_string()))?
            .with_webpki_verifier(usual.clone())
            .with_no_client_auth();
        Ok(Self {
            config,
            usual,
            elsewhere,
            total: TOTAL,
            wait: WAIT,
            limit: LIMIT,
        })
    }

    fn connect(&self, to: &[SocketAddr]) -> Result<Timed, Failure> {
        let until = Instant::now() + self.total;
        let mut last = "no address".to_owned();
        for address in to {
            let address = self
                .elsewhere
                .iter()
                .find(|(from, _)| from == address)
                .map_or(*address, |(_, to)| *to);
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            match TcpStream::connect_timeout(&address, CONNECT.min(left)) {
                Ok(stream) => {
                    let mut stream = Timed::new(stream, until);
                    stream.wait = self.wait;
                    return Ok(stream);
                }
                Err(e) => last = e.to_string(),
            }
        }
        Err(Failure::Connect(last))
    }

    /// A connection with TLS whose certificate is good for `name`, and that one's validity.
    fn tls(&self, mut stream: Timed, name: &str) -> Result<Secured, Failure> {
        let other = |e: String| Failure::Other(e);
        let name = ServerName::try_from(name.to_owned()).map_err(|e| other(e.to_string()))?;
        let verifier = Arc::new(Noting {
            usual: self.usual.clone(),
            for_the_name: Mutex::new(false),
        });
        let mut config = self.config.clone();
        // "Dangerous" is any check of one's own: this one asks the usual one.
        config
            .dangerous()
            .set_certificate_verifier(verifier.clone());
        let mut tls =
            ClientConnection::new(Arc::new(config), name).map_err(|e| other(e.to_string()))?;
        while tls.is_handshaking() {
            if let Err(e) = tls.complete_io(&mut stream) {
                let fits = verifier.for_the_name.lock();
                let fits = *fits.unwrap_or_else(PoisonError::into_inner);
                return Err(handshake_failure(&e, fits));
            }
        }
        let validity = tls
            .peer_certificates()
            .and_then(|c| c.first())
            .and_then(|c| validity(c));
        Ok((StreamOwned::new(tls, stream), validity))
    }
}

type Secured = (StreamOwned<ClientConnection, Timed>, Option<(u64, u64)>);

/// `for_the_name`: whether the certificate that was shown is for the name.
fn handshake_failure(e: &std::io::Error, for_the_name: bool) -> Failure {
    match e.get_ref().and_then(|e| e.downcast_ref::<rustls::Error>()) {
        Some(rustls::Error::InvalidCertificate(why)) => {
            use CertificateError::{Expired, ExpiredContext, NotValidYet, NotValidYetContext};
            let (rejected, text) = match why {
                _ if !for_the_name => (Rejected::OtherName, "it is for another name".to_owned()),
                Expired | ExpiredContext { .. } => (Rejected::Time, "it has expired".to_owned()),
                NotValidYet | NotValidYetContext { .. } => {
                    (Rejected::Time, "it is not valid yet".to_owned())
                }
                CertificateError::UnknownIssuer => (
                    Rejected::Untrusted,
                    "it is from an authority that is not known here".to_owned(),
                ),
                why => (Rejected::Untrusted, why.to_string()),
            };
            Failure::Certificate(rejected, text)
        }
        // What a server says when it has none for the name.
        Some(rustls::Error::AlertReceived(alert)) => Failure::Certificate(
            Rejected::Missing,
            format!(
                "the server refused the handshake ({alert:?}), as it does without a certificate"
            ),
        ),
        _ => Failure::Other(format!("no TLS: {e}")),
    }
}

impl Http for Client {
    fn request(&self, r: &Request) -> Result<Response, Failure> {
        let stream = self.connect(&r.to)?;
        let mut text = format!("{} {} HTTP/1.1\r\n", r.method, r.path);
        // A port that is not the usual one is part of the Host, so the caller can say it.
        if !r.headers.iter().any(|(name, _)| *name == "Host") {
            text += &format!("Host: {}\r\n", r.host);
        }
        text += "User-Agent: harmony-deploy\r\nAccept: */*\r\n";
        if !r.headers.iter().any(|(name, _)| *name == "Connection") {
            text += "Connection: close\r\n";
        }
        for (name, value) in &r.headers {
            text += &format!("{name}: {value}\r\n");
        }
        if !r.body.is_empty() || r.method == "POST" {
            text += &format!("Content-Length: {}\r\n", r.body.len());
        }
        text += "\r\n";
        text += &r.body;
        if r.https {
            let (mut tls, validity) = self.tls(stream, &r.host)?;
            let mut response = exchange(&mut tls, &text, self.wait, self.limit)?;
            response.validity = validity;
            Ok(response)
        } else {
            exchange(&mut { stream }, &text, self.wait, self.limit)
        }
    }

    fn certificate(&self, to: SocketAddr, name: &str) -> Result<(u64, u64), Failure> {
        let (_, validity) = self.tls(self.connect(&[to])?, name)?;
        validity.ok_or_else(|| Failure::Other("the certificate cannot be read".into()))
    }
}

fn exchange(
    stream: &mut (impl Read + Write),
    request: &str,
    wait: Duration,
    limit: usize,
) -> Result<Response, Failure> {
    let failed = |e: std::io::Error| Failure::Other(e.to_string());
    stream.write_all(request.as_bytes()).map_err(failed)?;
    stream.flush().map_err(failed)?;
    let started = Instant::now();
    let mut all = Vec::new();
    let mut part = [0; 4096];
    loop {
        if let Some(response) = parse(&all, false) {
            return Ok(response);
        }
        match stream.read(&mut part) {
            Ok(n) if n > 0 && all.len() < limit && started.elapsed() < wait => {
                all.extend_from_slice(&part[..n]);
            }
            // The end, however it came: what is there counts.
            end => {
                return parse(&all, true).ok_or_else(|| match end {
                    Err(e) => failed(e),
                    Ok(_) => Failure::Other("no HTTP answer".into()),
                });
            }
        }
    }
}

/// The answer, if all of it is there. `ended`: nothing more comes.
fn parse(data: &[u8], ended: bool) -> Option<Response> {
    let head_end = data.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&data[..head_end]);
    let mut lines = head.split("\r\n");
    let status = lines.next()?.split(' ').nth(1)?.parse().ok()?;
    let mut response = Response {
        status,
        headers: lines
            .filter_map(|l| l.split_once(':'))
            .map(|(n, v)| (n.to_ascii_lowercase(), v.trim().to_owned()))
            .collect(),
        ..Response::default()
    };
    let body = &data[head_end + 4..];
    // Switching protocols: what follows is not HTTP.
    if status == 101 || status == 204 || status == 304 {
        return Some(response);
    }
    let chunked = response
        .header("transfer-encoding")
        .is_some_and(|v| v.eq_ignore_ascii_case("chunked"));
    let length = response
        .header("content-length")
        .and_then(|v| v.parse::<usize>().ok());
    let body = if chunked {
        let (body, complete) = unchunk(body);
        if !complete && !ended {
            return None;
        }
        body
    } else {
        match length {
            Some(n) if body.len() >= n => body[..n].to_vec(),
            _ if ended => body.to_vec(),
            _ => return None,
        }
    };
    response.body = String::from_utf8_lossy(&body).into_owned();
    Some(response)
}

fn unchunk(mut data: &[u8]) -> (Vec<u8>, bool) {
    let mut body = Vec::new();
    while let Some(line_end) = data.windows(2).position(|w| w == b"\r\n") {
        let line = String::from_utf8_lossy(&data[..line_end]);
        let size = line.split(';').next().unwrap_or_default().trim();
        let Ok(size) = usize::from_str_radix(size, 16) else {
            break;
        };
        data = &data[line_end + 2..];
        if size == 0 {
            return (body, true);
        }
        let there = size.min(data.len());
        body.extend_from_slice(&data[..there]);
        data = &data[there..];
        data = data.strip_prefix(b"\r\n").unwrap_or(data);
    }
    (body, false)
}

/// One DER value: its tag, its contents and what follows it.
fn der(data: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, rest) = data.split_first()?;
    let (&first, mut rest) = rest.split_first()?;
    let mut length = usize::from(first);
    if first & 0x80 != 0 {
        let bytes = usize::from(first & 0x7f);
        if bytes > 4 || rest.len() < bytes {
            return None;
        }
        length = rest[..bytes]
            .iter()
            .fold(0, |n, b| n << 8 | usize::from(*b));
        rest = &rest[bytes..];
    }
    (rest.len() >= length).then(|| (tag, &rest[..length], &rest[length..]))
}

/// From when to when an X.509 certificate is valid, in seconds since 1970.
fn validity(certificate: &[u8]) -> Option<(u64, u64)> {
    let (_, certificate, _) = der(certificate)?;
    let (_, mut tbs, _) = der(certificate)?;
    // The version is optional.
    if tbs.first() == Some(&0xa0) {
        tbs = der(tbs)?.2;
    }
    // Serial number, signature algorithm, issuer.
    for _ in 0..3 {
        tbs = der(tbs)?.2;
    }
    let (_, validity, _) = der(tbs)?;
    let (tag, from, rest) = der(validity)?;
    let (end_tag, end, _) = der(rest)?;
    Some((utc(tag, from)?, utc(end_tag, end)?))
}

/// The names that the first certificate of a PEM text is for: its subject alternative names.
pub(crate) fn dns_names(pem: &str) -> Option<Vec<String>> {
    let certificate = CertificateDer::from_pem_slice(pem.as_bytes()).ok()?;
    let (_, certificate, _) = der(&certificate)?;
    let (_, mut tbs, _) = der(certificate)?;
    let mut names = Vec::new();
    // The extensions are the part with the tag [3].
    while let Some((tag, part, rest)) = der(tbs) {
        tbs = rest;
        if tag != 0xa3 {
            continue;
        }
        let (_, mut extensions, _) = der(part)?;
        while let Some((_, extension, rest)) = der(extensions) {
            extensions = rest;
            let (_, id, mut value) = der(extension)?;
            if id != [0x55, 0x1d, 0x11] {
                continue;
            }
            // Whether it is critical comes first, when it is said.
            if value.first() == Some(&0x01) {
                value = der(value)?.2;
            }
            let (_, octets, _) = der(value)?;
            let (_, mut all, _) = der(octets)?;
            while let Some((tag, name, rest)) = der(all) {
                all = rest;
                if tag == 0x82 {
                    names.push(String::from_utf8_lossy(name).into_owned());
                }
            }
        }
    }
    Some(names)
}

/// A UTCTime or GeneralizedTime.
fn utc(tag: u8, time: &[u8]) -> Option<u64> {
    let time = std::str::from_utf8(time).ok()?;
    let (year, rest) = match tag {
        0x17 => {
            let year: u64 = time.get(..2)?.parse().ok()?;
            (year + if year < 50 { 2000 } else { 1900 }, time.get(2..)?)
        }
        0x18 => (time.get(..4)?.parse().ok()?, time.get(4..)?),
        _ => return None,
    };
    let n = |at: usize| rest.get(at..at + 2)?.parse::<u64>().ok();
    Some(seconds(year, n(0)?, n(2)?, n(4)?, n(6)?, n(8)?))
}

/// Seconds since 1970 of a time in UTC (Howard Hinnant's algorithm for the days).
pub(crate) fn seconds(year: u64, month: u64, day: u64, hour: u64, minute: u64, second: u64) -> u64 {
    let year = year - u64::from(month <= 2);
    let yoe = year % 400;
    let doy = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = (year / 400 * 146_097 + doe).saturating_sub(719_468);
    days * 86_400 + hour * 3600 + minute * 60 + second
}

/// `Sun, 06 Nov 1994 08:49:37 GMT`
pub(crate) fn http_date(text: &str) -> Option<u64> {
    let mut words = text.split_whitespace().skip(1);
    let day = words.next()?.parse().ok()?;
    let month = words.next()?;
    let month = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ]
    .iter()
    .position(|m| *m == month)?;
    let year: u64 = words.next()?.parse().ok()?;
    let mut time = words.next()?.split(':').map(|t| t.parse::<u64>().ok());
    let (hour, minute, second) = (time.next()??, time.next()??, time.next()??);
    let real = (1970..10_000).contains(&year)
        && (1..=31).contains(&day)
        && hour < 24
        && minute < 60
        && second <= 60;
    real.then(|| seconds(year, month as u64 + 1, day, hour, minute, second))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(
            http_date("Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(784_111_777)
        );
        assert_eq!(
            http_date("Fri, 15 Jan 2027 08:00:00 GMT"),
            Some(1_800_000_000)
        );
        assert_eq!(http_date("yesterday"), None);
        assert_eq!(http_date("Sun, 00 Nov 1994 08:49:37 GMT"), None);
        let huge = u64::MAX;
        assert_eq!(http_date(&format!("Sun, 06 Nov {huge} 08:49:37 GMT")), None);
        assert_eq!(
            http_date(&format!("Sun, 06 Nov 1994 {huge}:49:37 GMT")),
            None
        );
    }

    fn value(tag: u8, contents: &[u8]) -> Vec<u8> {
        let mut v = vec![tag, 0x82, 0, contents.len() as u8];
        v.extend(contents);
        v
    }

    #[test]
    fn end_of_a_certificate() {
        let empty = value(0x30, &[]);
        let times = [value(0x17, b"260101000000Z"), value(0x17, b"270115080000Z")].concat();
        let tbs = [
            value(0xa0, &[2, 1, 2]),
            value(2, &[1]),
            empty.clone(),
            empty,
            value(0x30, &times),
        ]
        .concat();
        let certificate = value(0x30, &value(0x30, &tbs));
        assert_eq!(validity(&certificate), Some((1_767_225_600, 1_800_000_000)));
        assert_eq!(validity(&certificate[..20]), None);
    }

    #[test]
    fn answers() {
        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n";
        assert_eq!(parse(chunked, false).unwrap().body, "abc");
        assert!(parse(&chunked[..chunked.len() - 5], false).is_none());
        let short = b"HTTP/1.1 404 No\r\nContent-Length: 2\r\n\r\nx";
        assert!(parse(short, false).is_none());
        assert_eq!(parse(short, true).unwrap().status, 404);
    }

    fn file(name: &str) -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/tls")
            .join(name)
    }

    /// Answers one connection with this certificate for chat.example.org.
    fn server(certificate: &str) -> SocketAddr {
        use rustls::pki_types::PrivateKeyDer;
        let chain = CertificateDer::pem_file_iter(file(certificate)).unwrap();
        let chain = chain.map(|c| c.unwrap()).collect();
        let key = PrivateKeyDer::from_pem_file(file("key.pem")).unwrap();
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let at = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let tls = rustls::ServerConnection::new(Arc::new(config)).unwrap();
            let mut tls = StreamOwned::new(tls, stream);
            let mut request = [0; 1024];
            if tls.read(&mut request).is_ok() {
                let _ = tls.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
            }
        });
        at
    }

    #[test]
    fn why_a_certificate_is_refused() {
        let ours = Client::new(Some(&file("ca.pem")), Vec::new()).unwrap();
        let others = Client::new(None, Vec::new()).unwrap();
        let ask = |client: &Client, certificate: &str, name: &str| match client
            .certificate(server(certificate), name)
        {
            Ok(_) => None,
            Err(Failure::Certificate(why, _)) => Some(why),
            Err(e) => panic!("{e:?}"),
        };
        let name = "chat.example.org";
        assert_eq!(ask(&ours, "good.pem", name), None);
        assert_eq!(ask(&ours, "old.pem", name), Some(Rejected::Time));
        assert_eq!(ask(&others, "good.pem", name), Some(Rejected::Untrusted));
        // Whatever else is wrong with it.
        let other = Some(Rejected::OtherName);
        assert_eq!(ask(&ours, "good.pem", "auth.example.org"), other);
        assert_eq!(ask(&others, "old.pem", "auth.example.org"), other);
    }

    #[test]
    fn a_server_that_sends_a_byte_at_a_time() {
        let mut client = Client::new(None, Vec::new()).unwrap();
        client.total = Duration::from_millis(600);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let to = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            // The beginning of a long message, then as slowly as can be.
            let mut next = stream.write_all(&[0x16, 3, 3, 0x40, 0]);
            for _ in 0..50 {
                std::thread::sleep(Duration::from_millis(100));
                next = next.and_then(|()| stream.write_all(&[2]));
            }
        });
        let started = Instant::now();
        assert!(client.certificate(to, "chat.example.org").is_err());
        assert!(started.elapsed() < Duration::from_secs(3));
    }
}
