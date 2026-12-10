use std::{
    convert::Infallible,
    fs::Permissions,
    io, net,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};

use anyhow::{anyhow, bail};
use http_body_util::{BodyExt, Full, combinators::BoxBody};
use hyper::{
    Method, Request, Response, StatusCode, Uri,
    body::{Bytes, Incoming},
    client, header,
    http::uri::Scheme,
    server,
    service::service_fn,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::{
    io::{AsyncRead, AsyncWrite, copy_bidirectional},
    net::{TcpStream, UnixListener},
    task::JoinSet,
    time::{Instant, sleep, timeout, timeout_at},
};
use tracing::{debug, info, warn};
use uuid::Uuid;

use super::policy::{AllowedTarget, EgressPolicy, Host, split_port};

pub(super) const PROXY_PROBE_HOST: &str = "egress-proxy";

const MAX_HEAD_BYTES: usize = 8 * 1024;
const MAX_CONCURRENT_CONNECTIONS: usize = 256;
const HEADERS_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

const ACCEPT_RETRY: Duration = Duration::from_millis(50);

type ProxyResponse = Response<BoxBody<Bytes, hyper::Error>>;

pub(super) struct Egress {
    run: Uuid,
    policy: EgressPolicy,
    address: PathBuf,
    listener: UnixListener,
}

impl Egress {
    pub(super) async fn bind_at(runtime: &Path, policy: EgressPolicy) -> io::Result<Self> {
        let run = Uuid::now_v7();
        let dir = runtime.join("johnnie");
        let address = dir.join(format!("{run}.sock"));
        std::os::unix::net::SocketAddr::from_pathname(&address).map_err(|err| {
            io::Error::new(
                err.kind(),
                format!("invalid egress socket path {}: {err}", address.display()),
            )
        })?;
        match tokio::fs::DirBuilder::new().mode(0o700).create(&dir).await {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                let metadata = tokio::fs::symlink_metadata(&dir).await?;
                if !metadata.is_dir() {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!("{} is not a directory", dir.display()),
                    ));
                }
                if metadata.permissions().mode() & 0o777 != 0o700 {
                    tokio::fs::set_permissions(&dir, Permissions::from_mode(0o700)).await?;
                }
            }
            Err(err) => return Err(err),
        }
        let listener = UnixListener::bind(&address)?;
        let egress = Self {
            run,
            policy,
            address,
            listener,
        };
        tokio::fs::set_permissions(&egress.address, Permissions::from_mode(0o600)).await?;
        Ok(egress)
    }

    pub(super) fn address(&self) -> &Path {
        &self.address
    }

    pub(super) async fn serve_connections(&self) -> ! {
        let run = self.run;
        let mut open = JoinSet::new();
        loop {
            tokio::select! {
                accepted = self.listener.accept(), if open.len() < MAX_CONCURRENT_CONNECTIONS => match accepted {
                    Ok((sandbox, _)) => {
                        let policy = self.policy.clone();
                        open.spawn(async move {
                            if let Err(err) = handle_connection(run, &policy, sandbox).await {
                                debug!(%run, "sandbox egress connection ended ({err:#})");
                            }
                        });
                    }

                    Err(err) => {
                        warn!(%run, "sandbox egress could not accept ({err:#})");
                        sleep(ACCEPT_RETRY).await;
                    }
                },
                Some(_) = open.join_next(), if !open.is_empty() => {}
            }
        }
    }
}

impl Drop for Egress {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.address);
    }
}

async fn handle_connection<S>(run: Uuid, policy: &EgressPolicy, sandbox: S) -> hyper::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    // scope the upstream drivers and CONNECT tunnels to this client connection
    let tasks = Mutex::new(JoinSet::new());
    let service = service_fn(|request| async {
        Ok::<_, Infallible>(handle_request(run, policy, &tasks, request).await)
    });
    server::conn::http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(HEADERS_TIMEOUT)
        .max_buf_size(MAX_HEAD_BYTES)
        .half_close(true)
        .auto_date_header(false)
        .serve_connection(TokioIo::new(sandbox), service)
        .with_upgrades()
        .await?;
    let mut tasks = tasks
        .into_inner()
        .expect("proxy tasks lock is never poisoned");
    while tasks.join_next().await.is_some() {}
    Ok(())
}

