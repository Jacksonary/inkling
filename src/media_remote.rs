//! Bounded HTTPS image fetching for Rich editing and Reading mode.
//!
//! Exports never call this module. Each request goes directly to a checked
//! public address over HTTPS, with a shared deadline and a hard byte cap.
//! The native image decoder separately bounds dimensions and pixels.

use std::{
    io::{self, Read},
    net::{IpAddr, SocketAddr},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use url::{Host, Url};

const MAX_REMOTE_IMAGE_BYTES: usize = 32 * 1024 * 1024;
const MAX_REDIRECTS: usize = 4;
const FETCH_TIMEOUT: Duration = Duration::from_secs(15);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
// Allow the four Rich and four Reading jobs to run together while bounding
// the number of workers that can remain blocked after the caller times out.
const MAX_FETCH_WORKERS: usize = 8;
static FETCH_WORKERS: AtomicUsize = AtomicUsize::new(0);
const USER_AGENT: &str = "Inkling/0.1 native-reader";

pub(crate) fn fetch_https_image(source: &str) -> io::Result<Vec<u8>> {
    let deadline = Instant::now() + FETCH_TIMEOUT;
    let url = validate_https_url(source)?;
    run_with_deadline(deadline, move || fetch_image(url, deadline, request_image))
}

fn run_with_deadline(
    deadline: Instant,
    fetch: impl FnOnce() -> io::Result<Vec<u8>> + Send + 'static,
) -> io::Result<Vec<u8>> {
    time_left(deadline)?;
    let slot = FetchSlot::acquire()?;
    let (tx, rx) = mpsc::sync_channel(1);
    // System DNS and the TLS handshake can outlast ureq's deadline. Bound
    // the caller's wait and keep the slot until the worker actually exits.
    thread::Builder::new()
        .name("inkling-remote-image".into())
        .spawn(move || {
            let _slot = slot;
            let _ = tx.send(fetch());
        })?;
    match rx.recv_timeout(time_left(deadline)?) {
        Ok(result) => {
            time_left(deadline)?;
            result
        }
        Err(mpsc::RecvTimeoutError::Timeout) => Err(fetch_timeout()),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(io::Error::other(tr!(
            "网络图片下载任务意外结束",
            "The remote image download ended unexpectedly"
        ))),
    }
}

struct FetchSlot;

impl FetchSlot {
    fn acquire() -> io::Result<Self> {
        FETCH_WORKERS
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |active| {
                (active < MAX_FETCH_WORKERS).then_some(active + 1)
            })
            .map(|_| Self)
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::WouldBlock,
                    tr!(
                        "网络图片下载任务过多，请稍后重试",
                        "Too many remote image downloads; try again later"
                    ),
                )
            })
    }
}

impl Drop for FetchSlot {
    fn drop(&mut self) {
        FETCH_WORKERS.fetch_sub(1, Ordering::Relaxed);
    }
}

fn fetch_timeout() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        tr!("网络图片下载超时", "The remote image download timed out"),
    )
}

fn time_left(deadline: Instant) -> io::Result<Duration> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(fetch_timeout());
    }
    Ok(remaining)
}

fn request_image(url: &Url, deadline: Instant) -> io::Result<ureq::Response> {
    // Resolve once per hop. Give ureq those exact addresses so it cannot
    // connect using a second lookup or pass the name to an environment proxy.
    let addresses = url.socket_addrs(|| None).map_err(download_failed)?;
    let addresses = public_addresses(addresses)?;
    let remaining = time_left(deadline)?;
    let agent = ureq::AgentBuilder::new()
        .https_only(true)
        .redirects(0)
        .try_proxy_from_env(false)
        .resolver(move |_: &str| Ok(addresses.clone()))
        .timeout(remaining)
        .timeout_connect(remaining.min(CONNECT_TIMEOUT))
        .user_agent(USER_AGENT)
        .build();
    agent
        .request_url("GET", url)
        .set(
            "Accept",
            "image/png,image/jpeg,image/gif,image/webp,image/svg+xml,image/*;q=0.8",
        )
        .call()
        .map_err(download_failed)
}

fn download_failed(error: impl std::fmt::Display) -> io::Error {
    io::Error::other(trf!(
        "网络图片下载失败：{error}",
        "Could not download the remote image: {error}",
        error = error
    ))
}

