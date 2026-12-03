//! A small HTTP client for feeds, web pages, and images.
//!
//! Wraps a shared `ureq` agent with Brook's user agent, timeouts, a size
//! cap, and conditional requests. Responses are read fully into memory;
//! nothing Brook downloads is large.

use std::time::Duration;

use ureq::ResponseExt;
use ureq::config::ConfigBuilder;
use ureq::typestate::AgentScope;

use crate::error::{Error, Result};
use crate::store::HttpCache;

/// The `User-Agent` Brook sends. Some sites refuse requests without one.
pub const USER_AGENT: &str =
    concat!("Brook/", env!("CARGO_PKG_VERSION"), " (+https://github.com/dyascj/brook)");

/// What feed requests accept, most specific first.
pub const ACCEPT_FEED: &str = "application/rss+xml, application/atom+xml, application/feed+json, \
     application/xml;q=0.9, text/xml;q=0.9, application/json;q=0.8, */*;q=0.5";

/// What page requests accept.
pub const ACCEPT_HTML: &str = "text/html, application/xhtml+xml;q=0.9, */*;q=0.5";

/// The largest feed, page, or image Brook reads.
const MAX_BODY_BYTES: u64 = 25 * 1024 * 1024;

/// The largest download, for app updates.
const MAX_DOWNLOAD_BYTES: u64 = 500 * 1024 * 1024;

/// A fetched document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    /// The address after redirects.
    pub url: String,
    /// The `Content-Type` header's media type, lowercased, without parameters.
    pub content_type: Option<String>,
    /// The raw body.
    pub body: Vec<u8>,
    /// Validators to send next time.
    pub cache: HttpCache,
}

impl Page {
    /// Whether the server says this is HTML.
    pub fn is_html(&self) -> bool {
        self.content_type.as_deref().is_some_and(|t| t == "text/html" || t == "application/xhtml+xml")
    }

    /// The body as text. Invalid UTF-8 is replaced rather than rejected.
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// The result of a conditional request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fetched {
    /// The server answered `304 Not Modified`.
    NotModified,
    /// A fresh copy.
    Page(Page),
}

/// A cloneable, thread-safe HTTP client.
#[derive(Clone, Debug)]
pub struct Client {
    agent: ureq::Agent,
    max_body: u64,
}

impl Default for Client {
    fn default() -> Self {
        Self::new(Duration::from_secs(20))
    }
}

impl Client {
    /// A client whose requests give up after `timeout`, for feeds, pages,
    /// and images.
    pub fn new(timeout: Duration) -> Self {
        Self { agent: feed_config(timeout).build().into(), max_body: MAX_BODY_BYTES }
    }

    /// Like [`Client::new`], but every request goes through `proxy`, or
    /// straight to the server when it is `None`, whatever the environment's
    /// proxy variables say.
    ///
    /// `proxy` is `scheme://[user:password@]host[:port]` with an `http`,
    /// `https`, `socks4`, `socks4a`, `socks5`, or `socks5h` scheme. `bypass`
    /// is a comma-separated list of hosts reached directly: `*` for all,
    /// `.suffix` or `*suffix`, `prefix.` or `prefix*`, or an exact host name,
    /// ignoring case. Other entries, such as CIDR ranges or `host:port`, are
    /// taken as host names and so never match.
    pub fn with_proxy(timeout: Duration, proxy: Option<&str>, bypass: &str) -> Result<Self> {
        let proxy = proxy.map(|url| proxy_with_bypass(url, bypass)).transpose()?;
        Ok(Self { agent: feed_config(timeout).proxy(proxy).build().into(), max_body: MAX_BODY_BYTES })
    }

    /// A client for large downloads: no limit on the whole transfer, so a
    /// slow connection still finishes, but it gives up when the connection
    /// stalls for `stall`.
    pub fn for_downloads(stall: Duration) -> Self {
        let agent = ureq::Agent::config_builder()
            .user_agent(USER_AGENT)
            .timeout_connect(Some(stall))
            .timeout_recv_response(Some(stall))
            .timeout_per_read(Some(stall))
            .max_redirects(10)
            .build()
            .into();
        Self { agent, max_body: MAX_DOWNLOAD_BYTES }
    }