async fn handle_request(
    run: Uuid,
    policy: &EgressPolicy,
    tasks: &Mutex<JoinSet<()>>,
    mut request: Request<Incoming>,
) -> ProxyResponse {
    if strip_hop_headers(request.headers_mut()).is_err() {
        return reply(StatusCode::BAD_REQUEST, "Invalid Connection header.");
    }
    if request.method() == Method::OPTIONS
        && request.uri() == "*"
        && request
            .headers()
            .get(header::HOST)
            .is_some_and(|host| host == PROXY_PROBE_HOST)
    {
        let mut response = reply(StatusCode::NO_CONTENT, "");
        response.headers_mut().insert(
            header::CONNECTION,
            header::HeaderValue::from_static("close"),
        );
        return response;
    }
    let (host, port) = match request_target(&request) {
        Ok(target) => target,
        Err(why) => return reply(StatusCode::BAD_REQUEST, why.to_string()),
    };
    let mut origin = match open_target(run, policy, request.method(), host, port).await {
        Ok(origin) => origin,
        Err(response) => return response,
    };
    if request.method() == Method::CONNECT {
        let upgrade = hyper::upgrade::on(&mut request);
        spawn(tasks, async move {
            if let Ok(upgraded) = upgrade.await {
                let _ = copy_bidirectional(&mut TokioIo::new(upgraded), &mut origin).await;
            }
        });
        return reply(StatusCode::OK, "");
    }
    match forward_http(tasks, request, origin).await {
        Ok(response) if response.status() != StatusCode::SWITCHING_PROTOCOLS => response,
        Ok(_) => reply(
            StatusCode::BAD_GATEWAY,
            "The origin attempted an unsupported upgrade.",
        ),
        Err(err) => {
            debug!(%run, %err, "sandbox egress HTTP exchange failed");
            reply(StatusCode::BAD_GATEWAY, "")
        }
    }
}

fn spawn(tasks: &Mutex<JoinSet<()>>, task: impl Future<Output = ()> + Send + 'static) {
    let mut tasks = tasks.lock().expect("proxy tasks lock is never poisoned");
    while tasks.try_join_next().is_some() {}
    tasks.spawn(task);
}

async fn forward_http(
    tasks: &Mutex<JoinSet<()>>,
    mut request: Request<Incoming>,
    origin: TcpStream,
) -> hyper::Result<ProxyResponse> {
    let (mut sender, connection) = client::conn::http1::handshake(TokioIo::new(origin)).await?;
    spawn(tasks, async move {
        let _ = connection.await;
    });

    let path = request
        .uri()
        .path_and_query()
        .cloned()
        .map(Uri::from)
        .unwrap_or(Uri::from_static("/"));
    *request.uri_mut() = path;

    request.headers_mut().insert(
        header::CONNECTION,
        header::HeaderValue::from_static("close"),
    );

    let mut response = sender.send_request(request).await?;
    if strip_hop_headers(response.headers_mut()).is_err() {
        return Ok(reply(
            StatusCode::BAD_GATEWAY,
            "Invalid upstream Connection header.",
        ));
    }
    Ok(response.map(BodyExt::boxed))
}

const HOP_HEADERS: [header::HeaderName; 9] = [
    header::CONNECTION,
    header::HeaderName::from_static("keep-alive"),
    header::HeaderName::from_static("proxy-connection"),
    header::PROXY_AUTHORIZATION,
    header::PROXY_AUTHENTICATE,
    header::TE,
    header::TRAILER,
    header::TRANSFER_ENCODING,
    header::UPGRADE,
];

fn strip_hop_headers(headers: &mut header::HeaderMap) -> Result<(), header::InvalidHeaderName> {
    let nominated = headers
        .get_all(header::CONNECTION)
        .iter()
        .flat_map(|value| value.as_bytes().split(|&byte| byte == b','))
        .map(<[u8]>::trim_ascii)
        .filter(|name| !name.is_empty())
        .map(header::HeaderName::from_bytes)
        .collect::<Result<Vec<_>, _>>()?;
    for name in nominated {
        if !matches!(name, header::HOST | header::CONTENT_LENGTH) {
            headers.remove(name);
        }
    }
    for name in HOP_HEADERS {
        headers.remove(name);
    }
    Ok(())
}

fn reply(status: StatusCode, body: impl Into<Bytes>) -> ProxyResponse {
    let mut response = Response::new(
        Full::new(body.into())
            .map_err(|never| match never {})
            .boxed(),
    );
    *response.status_mut() = status;
    response
}