fn fetch_image(
    mut url: Url,
    deadline: Instant,
    mut request: impl FnMut(&Url, Instant) -> io::Result<ureq::Response>,
) -> io::Result<Vec<u8>> {
    for redirects in 0..=MAX_REDIRECTS {
        time_left(deadline)?;
        let response = request(&url, deadline);
        time_left(deadline)?;
        let response = response?;
        match response.status() {
            200..=299 => {
                let bytes = read_image(response);
                time_left(deadline)?;
                return bytes;
            }
            301 | 302 | 303 | 307 | 308 => {
                if redirects == MAX_REDIRECTS {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        tr!(
                            "图片链接重定向次数过多",
                            "The image URL redirected too many times"
                        ),
                    ));
                }
                let location = response.header("location").ok_or_else(invalid_redirect)?;
                validate_url_text(location)?;
                let next = url.join(location).map_err(|_| invalid_redirect())?;
                if next.scheme() != "https" {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        tr!(
                            "图片链接被重定向到非 HTTPS 地址",
                            "The image URL was redirected to a non-HTTPS address"
                        ),
                    ));
                }
                validate_host(&next)?;
                url = next;
            }
            _ => return Err(invalid_redirect()),
        }
    }
    unreachable!("the last redirect attempt returns an error")
}

fn invalid_redirect() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        tr!(
            "图片链接的重定向无效",
            "The image URL returned an invalid redirect"
        ),
    )
}

fn read_image(response: ureq::Response) -> io::Result<Vec<u8>> {
    if let Some(length) = response
        .header("content-length")
        .and_then(|value| value.trim().parse::<usize>().ok())
        && length > MAX_REMOTE_IMAGE_BYTES
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            tr!(
                "图片超过 32 MiB 的加载上限",
                "The image exceeds the 32 MiB loading limit"
            ),
        ));
    }
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(MAX_REMOTE_IMAGE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_REMOTE_IMAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            tr!(
                "图片超过 32 MiB 的加载上限",
                "The image exceeds the 32 MiB loading limit"
            ),
        ));
    }
    if bytes.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            tr!(
                "服务器返回了空内容",
                "The server returned an empty response"
            ),
        ));
    }
    Ok(bytes)
}

fn validate_https_url(source: &str) -> io::Result<Url> {
    let source = source.trim();
    if !source
        .get(..8)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"))
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            tr!(
                "阅读模式仅支持通过 HTTPS 加载网络图片",
                "Reading mode only loads remote images over HTTPS"
            ),
        ));
    }
    validate_url_text(source)?;
    let authority = source[8..].split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err(invalid_host());
    }
    let url = Url::parse(source).map_err(|_| invalid_host())?;
    validate_host(&url)?;
    Ok(url)
}

fn validate_url_text(source: &str) -> io::Result<()> {
    if source.is_empty()
        || source.len() > 8 * 1024
        || source
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace() || ch == '\\')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            tr!(
                "图片链接包含无效字符",
                "The image URL contains invalid characters"
            ),
        ));
    }
    Ok(())
}

fn invalid_host() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        tr!(
            "图片链接的主机名无效",
            "The image URL has an invalid host name"
        ),
    )
}

fn private_host() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        tr!(
            "网络图片只允许使用公网地址",
            "Remote images must use public Internet addresses"
        ),
    )
}

fn validate_host(url: &Url) -> io::Result<()> {
    if !url.username().is_empty() || url.password().is_some() {
        return Err(invalid_host());
    }
    match url.host().ok_or_else(invalid_host)? {
        Host::Domain(host) => {
            let host = host.strip_suffix('.').unwrap_or(host);
            if host.split('.').any(str::is_empty) {
                return Err(invalid_host());
            }
            if !host.contains('.')
                || [".localhost", ".local", ".internal", ".home.arpa"]
                    .iter()
                    .any(|suffix| host.ends_with(suffix))
                || host == "home.arpa"
            {
                return Err(private_host());
            }
        }
        Host::Ipv4(ip) if !is_public_ip(ip.into()) => return Err(private_host()),
        Host::Ipv6(ip) if !is_public_ip(ip.into()) => return Err(private_host()),
        _ => {}
    }
    Ok(())
}

fn public_addresses(addresses: Vec<SocketAddr>) -> io::Result<Vec<SocketAddr>> {
    if addresses.is_empty() {
        return Err(invalid_host());
    }
    if addresses.iter().any(|address| !is_public_ip(address.ip())) {
        return Err(private_host());
    }
    Ok(addresses)
}