    /// Fetches `url` unconditionally.
    pub fn get(&self, url: &str, accept: &str) -> Result<Page> {
        match self.get_if_changed(url, accept, &HttpCache::default())? {
            Fetched::Page(page) => Ok(page),
            Fetched::NotModified => Err(Error::Status { status: 304 }),
        }
    }

    /// Fetches `url`, sending `cache`'s validators so an unchanged document
    /// comes back as [`Fetched::NotModified`].
    pub fn get_if_changed(&self, url: &str, accept: &str, cache: &HttpCache) -> Result<Fetched> {
        let parsed = url::Url::parse(url).map_err(|_| Error::InvalidUrl(url.to_owned()))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(Error::InvalidUrl(url.to_owned()));
        }
        let mut request = self.agent.get(url).header("Accept", accept);
        if let Some(etag) = &cache.etag {
            request = request.header("If-None-Match", etag);
        }
        if let Some(modified) = &cache.last_modified {
            request = request.header("If-Modified-Since", modified);
        }
        let mut response = request.call().map_err(Error::from)?;
        if response.status() == 304 {
            return Ok(Fetched::NotModified);
        }
        let header = |name: &str| {
            response.headers().get(name).and_then(|value| value.to_str().ok()).map(str::to_owned)
        };
        let cache = HttpCache { etag: header("etag"), last_modified: header("last-modified") };
        let content_type = header("content-type")
            .and_then(|value| value.split(';').next().map(|t| t.trim().to_ascii_lowercase()))
            .filter(|t| !t.is_empty());
        let final_url = response.get_uri().to_string();
        let body = response
            .body_mut()
            .with_config()
            .limit(self.max_body)
            .read_to_vec()
            .map_err(|error| Error::Network(error.to_string()))?;
        Ok(Fetched::Page(Page { url: final_url, content_type, body, cache }))
    }
}

/// The agent settings for feeds, pages, and images.
fn feed_config(timeout: Duration) -> ConfigBuilder<AgentScope> {
    ureq::Agent::config_builder().user_agent(USER_AGENT).timeout_global(Some(timeout)).max_redirects(10)
}

/// `url` as a proxy that skips the hosts in `bypass`. `ureq::Proxy::new`
/// takes no bypass list, so the parsed parts go through its builder.
fn proxy_with_bypass(url: &str, bypass: &str) -> Result<ureq::Proxy> {
    // The address may carry credentials, so errors never repeat it.
    let invalid = || Error::InvalidUrl("the proxy address".to_owned());
    let parsed = ureq::Proxy::new(url).map_err(|_| invalid())?;
    // An unreadable port reads as none, which would silently mean the default.
    let authority = parsed.uri().authority().ok_or_else(invalid)?;
    let host_port = authority.as_str().rsplit('@').next().unwrap_or_default();
    if host_port != authority.host() && authority.port_u16().is_none() {
        return Err(invalid());
    }
    let mut builder = ureq::Proxy::builder(parsed.protocol()).host(parsed.host()).port(parsed.port());
    if let Some(username) = parsed.username() {
        builder = builder.username(username);
    }
    if let Some(password) = parsed.password() {
        builder = builder.password(password);
    }
    for entry in bypass.split(',').map(str::trim).filter(|entry| !entry.is_empty()) {
        builder = builder.no_proxy(entry);
    }
    builder.build().map_err(|_| invalid())
}

#[cfg(test)]
mod tests {
    use std::io::{self, Read, Write};
    use std::net::{Shutdown, TcpListener, TcpStream};
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;

    use super::*;
    use crate::testing::{Route, TestServer};

    /// A local proxy that speaks HTTP `CONNECT`, SOCKS4/4a, and SOCKS5,
    /// told apart by the first byte a client sends. It records each target as
    /// the client named it, so a host name means the proxy resolved it, but
    /// only ever connects to the test server it was started for. It serves
    /// one connection at a time until [`TestProxy::finish`].
    struct TestProxy {
        addr: String,
        targets: Arc<Mutex<Vec<String>>>,
        stop: Arc<AtomicBool>,
        listener: thread::JoinHandle<()>,
    }