#[expect(
    clippy::result_large_err,
    reason = "The caller returns the HTTP response directly"
)]
async fn open_target(
    run: Uuid,
    policy: &EgressPolicy,
    method: &Method,
    host: Host,
    port: u16,
) -> Result<TcpStream, ProxyResponse> {
    let target = format!("{host}:{port}");
    let Some(allowed) = policy.authorize(host, port) else {
        info!(%run, %method, %target, "sandbox egress denied");
        return Err(refusal(policy, &target, ""));
    };
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    let addrs: Vec<_> = match &allowed {
        AllowedTarget::Ip(addr) => vec![*addr],
        AllowedTarget::Name { host, port, .. } => {
            match timeout_at(deadline, tokio::net::lookup_host((host.as_str(), *port))).await {
                Ok(Ok(addrs)) => addrs.collect(),
                Ok(Err(err)) => {
                    warn!(%run, %target, "sandbox egress could not resolve ({err:#})");
                    return Err(reply(StatusCode::BAD_GATEWAY, ""));
                }
                Err(_) => {
                    warn!(%run, %target, "sandbox egress timed out resolving");
                    return Err(reply(StatusCode::GATEWAY_TIMEOUT, ""));
                }
            }
        }
    };

    let (permitted, denied): (Vec<_>, Vec<_>) = addrs
        .into_iter()
        .partition(|addr| allowed.allows_ip(addr.ip()));
    if permitted.is_empty() {
        if denied.is_empty() {
            // no addresses at all is a failed resolution, not a policy refusal
            warn!(%run, %target, "sandbox egress resolved the target to no address");
            return Err(reply(StatusCode::BAD_GATEWAY, ""));
        }
        let addrs = denied
            .iter()
            .map(|addr| addr.ip().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        info!(%run, %target, %addrs, "sandbox egress denied a resolved address");
        let noun = if denied.len() == 1 {
            "an address"
        } else {
            "addresses"
        };
        return Err(refusal(
            policy,
            &target,
            &format!(", which resolves only to {addrs} — {noun} a name's rule never opens"),
        ));
    }
    match connect_any(
        permitted,
        deadline.saturating_duration_since(Instant::now()),
    )
    .await
    {
        Ok((addr, stream)) => {
            debug!(%run, %method, %target, %addr, "sandbox egress allowed");
            Ok(stream)
        }
        Err(err) => {
            warn!(%run, %target, "sandbox egress could not connect ({err:#})");
            Err(reply(connect_status(&err), ""))
        }
    }
}

async fn connect_any(
    addrs: impl IntoIterator<Item = net::SocketAddr>,
    connect_timeout: Duration,
) -> io::Result<(net::SocketAddr, TcpStream)> {
    let attempts: Vec<_> = addrs
        .into_iter()
        .map(|addr| Box::pin(async move { TcpStream::connect(addr).await.map(|s| (addr, s)) }))
        .collect();
    if attempts.is_empty() {
        return Err(io::Error::other("no addresses to connect to"));
    }
    let (connected, _) = timeout(connect_timeout, futures::future::select_ok(attempts))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "connect timed out"))??;
    Ok(connected)
}

fn connect_status(err: &io::Error) -> StatusCode {
    match err.kind() {
        io::ErrorKind::TimedOut => StatusCode::GATEWAY_TIMEOUT,
        _ => StatusCode::BAD_GATEWAY,
    }
}

// a refusal this process issued must not masquerade as the host's own 403:
// Proxy-Status names the process that refused, the body names the target and
// the policy the command broke
fn refusal(policy: &EgressPolicy, target: &str, why: &str) -> ProxyResponse {
    let body = format!(
        "egress-proxy: the egress policy of this run does not open {target}{why}; it opens {policy}\n"
    );
    let mut response = reply(StatusCode::FORBIDDEN, body);
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    headers.insert(
        header::HeaderName::from_static("proxy-status"),
        header::HeaderValue::from_static(
            "egress-proxy; error=proxy_declined_request; details=\"egress policy\"",
        ),
    );
    response
}

fn request_target<B>(request: &Request<B>) -> anyhow::Result<(Host, u16)> {
    let uri = request.uri();
    let target = uri
        .authority()
        .ok_or_else(|| anyhow!("the request target has no authority"))?;
    if request.method() == Method::CONNECT {
        if uri.scheme().is_some() || uri.path_and_query().is_some() {
            bail!("CONNECT requires an authority-form target");
        }
        return authority(target.as_str(), None);
    }
    if uri.scheme() != Some(&Scheme::HTTP) {
        bail!("HTTP forwarding requires an absolute http:// target; use CONNECT for HTTPS");
    }
    let destination = authority(target.as_str(), Some(80))?;
    let mut hosts = request.headers().get_all(header::HOST).iter();
    let host = hosts
        .next()
        .ok_or_else(|| anyhow!("the request carries no Host"))?;
    let host = host
        .to_str()
        .map_err(|_| anyhow!("the request carries an invalid Host"))?;
    let (header_host, header_port) = authority(host, Some(80))?;
    if hosts.next().is_some()
        || header_port != destination.1
        || !header_host.matches(&destination.0)
    {
        bail!("Host does not uniquely match the request target");
    }
    Ok(destination)
}

fn authority(target: &str, standard_port: Option<u16>) -> anyhow::Result<(Host, u16)> {
    let (host, port) = split_port(target)?;
    let host =
        Host::parse(host).ok_or_else(|| anyhow!("the target holds an invalid host '{host}'"))?;
    let port = port
        .or(standard_port)
        .ok_or_else(|| anyhow!("the target holds no port to connect to"))?;
    Ok((host, port))
}