fn is_public_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !matches!(
                (a, b, c),
                (0 | 10 | 127 | 224..=255, _, _) // this network, private, loopback, multicast/reserved
                | (100, 64..=127, _)              // shared carrier space
                | (169, 254, _)                   // link-local
                | (172, 16..=31, _) | (192, 168, _) // private
                | (192, 0, 0 | 2) | (192, 88, 99)  // special purpose, examples, deprecated relay
                | (198, 18 | 19, _)               // benchmarking
                | (198, 51, 100) | (203, 0, 113)
            ) // documentation
        }
        IpAddr::V6(ip) => {
            let [a, b, ..] = ip.segments();
            // Global unicast, excluding special purpose, transition and documentation ranges.
            (0x2000..=0x3fff).contains(&a)
                && !matches!(
                    (a, b),
                    (0x2001, 0..=0x01ff | 0x0db8) | (0x2002 | 0x3ffe, _) | (0x3fff, 0..=0x0fff)
                )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_safe_https_urls_are_accepted() {
        assert!(validate_https_url("https://example.com/picture.png").is_ok());
        assert!(validate_https_url("http://example.com/picture.png").is_err());
        assert!(validate_https_url("file:///etc/passwd").is_err());
        assert!(validate_https_url("data:image/png;base64,AAAA").is_err());
        assert!(validate_https_url("https://user@example.com/x.png").is_err());
        assert!(validate_https_url("https://example.com/a b.png").is_err());
    }

    #[test]
    fn private_names_and_special_use_addresses_are_rejected() {
        for source in [
            "https://LOCALHOST./x.png",
            "https://example.localhost/x.png",
            "https://example.local/x.png",
            "https://example.home.arpa/x.png",
            "https://127.0.0.1/x.png",
            "https://[::1]/x.png",
        ] {
            assert_eq!(
                validate_https_url(source).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied,
                "{source}"
            );
        }
        for ip in [
            "0.0.0.0",
            "10.1.2.3",
            "100.64.0.1",
            "169.254.1.2",
            "172.31.1.2",
            "192.168.1.2",
            "198.18.1.2",
            "198.51.100.2",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::ffff:192.168.1.2",
            "fc00::1",
            "fe80::1",
            "ff02::1",
            "2001:db8::1",
            "3fff::1",
        ] {
            assert!(!is_public_ip(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn every_dns_answer_must_be_public() {
        // These are only parsed and classified; no resolver or socket is used.
        let public_v4 = "93.184.216.34:443".parse().unwrap();
        let public_v6 = "[2606:2800:220:1::1]:443".parse().unwrap();
        let local = "127.0.0.1:443".parse().unwrap();
        assert_eq!(
            public_addresses(vec![public_v4, public_v6]).unwrap(),
            [public_v4, public_v6]
        );
        assert_eq!(
            public_addresses(vec![public_v4, local]).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(public_addresses(vec![]).is_err());
    }

    fn redirect_to(location: &str) -> ureq::Response {
        format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\n\r\n")
            .parse()
            .unwrap()
    }

    #[test]
    fn redirect_destination_is_checked_before_another_request() {
        let start = validate_https_url("https://images.example/note/image.png").unwrap();
        for location in [
            "http://cdn.example/image.png",
            "//localhost/image.png",
            "https://[::1]/image.png",
            "//name@cdn.example/image.png",
        ] {
            let mut sent = 0;
            let result = fetch_image(start.clone(), Instant::now() + FETCH_TIMEOUT, |url, _| {
                sent += 1;
                assert_eq!(url, &start);
                Ok(redirect_to(location))
            });
            assert!(result.is_err(), "{location}");
            assert_eq!(sent, 1, "{location}");
        }
    }

    #[test]
    fn relative_and_cross_host_https_redirects_share_a_deadline() {
        let start = validate_https_url("https://images.example/note/image.png").unwrap();
        let deadline = Instant::now() + FETCH_TIMEOUT;
        let mut visited = Vec::new();
        let bytes = fetch_image(start, deadline, |url, hop_deadline| {
            assert_eq!(hop_deadline, deadline);
            visited.push(url.to_string());
            Ok(match visited.len() {
                1 => redirect_to("../thumb.png"),
                2 => redirect_to("//cdn.example/image.png"),
                3 => ureq::Response::new(200, "OK", "fake image data").unwrap(),
                _ => panic!("unexpected request"),
            })
        })
        .unwrap();
        assert_eq!(bytes, b"fake image data");
        assert_eq!(
            visited,
            [
                "https://images.example/note/image.png",
                "https://images.example/thumb.png",
                "https://cdn.example/image.png"
            ]
        );
    }

    #[test]
    fn fetch_stops_at_the_redirect_limit_or_expired_deadline() {
        let start = validate_https_url("https://images.example/first.png").unwrap();
        let mut sent = 0;
        let result = fetch_image(start.clone(), Instant::now() + FETCH_TIMEOUT, |_, _| {
            sent += 1;
            Ok(redirect_to("/image.png"))
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(sent, MAX_REDIRECTS + 1);

        let result = fetch_image(start, Instant::now(), |_, _| {
            panic!("expired fetch made a request")
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn caller_times_out_while_a_worker_is_still_blocked() {
        let (release, blocked) = mpsc::channel();
        let (finished, completion) = mpsc::channel();
        let result = run_with_deadline(Instant::now() + Duration::from_millis(50), move || {
            let _ = blocked.recv_timeout(Duration::from_secs(2));
            let _ = finished.send(());
            Ok(vec![1])
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert_eq!(completion.try_recv(), Err(mpsc::TryRecvError::Empty));
        release.send(()).unwrap();
        completion.recv_timeout(Duration::from_secs(2)).unwrap();
    }
}