    impl TestProxy {
        fn start(server: &TestServer) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap().to_string();
            let upstream = authority(server);
            let (targets, stop) = (Arc::new(Mutex::new(vec![])), Arc::new(AtomicBool::new(false)));
            let (record, stopped) = (targets.clone(), stop.clone());
            let listener = thread::spawn(move || {
                for stream in listener.incoming() {
                    if stopped.load(Ordering::SeqCst) {
                        break;
                    }
                    if let Ok(stream) = stream {
                        let _ = tunnel(stream, &upstream, &record);
                    }
                }
            });
            Self { addr, targets, stop, listener }
        }

        fn url(&self, scheme: &str) -> String {
            format!("{scheme}://{}", self.addr)
        }

        /// Stops the proxy and returns the targets clients asked for.
        fn finish(self) -> Vec<String> {
            self.stop.store(true, Ordering::SeqCst);
            // Wakes the listener so it sees the flag.
            let _ = TcpStream::connect(&self.addr);
            self.listener.join().unwrap();
            self.targets.lock().unwrap().clone()
        }
    }

    fn tunnel(mut client: TcpStream, upstream: &str, record: &Mutex<Vec<String>>) -> io::Result<()> {
        let first = read_bytes(&mut client, 1)?[0];
        let (target, reply) = match first {
            5 => socks5(&mut client)?,
            4 => socks4(&mut client)?,
            _ => http_connect(&mut client, first)?,
        };
        record.lock().unwrap().push(target);
        let mut server = TcpStream::connect(upstream)?;
        client.write_all(&reply)?;
        let (mut from_client, mut to_server) = (client.try_clone()?, server.try_clone()?);
        let upload = thread::spawn(move || io::copy(&mut from_client, &mut to_server));
        let download = io::copy(&mut server, &mut client);
        // The server closes after its response; closing the client ends the upload too.
        let _ = client.shutdown(Shutdown::Both);
        let _ = upload.join();
        download.map(drop)
    }

    fn http_connect(client: &mut TcpStream, first: u8) -> io::Result<(String, Vec<u8>)> {
        let mut head = vec![first];
        while !head.ends_with(b"\r\n\r\n") {
            head.push(read_bytes(client, 1)?[0]);
        }
        let head = String::from_utf8_lossy(&head);
        let target = head.strip_prefix("CONNECT ").and_then(|rest| rest.split(' ').next());
        let target = target.ok_or_else(|| io::Error::other(format!("not a CONNECT: {head}")))?;
        Ok((target.to_owned(), b"HTTP/1.1 200 Connection established\r\n\r\n".to_vec()))
    }

    fn socks5(client: &mut TcpStream) -> io::Result<(String, Vec<u8>)> {
        let methods = read_bytes(client, 1)?[0];
        read_bytes(client, methods.into())?;
        client.write_all(&[5, 0])?;
        let request = read_bytes(client, 4)?;
        let host = match request[3] {
            1 => read_bytes(client, 4)?.iter().map(u8::to_string).collect::<Vec<_>>().join("."),
            3 => {
                let len = read_bytes(client, 1)?[0];
                String::from_utf8_lossy(&read_bytes(client, len.into())?).into_owned()
            }
            kind => return Err(io::Error::other(format!("address kind {kind}"))),
        };
        let port = read_bytes(client, 2)?;
        Ok((format!("{host}:{}", u16::from_be_bytes([port[0], port[1]])), vec![5, 0, 0, 1, 0, 0, 0, 0, 0, 0]))
    }

    fn socks4(client: &mut TcpStream) -> io::Result<(String, Vec<u8>)> {
        let request = read_bytes(client, 7)?;
        let port = u16::from_be_bytes([request[1], request[2]]);
        let ip = &request[3..7];
        read_until_nul(client)?; // user id
        // SOCKS4A: an address of 0.0.0.x with x > 0 means a host name follows.
        let host = if ip[..3] == [0, 0, 0] && ip[3] != 0 {
            read_until_nul(client)?
        } else {
            ip.iter().map(u8::to_string).collect::<Vec<_>>().join(".")
        };
        Ok((format!("{host}:{port}"), vec![0, 90, 0, 0, 0, 0, 0, 0]))
    }

    fn read_bytes(stream: &mut TcpStream, len: usize) -> io::Result<Vec<u8>> {
        let mut bytes = vec![0; len];
        stream.read_exact(&mut bytes)?;
        Ok(bytes)
    }

    fn read_until_nul(stream: &mut TcpStream) -> io::Result<String> {
        let mut bytes = vec![];
        loop {
            match read_bytes(stream, 1)?[0] {
                0 => return Ok(String::from_utf8_lossy(&bytes).into_owned()),
                byte => bytes.push(byte),
            }
        }
    }

    /// `host:port` of a test server.
    fn authority(server: &TestServer) -> String {
        server.url("").trim_start_matches("http://").to_owned()
    }

    fn proxied(proxy: &str, bypass: &str) -> Client {
        Client::with_proxy(Duration::from_secs(5), Some(proxy), bypass).unwrap()
    }

    #[test]
    fn fetches_with_validators_and_content_type() {
        let server = TestServer::start(vec![
            Route::new("/feed", "<rss/>")
                .header("Content-Type", "application/rss+xml; charset=utf-8")
                .header("ETag", "\"v1\"")
                .header("Last-Modified", "Mon, 02 Jun 2025 10:00:00 GMT"),
        ]);
        let client = Client::default();
        let page = client.get(&server.url("/feed"), ACCEPT_FEED).unwrap();
        assert_eq!(page.text(), "<rss/>");
        assert_eq!(page.content_type.as_deref(), Some("application/rss+xml"));
        assert_eq!(page.cache.etag.as_deref(), Some("\"v1\""));
        assert_eq!(page.cache.last_modified.as_deref(), Some("Mon, 02 Jun 2025 10:00:00 GMT"));
        assert!(!page.is_html());

        let again = client.get_if_changed(&server.url("/feed"), ACCEPT_FEED, &page.cache).unwrap();
        assert_eq!(again, Fetched::NotModified);
    }

    #[test]
    fn follows_redirects_and_reports_the_final_url() {
        let server = TestServer::start(vec![
            Route::new("/old", "").status(301).header("Location", "/new"),
            Route::new("/new", "<html></html>").header("Content-Type", "text/html"),
        ]);
        let page = Client::default().get(&server.url("/old"), ACCEPT_HTML).unwrap();
        assert_eq!(page.url, server.url("/new"));
        assert!(page.is_html());
    }

    #[test]
    fn download_clients_fetch_too() {
        let server = TestServer::start(vec![Route::new("/big", vec![7u8; 64 * 1024])]);
        let page = Client::for_downloads(Duration::from_secs(5)).get(&server.url("/big"), "*/*").unwrap();
        assert_eq!(page.body.len(), 64 * 1024);
    }

    #[test]
    fn errors_are_typed() {
        let server = TestServer::start(vec![]);
        let client = Client::default();
        assert!(matches!(
            client.get(&server.url("/missing"), ACCEPT_HTML),
            Err(Error::Status { status: 404 })
        ));
        assert!(matches!(client.get("ftp://example.com/", ACCEPT_HTML), Err(Error::InvalidUrl(_))));
        assert!(matches!(client.get("not a url", ACCEPT_HTML), Err(Error::InvalidUrl(_))));
        // Nothing listens on port 9 (discard) in a test sandbox.
        assert!(matches!(client.get("http://127.0.0.1:9/", ACCEPT_HTML), Err(Error::Network(_))));
    }

    #[test]
    fn requests_go_through_the_given_proxy() {
        let server = TestServer::start(vec![Route::new("/feed", "<rss/>")]);
        let proxy = TestProxy::start(&server);
        let page = proxied(&proxy.url("http"), "").get(&server.url("/feed"), ACCEPT_FEED).unwrap();
        assert_eq!(page.text(), "<rss/>");
        assert_eq!(proxy.finish(), [authority(&server)]);
    }

    /// The environment's proxy reaches only a child test process: this crate
    /// forbids `unsafe`, which `std::env::set_var` needs.
    #[test]
    fn direct_clients_ignore_the_proxy_environment() {
        const URLS: &str = "BROOK_TEST_PROXY_URLS";
        if let Ok(urls) = std::env::var(URLS) {
            let (direct, plain) = urls.split_once(' ').unwrap();
            Client::with_proxy(Duration::from_secs(5), None, "").unwrap().get(direct, ACCEPT_FEED).unwrap();
            // Proves the variable is in effect: the plain constructor still reads it.
            Client::new(Duration::from_secs(5)).get(plain, ACCEPT_FEED).unwrap();
            return;
        }
        let direct = TestServer::start(vec![Route::new("/feed", "<rss/>")]);
        let plain = TestServer::start(vec![Route::new("/feed", "<rss/>")]);
        let proxy = TestProxy::start(&plain);
        let mut child = Command::new(std::env::current_exe().unwrap());
        child.args(["http::tests::direct_clients_ignore_the_proxy_environment", "--exact", "--quiet"]);
        for name in
            ["ALL_PROXY", "all_proxy", "HTTPS_PROXY", "HTTP_PROXY", "http_proxy", "NO_PROXY", "no_proxy"]
        {
            child.env_remove(name);
        }
        let status = child
            .env("https_proxy", proxy.url("http"))
            .env(URLS, format!("{} {}", direct.url("/feed"), plain.url("/feed")))
            .stdout(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(proxy.finish(), [authority(&plain)]);
    }

    #[test]
    fn bypassed_hosts_skip_the_proxy() {
        let server = TestServer::start(vec![Route::new("/feed", "<rss/>")]);
        let named = server.url("/feed").replace("127.0.0.1", "localhost");
        let proxy = TestProxy::start(&server);
        for bypass in ["*host", ".example.com, local*", "LOCALHOST"] {
            let page = proxied(&proxy.url("http"), bypass).get(&named, ACCEPT_FEED).unwrap();
            assert_eq!(page.text(), "<rss/>", "{bypass}");
        }
        assert_eq!(proxy.finish(), Vec::<String>::new());

        // ureq reads these as host names, so they never match.
        let proxy = TestProxy::start(&server);
        let port_entry = authority(&server);
        for bypass in ["127.0.0.0/8", port_entry.as_str()] {
            proxied(&proxy.url("http"), bypass).get(&server.url("/feed"), ACCEPT_FEED).unwrap();
        }
        assert_eq!(proxy.finish(), [authority(&server), authority(&server)]);
    }

    #[test]
    fn socks_proxies_resolve_host_names() {
        let server = TestServer::start(vec![Route::new("/feed", "<rss/>")]);
        let named = server.url("/feed").replace("127.0.0.1", "localhost");
        for scheme in ["socks5h", "socks4a"] {
            let proxy = TestProxy::start(&server);
            let page = proxied(&proxy.url(scheme), "").get(&named, ACCEPT_FEED).unwrap();
            assert_eq!(page.text(), "<rss/>", "{scheme}");
            assert_eq!(proxy.finish(), [authority(&server).replace("127.0.0.1", "localhost")], "{scheme}");
        }
    }

    #[test]
    fn proxy_ports_default_only_when_left_out() {
        for (url, host, port) in [
            ("http://proxy.invalid", "proxy.invalid", 80),
            ("socks5h://proxy.invalid", "proxy.invalid", 1080),
            ("http://user:password@proxy.invalid:3128", "proxy.invalid", 3128),
            ("http://[::1]:8080", "[::1]", 8080),
            ("http://[::1]", "[::1]", 80),
        ] {
            let client = Client::with_proxy(Duration::from_secs(5), Some(url), "").unwrap();
            let proxy = client.agent.config().proxy().unwrap();
            assert_eq!((proxy.host(), proxy.port()), (host, port), "{url}");
        }
        let direct = Client::with_proxy(Duration::from_secs(5), None, "*").unwrap();
        assert!(direct.agent.config().proxy().is_none());
    }

    #[test]
    fn bad_proxy_addresses_fail_without_repeating_them() {
        for url in [
            "ftp://user:TEST_ONLY_SECRET@proxy.invalid:21",
            "ftp://proxy.invalid:21/?token=TEST_ONLY_SECRET",
            "http://user:TEST_ONLY_SECRET@proxy.invalid:80:80",
            "http://user:TEST_ONLY_SECRET@",
            "http://proxy.invalid:70000",
            "http://proxy.invalid:http",
        ] {
            let error = Client::with_proxy(Duration::from_secs(5), Some(url), "").unwrap_err();
            assert!(matches!(error, Error::InvalidUrl(_)), "{url}");
            for shown in [error.to_string(), format!("{error:?}")] {
                assert!(!shown.contains("TEST_ONLY") && !shown.contains("invalid:"), "{url}: {shown}");
            }
        }
    }
}