#[cfg(test)]
mod tests {
    use super::super::policy::Rule;
    use super::*;
    use crate::test_utils::TestDir;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpSocket, UnixStream},
    };

    const ESTABLISHED: &[u8] = b"HTTP/1.1 200 OK\r\n\r\n";

    async fn exchange(rules: &[&str], request: &str) -> Vec<u8> {
        let (mut client, _proxy) = duplex_client(rules);
        timeout(Duration::from_secs(1), async {
            client.write_all(request.as_bytes()).await.unwrap();
            client.shutdown().await.unwrap();
            let mut answer = Vec::new();
            client.read_to_end(&mut answer).await.unwrap();
            answer
        })
        .await
        .expect("the proxy completes the exchange")
    }

    #[tokio::test]
    async fn readiness_probe_returns_no_content() {
        let answer = exchange(
            &[],
            &format!("OPTIONS * HTTP/1.1\r\nHost: {PROXY_PROBE_HOST}\r\n\r\n"),
        )
        .await;
        assert_eq!(status(&answer).split_whitespace().nth(1), Some("204"));
    }

    #[tokio::test]
    async fn readiness_probe_rejects_an_invalid_connection_header() {
        let answer = exchange(
            &[],
            &format!(
                "OPTIONS * HTTP/1.1\r\nHost: {PROXY_PROBE_HOST}\r\nConnection: bad token\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(status(&answer).split_whitespace().nth(1), Some("400"));
    }

    #[tokio::test]
    async fn oversized_headers_are_rejected() {
        let request = format!(
            "GET http://example.org/ HTTP/1.1\r\nHost: example.org\r\nX-Large: {}\r\n\r\n",
            "x".repeat(MAX_HEAD_BYTES)
        );
        let answer = exchange(&[], &request).await;
        assert!(status(&answer).contains("431"), "{answer:?}");
    }

    #[test]
    fn authority_defaults_only_an_absent_port() {
        let loopback = net::Ipv6Addr::LOCALHOST;
        assert_eq!(
            authority("[::1]", Some(80)).unwrap(),
            (Host::Ip(loopback.into()), 80)
        );
        assert_eq!(
            authority("[::1]:8443", None).unwrap(),
            (Host::Ip(loopback.into()), 8443)
        );
        assert!(authority("example.org", None).is_err());
        for target in ["example.org:", "[::1]:", "[::1]443", "*.example.org"] {
            assert!(authority(target, Some(80)).is_err(), "{target}");
        }
    }

    #[test]
    fn equivalent_ipv6_literals_agree() {
        let request = Request::builder()
            .uri("http://[::1]/")
            .header(header::HOST, "[0:0:0:0:0:0:0:1]")
            .body(())
            .unwrap();
        assert_eq!(
            request_target(&request).unwrap(),
            (Host::Ip(net::Ipv6Addr::LOCALHOST.into()), 80)
        );
    }

    #[test]
    fn uppercase_http_scheme_is_accepted() {
        let request = Request::builder()
            .uri("HTTP://example.org/")
            .header(header::HOST, "example.org")
            .body(())
            .unwrap();
        assert_eq!(
            request_target(&request).unwrap(),
            (Host::Name("example.org".into()), 80)
        );
    }

    #[test]
    fn dns_lookup_keeps_the_request_targets_root_dot() {
        let policy: EgressPolicy = ["example.org".parse::<Rule>().unwrap()]
            .into_iter()
            .collect();
        for (target, header, expected) in [
            ("Example.ORG.", "example.org", "example.org."),
            ("Example.ORG", "example.org.", "example.org"),
        ] {
            let request = Request::builder()
                .uri(format!("http://{target}/"))
                .header(header::HOST, header)
                .body(())
                .unwrap();
            let (host, port) = request_target(&request).unwrap();
            let Some(AllowedTarget::Name { host, port, .. }) = policy.authorize(host, port) else {
                panic!("the policy should allow {target}");
            };
            assert_eq!((host.as_str(), port), (expected, 80));
        }
    }

    fn duplex_client(rules: &[&str]) -> (tokio::io::DuplexStream, JoinSet<hyper::Result<()>>) {
        let policy = rules
            .iter()
            .map(|rule| rule.parse::<Rule>().unwrap())
            .collect();
        let (client, proxy) = tokio::io::duplex(2 * MAX_HEAD_BYTES);
        let mut tasks = JoinSet::new();
        tasks.spawn(async move { handle_connection(Uuid::nil(), &policy, proxy).await });
        (client, tasks)
    }

    // one run's egress, its socket, its directory and its accept loop, all
    // together — the loop ends when the Fixture drops, and the fixture dir
    // goes with it
    struct Fixture {
        egress: std::sync::Arc<Egress>,
        served: tokio::task::JoinHandle<()>,
        _root: TestDir,
    }

    impl Fixture {
        async fn new(name: &str, rules: &[&str]) -> Self {
            let root = TestDir::new(name);
            let policy = rules
                .iter()
                .map(|rule| rule.parse::<Rule>().expect("the rule parses"))
                .collect();
            let egress = std::sync::Arc::new(
                Egress::bind_at(root.path(), policy)
                    .await
                    .expect("the egress binds"),
            );
            let served = {
                let egress = egress.clone();
                tokio::spawn(async move { egress.serve_connections().await })
            };
            Self {
                egress,
                served,
                _root: root,
            }
        }

        async fn connect(&self) -> UnixStream {
            UnixStream::connect(self.egress.address())
                .await
                .expect("the host reaches its own run's egress socket")
        }

        async fn ask(&self, request: &str) -> Vec<u8> {
            let mut sandbox = self.connect().await;
            sandbox
                .write_all(request.as_bytes())
                .await
                .expect("the request is written");
            sandbox.shutdown().await.unwrap();
            let mut answer = Vec::new();
            timeout(Duration::from_secs(1), sandbox.read_to_end(&mut answer))
                .await
                .unwrap()
                .unwrap();
            assert!(!answer.is_empty(), "{request} got no answer at all");
            answer
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.served.abort();
        }
    }

    fn status(answer: &[u8]) -> String {
        String::from_utf8_lossy(answer)
            .lines()
            .next()
            .unwrap_or_default()
            .to_string()
    }

    #[test]
    fn a_connect_that_timed_out_answers_504_and_one_refused_502() {
        // a real connect timeout needs a network blackhole no test can
        // conjure up deterministically, so the kind-to-answer map is pinned
        let timed_out = io::Error::new(io::ErrorKind::TimedOut, "connect timed out");
        let refused = io::Error::new(io::ErrorKind::ConnectionRefused, "refused");
        assert_eq!(connect_status(&timed_out), StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(connect_status(&refused), StatusCode::BAD_GATEWAY);
    }

    // an origin that answers its one connection and closes
    async fn origin(answer: &[u8]) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("the origin listens");
        let port = listener.local_addr().unwrap().port();
        let answer = answer.to_vec();
        tokio::spawn(async move {
            let (mut origin, _) = listener.accept().await.expect("the proxy connects");
            let _ = origin.write_all(&answer).await;
            drop(origin);
        });
        port
    }

    #[tokio::test]
    async fn an_allowed_target_is_served_through_the_egress() {
        let port = origin(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").await;
        let answer = exchange(
            &[&format!("127.0.0.1:{port}")],
            &format!("GET http://127.0.0.1:{port}/p HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        )
        .await;
        assert!(status(&answer).contains("200"), "{answer:?}");
    }

    #[tokio::test]
    async fn invalid_request_connection_returns_bad_request() {
        let answer = exchange(&[], "GET http://example.org/ HTTP/1.1\r\nHost: example.org\r\nConnection: close\r\nConnection: X-Hop, bad name\r\n\r\n").await;
        assert!(status(&answer).contains("400"), "{answer:?}");
    }

    #[tokio::test]
    async fn invalid_origin_connection_returns_bad_gateway() {
        let port =
            origin(b"HTTP/1.1 200 OK\r\nConnection: X-Hop, \xff\r\nContent-Length: 0\r\n\r\n")
                .await;
        let host = format!("127.0.0.1:{port}");
        let answer = exchange(
            &[&host],
            &format!("GET http://{host}/ HTTP/1.1\r\nHost: {host}\r\n\r\n"),
        )
        .await;
        assert!(status(&answer).contains("502"), "{answer:?}");
    }

    #[tokio::test]
    async fn a_peer_that_sends_no_request_gets_no_response() {
        assert!(exchange(&["example.org"], "").await.is_empty());
    }

    #[tokio::test]
    async fn a_policy_refusal_names_its_target_and_its_policy() {
        let answer = exchange(&["allowed.org"], "CONNECT example.org:443 HTTP/1.1\r\n\r\n").await;
        let answer = String::from_utf8_lossy(&answer);
        assert!(answer.contains("403 Forbidden"), "{answer}");
        assert!(
            answer.contains("example.org:443"),
            "names its target: {answer}"
        );
        assert!(answer.contains("allowed.org"), "names the policy: {answer}");
        assert!(answer.contains("policy"), "says who refused: {answer}");
        let answer_folded = answer.to_ascii_lowercase();
        assert!(
            answer_folded.contains("proxy-status")
                && answer_folded.contains("proxy_declined_request"),
            "a refusal the host itself could never send: {answer}"
        );
        assert!(
            answer.to_ascii_lowercase().contains("content-length:"),
            "a real answer: {answer}"
        );

        let ipv6 = exchange(&["[::1]:8443"], "CONNECT [::1]:443 HTTP/1.1\r\n\r\n").await;
        let ipv6 = String::from_utf8_lossy(&ipv6);
        assert!(ipv6.contains("[::1]:443"), "{ipv6}");
        assert!(ipv6.contains("[::1]:8443"), "{ipv6}");
    }

    #[tokio::test]
    async fn an_allowed_name_on_a_denied_port_is_refused() {
        let answer = exchange(
            &["127.0.0.1:9931"],
            "CONNECT 127.0.0.1:9932 HTTP/1.1\r\n\r\n",
        )
        .await;
        assert!(status(&answer).contains("403"), "{answer:?}");
    }

    #[tokio::test]
    async fn a_name_that_rebinds_to_the_loopback_never_opens() {
        // the name the policy opens resolves to the loopback: the policy
        // opened the name, never that address, and the connect never happens
        // — 403, not the 502 a refused connect would answer
        for request in [
            "CONNECT localhost:80 HTTP/1.1\r\n\r\n",
            "GET http://localhost/ HTTP/1.1\r\nHost: localhost\r\n\r\n",
        ] {
            let answer = exchange(&["localhost"], request).await;
            assert!(status(&answer).contains("403"), "{answer:?}");
        }
    }

    #[tokio::test]
    async fn an_address_a_rule_names_opens_however_special() {
        // the loopback only answers through the egress because the rule names
        // that very address — the IP gate, opened on purpose
        let port = origin(b"HTTP/1.1 418 I'm a teapot\r\nContent-Length: 0\r\n\r\n").await;
        let answer = exchange(
            &[&format!("127.0.0.1:{port}")],
            &format!("GET http://127.0.0.1:{port}/ HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        )
        .await;
        assert!(status(&answer).contains("418"), "{answer:?}");
    }

    #[tokio::test]
    async fn an_origin_form_request_is_refused_for_its_target_lives_only_in_host() {
        for target in ["/index.html", "*"] {
            let request = format!("GET {target} HTTP/1.1\r\nHost: example.org\r\n\r\n");
            let answer = exchange(&["example.org"], &request).await;
            assert!(status(&answer).contains("400"), "{answer:?}");
        }
    }

    #[tokio::test]
    async fn a_host_that_disagrees_with_the_uri_target_is_refused() {
        let answer = exchange(
            &["example.org"],
            "GET http://example.org/p HTTP/1.1\r\nHost: evil.org\r\n\r\n",
        )
        .await;
        assert!(status(&answer).contains("400"), "{answer:?}");
    }

    #[tokio::test]
    async fn duplicate_host_and_https_without_connect_are_refused() {
        for request in [
            "GET http://example.org/ HTTP/1.1\r\nHost: example.org\r\nHost: example.org\r\n\r\n",
            "GET https://example.org/ HTTP/1.1\r\nHost: example.org\r\n\r\n",
        ] {
            let answer = exchange(&["example.org"], request).await;
            assert!(status(&answer).contains("400"), "{answer:?}");
        }
    }

    #[tokio::test]
    async fn a_broken_target_or_junk_request_is_refused() {
        for request in [
            "CONNECT example.org HTTP/1.1\r\n\r\n",
            "CONNECT [::1]:notaport HTTP/1.1\r\n\r\n",
            "CONNECT user@evil.org:443 HTTP/1.1\r\n\r\n",
            "CONNECT [fe80::1%eth0]:443 HTTP/1.1\r\n\r\n",
            "CONNECT [example.org]:443 HTTP/1.1\r\n\r\n",
            "CONNECT [127.0.0.1]:443 HTTP/1.1\r\n\r\n",
            "CONNECT .example.org:443 HTTP/1.1\r\n\r\n",
            "CONNECT example..org:443 HTTP/1.1\r\n\r\n",
            "GARBAGE\r\n\r\n",
        ] {
            let answer = exchange(&["example.org"], request).await;
            assert!(status(&answer).contains("400"), "{request}: {answer:?}");
        }
    }

    #[tokio::test]
    async fn an_allowed_tunnel_is_established_then_pumped_opaquely() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("the origin listens");
        let port = listener.local_addr().unwrap().port();
        let echo = tokio::spawn(async move {
            let (mut origin, _) = listener.accept().await.expect("the proxy connects");
            let mut back = [0u8; 6];
            origin.read_exact(&mut back).await.expect("bytes arrive");
            origin.write_all(&back).await.expect("bytes return");
            let _ = origin.read(&mut back).await;
        });
        let (mut sandbox, _proxy) = duplex_client(&[&format!("127.0.0.1:{port}")]);
        sandbox
            .write_all(format!("CONNECT 127.0.0.1:{port} HTTP/1.1\r\n\r\n").as_bytes())
            .await
            .expect("the request is written");
        let mut answer = [0u8; ESTABLISHED.len()];
        sandbox
            .read_exact(&mut answer)
            .await
            .expect("the tunnel is established");
        assert_eq!(&answer, ESTABLISHED);
        sandbox.write_all(b"opaque").await.expect("bytes go");
        let mut echo_back = [0u8; 6];
        sandbox
            .read_exact(&mut echo_back)
            .await
            .expect("the bytes come back");
        assert_eq!(&echo_back, b"opaque");
        drop(sandbox);
        tokio::time::timeout(Duration::from_secs(1), echo)
            .await
            .expect("the origin sees its connection close")
            .expect("the echo task ran");
    }

    #[tokio::test]
    async fn tunnel_bytes_pipelined_with_their_connect_are_not_lost() {
        // CONNECT and its first tunnel bytes ride one write: the egress
        // reads them with the head and must carry them into the tunnel it
        // is about to establish, not drop them with the headers
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("the origin listens");
        let port = listener.local_addr().unwrap().port();
        let echo = tokio::spawn(async move {
            let (mut origin, _) = listener.accept().await.expect("the proxy connects");
            let mut back = [0u8; 6];
            origin.read_exact(&mut back).await.expect("bytes arrive");
            origin.write_all(&back).await.expect("bytes return");
            let _ = origin.read(&mut back).await;
        });
        let (mut sandbox, _proxy) = duplex_client(&[&format!("127.0.0.1:{port}")]);
        sandbox
            .write_all(format!("CONNECT 127.0.0.1:{port} HTTP/1.1\r\n\r\nopaque").as_bytes())
            .await
            .expect("the pipelined write is written");
        let mut answer = [0u8; ESTABLISHED.len()];
        sandbox
            .read_exact(&mut answer)
            .await
            .expect("the tunnel is established");
        let mut echoed = [0u8; 6];
        sandbox
            .read_exact(&mut echoed)
            .await
            .expect("the pipelined bytes arrive");
        assert_eq!(&echoed, b"opaque");
        drop(sandbox);
        tokio::time::timeout(Duration::from_secs(1), echo)
            .await
            .expect("the origin sees its connection close")
            .expect("the echo task ran");
    }

    #[tokio::test]
    async fn an_egress_takes_its_open_tunnels_down_with_it() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("the origin listens");
        let port = listener.local_addr().unwrap().port();
        let closed = tokio::spawn(async move {
            let (mut origin, _) = listener.accept().await.expect("the proxy connects");
            let mut buf = [0u8; 16];
            loop {
                match origin.read(&mut buf).await {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {}
                }
            }
        });
        let fixture = Fixture::new("ends-open", &[&format!("127.0.0.1:{port}")]).await;
        let mut sandbox = fixture.connect().await;
        sandbox
            .write_all(format!("CONNECT 127.0.0.1:{port} HTTP/1.1\r\n\r\n").as_bytes())
            .await
            .expect("the connect is written");
        let mut answer = [0u8; ESTABLISHED.len()];
        sandbox
            .read_exact(&mut answer)
            .await
            .expect("the tunnel is established");
        fixture.served.abort();
        tokio::time::timeout(Duration::from_secs(1), closed)
            .await
            .expect("the open tunnel closed with its egress")
            .expect("the origin task ran");
    }

    #[tokio::test]
    async fn forwards_origin_form_and_body_without_hop_headers() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("the origin listens");
        let port = listener.local_addr().unwrap().port();
        let received = tokio::spawn(async move {
            let (mut origin, _) = listener.accept().await.expect("the proxy connects");
            let mut head = Vec::new();
            let mut buf = [0u8; 256];
            loop {
                let read = origin.read(&mut buf).await.expect("the head arrives");
                if read == 0 {
                    break;
                }
                head.extend_from_slice(&buf[..read]);
                if head.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let end = head
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
                .unwrap()
                + 4;
            let mut body = [0; 3];
            let buffered = head.len() - end;
            body[..buffered].copy_from_slice(&head[end..]);
            origin.read_exact(&mut body[buffered..]).await.unwrap();
            (head[..end].to_vec(), body)
        });
        let (mut sandbox, _proxy) = duplex_client(&[&format!("127.0.0.1:{port}")]);
        let request = format!(
            "POST http://127.0.0.1:{port}/p?q=1 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: X-Hop, Host, Content-Length\r\nX-Hop: 1\r\nX-Own: 1\r\nContent-Length: 3\r\n\r\nabc"
        );
        sandbox
            .write_all(request.as_bytes())
            .await
            .expect("the request is written");
        let (head, body) = tokio::time::timeout(Duration::from_secs(1), received)
            .await
            .expect("the origin got its request")
            .expect("the origin task ran");
        let head = String::from_utf8(head).unwrap().to_ascii_lowercase();
        assert!(head.starts_with("post /p?q=1 http/1.1\r\n"), "{head}");
        assert!(
            head.contains(&format!("host: 127.0.0.1:{port}\r\n")),
            "{head}"
        );
        assert!(head.contains("content-length: 3\r\n"), "{head}");
        assert!(head.contains("x-own: 1\r\n"), "{head}");
        assert!(!head.contains("x-hop"), "{head}");
        assert_eq!(&body, b"abc");
    }

    #[tokio::test]
    async fn one_client_connection_routes_and_authorizes_each_request() {
        let first = origin(b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\na").await;
        let second = origin(b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\nb").await;
        let (sandbox, _proxy) = duplex_client(&[
            &format!("127.0.0.1:{first}"),
            &format!("127.0.0.1:{second}"),
        ]);
        let (mut sender, connection) = client::conn::http1::handshake(TokioIo::new(sandbox))
            .await
            .unwrap();
        let driver = tokio::spawn(connection);
        timeout(Duration::from_secs(1), async {
            for (host, status, body) in [
                (format!("127.0.0.1:{first}"), StatusCode::OK, "a"),
                ("denied.example".into(), StatusCode::FORBIDDEN, ""),
                (format!("127.0.0.1:{second}"), StatusCode::OK, "b"),
            ] {
                let request = Request::builder()
                    .uri(format!("http://{host}/"))
                    .header(header::HOST, host)
                    .body(Full::<Bytes>::default())
                    .unwrap();
                let response = sender.send_request(request).await.unwrap();
                assert_eq!(response.status(), status);
                let received = response.into_body().collect().await.unwrap().to_bytes();
                if status == StatusCode::OK {
                    assert_eq!(received, body);
                }
            }
        })
        .await
        .unwrap();
        drop(sender);
        driver.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn two_runs_never_share_one_egress() {
        // the port one run's policy opens stays shut for a second run whose
        // policy names nothing: each run dials its own socket and its egress
        // speaks its own policy alone
        let port = origin(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n").await;
        let opener = Fixture::new("twin-opener", &[&format!("127.0.0.1:{port}")]).await;
        let other = Fixture::new("twin-closed", &[]).await;
        assert_ne!(opener.egress.address(), other.egress.address());
        let answer = opener
            .ask(&format!(
                "GET http://127.0.0.1:{port}/ HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"
            ))
            .await;
        assert!(status(&answer).contains("204"), "{answer:?}");
        let answer = other
            .ask(&format!(
                "GET http://127.0.0.1:{port}/ HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"
            ))
            .await;
        assert!(status(&answer).contains("403"), "{answer:?}");
    }

    #[tokio::test]
    async fn a_refused_upstream_connection_returns_bad_gateway() {
        // keep the port reserved without listening so the connection is refused
        let socket = TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let port = socket.local_addr().unwrap().port();
        let answer = exchange(
            &[&format!("127.0.0.1:{port}")],
            &format!("CONNECT 127.0.0.1:{port} HTTP/1.1\r\n\r\n"),
        )
        .await;
        assert!(status(&answer).contains("502"), "{answer:?}");
    }

    #[tokio::test]
    async fn connect_any_picks_a_reachable_address_among_refused_ones() {
        let closed = TcpSocket::new_v4().unwrap();
        closed.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let closed_addr = closed.local_addr().unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let open_addr = listener.local_addr().unwrap();

        let (connected, _stream) = connect_any([closed_addr, open_addr], Duration::from_secs(1))
            .await
            .expect("the reachable address wins the race");
        assert_eq!(connected, open_addr);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_overlong_socket_path_is_rejected_before_creating_the_proxy_directory() {
        let runtime = PathBuf::from(format!("/{}", "r".repeat(57)));
        let err = Egress::bind_at(&runtime, EgressPolicy::default())
            .await
            .err()
            .unwrap();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(
            err.to_string().contains("invalid egress socket path"),
            "{err}"
        );

        let runtime = PathBuf::from(format!("/{}", "r".repeat(56)));
        let err = Egress::bind_at(&runtime, EgressPolicy::default())
            .await
            .err()
            .unwrap();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }

    #[tokio::test]
    async fn the_egress_leaves_no_socket_behind_when_its_run_ends() {
        let root = TestDir::new("egress-end");
        let egress = Egress::bind_at(root.path(), EgressPolicy::default())
            .await
            .expect("the egress binds");
        let dir = root.path().join("johnnie");
        let address = egress.address().to_path_buf();
        assert_eq!(address, dir.join(format!("{}.sock", egress.run)));
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert!(address.exists(), "a live run holds its socket open");
        drop(egress);
        assert!(!address.exists(), "a finished run unlinks its socket");
        UnixStream::connect(&address)
            .await
            .expect_err("nothing is left where the dead run's socket was");
    }
}
