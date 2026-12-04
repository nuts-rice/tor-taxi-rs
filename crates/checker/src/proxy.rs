use anyhow::{Context, Result};
use rand::Rng;
use reqwest::{Client, Proxy};
use std::time::Duration;
use tracing::{info, warn};

/// Onion services commonly sit behind anti-DDoS layers that reject requests
/// with no User-Agent
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; rv:128.0) Gecko/20100101 Firefox/128.0";

/// A fresh SOCKS username. Tor isolates circuits per username/password pair, so
/// a new identity here means a new circuit for the next probe.
pub fn random_identity() -> String {
    let n: u64 = rand::rng().random();
    format!("tor-taxi-rs{n:x}")
}

fn redirect_policy() -> reqwest::redirect::Policy {
    let policy = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() > 5 {
            return attempt.error("too many redirects");
        }
        if attempt.url().host_str() != attempt.previous()[0].host_str() {
            return attempt.stop();
        } else {
            return attempt.follow();
        }
    });
    return policy;
}
pub fn build_client(
    socks_addr: &str,
    identity: &str,
    timeout: Duration,
    reuse_connections: bool,
) -> Result<Client> {
    // socks5h:// so the *proxy* resolves the hostname; resolving .onion locally
    // would fail before the request ever reached Tor.
    let proxy = Proxy::all(format!("socks5h://{socks_addr}"))
        .with_context(|| format!("invalid SOCKS address: {socks_addr}"))?
        .basic_auth(identity, identity);

    let mut builder = Client::builder()
        .proxy(proxy)
        // block malicious redirects
        .redirect(redirect_policy())
        .user_agent(USER_AGENT)
        .timeout(timeout)
        .danger_accept_invalid_certs(true); // onion services are rarely CA-signed

    if reuse_connections {
        info!(identity, "reusing connections for this circuit");
    } else {
        builder = builder.pool_max_idle_per_host(0);
    }

    builder.build().context("failed to build probe client")
}

/// Confirms the SOCKS port really is isolating circuits per identity, by asking
/// Tor what exit it would use for two different identities.
///
/// Worth running once at startup: if isolation is off, every probe shares one
/// circuit and a single slow service stalls the whole sweep.
pub async fn verify_isolation(socks_addr: &str) -> Result<bool> {
    const CHECK_URL: &str = "https://check.torproject.org/api/ip";

    async fn exit_ip(socks_addr: &str, identity: &str) -> Result<String> {
        let client = build_client(socks_addr, identity, Duration::from_secs(30), true)?;
        let body = client
            .get(CHECK_URL)
            .send()
            .await
            .context("could not reach the Tor check service")?
            .text()
            .await?;
        Ok(body)
    }

    let a = exit_ip(socks_addr, &random_identity()).await?;
    let b = exit_ip(socks_addr, &random_identity()).await?;

    let isolated = a != b;
    if !isolated {
        // Not fatal: two identities can legitimately land on the same exit. It
        // is only a hint that IsolateSOCKSAuth may not be on.
        warn!("both identities saw the same exit; circuit isolation may be off");
    }
    Ok(isolated)
}

#[cfg(test)]
mod test {
    use super::*;

    use std::net::SocketAddr;
    use std::sync::Arc;

    use data_encoding::BASE32_NOPAD;
    use sha3::{Digest, Sha3_256};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn v3_label(pubkey: &[u8; 32]) -> String {
        let checksum = Sha3_256::new()
            .chain_update(b".onion checksum")
            .chain_update(pubkey)
            .chain_update([3u8])
            .finalize();
        let mut bytes = pubkey.to_vec();
        bytes.extend_from_slice(&checksum[..2]);
        bytes.push(3);
        BASE32_NOPAD.encode(&bytes).to_ascii_lowercase()
    }

    /// A real v3 onion hostname for `pubkey`.
    fn onion(pubkey: &[u8; 32]) -> String {
        format!("{}.onion", v3_label(pubkey))
    }

    /// A throwaway HTTP/1.1 server on 127.0.0.1. `route` gets the request path
    /// and the server's own port, and returns the whole raw response.
    async fn serve(route: impl Fn(&str, u16) -> String + Send + Sync + 'static) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let route = Arc::new(route);
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let route = route.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req.split_whitespace().nth(1).unwrap_or("/").to_owned();
                    let _ = sock.write_all(route(&path, port).as_bytes()).await;
                });
            }
        });
        port
    }

    fn redirect_to(location: &str) -> String {
        format!(
            "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
    }

    fn ok(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    /// `build_client` minus the SOCKS proxy: the same `redirect_policy()`, but
    /// each name in `hosts` resolves to the local server instead of via Tor.
    /// The policy is the thing under test, so it is the one piece shared.
    fn test_client(port: u16, hosts: &[&str]) -> Client {
        let local: SocketAddr = ([127, 0, 0, 1], port).into();
        let mut builder = Client::builder()
            .no_proxy()
            .redirect(redirect_policy())
            .timeout(Duration::from_secs(5));
        for host in hosts {
            builder = builder.resolve(host, local);
        }
        builder.build().unwrap()
    }

    /// The attack: a listed mirror 302s to the real site to borrow its
    /// status. The probe must see the 302 on the listed address, not B's page.
    #[tokio::test]
    async fn redirect_policy_rejects_different_service() {
        let (a, b) = (onion(&[1; 32]), onion(&[2; 32]));
        let target = b.clone();
        let port = serve(move |path, port| match path {
            "/" => redirect_to(&format!("http://{target}:{port}/")),
            _ => ok("the real site"),
        })
        .await;

        let resp = test_client(port, &[&a, &b])
            .get(format!("http://{a}:{port}/"))
            .send()
            .await
            .unwrap();

        assert_eq!(
            resp.status(),
            302,
            "the cross-service hop must not be followed"
        );
        assert_eq!(resp.url().host_str(), Some(a.as_str()));
    }

    #[tokio::test]
    async fn redirect_policy_follows_same_service() {
        let a = onion(&[1; 32]);
        let port = serve(|path, _| match path {
            "/" => redirect_to("/login"),
            "/login" => ok("landed"),
            _ => ok("wrong page"),
        })
        .await;

        let resp = test_client(port, &[&a])
            .get(format!("http://{a}:{port}/"))
            .send()
            .await
            .unwrap();

        assert_eq!(resp.status(), 200);
        assert_eq!(resp.url().path(), "/login");
        assert_eq!(resp.text().await.unwrap(), "landed");
    }

    /// Nothing is listening for example.com here: `stop()` means the client
    /// never tries, which is the point -- no probe traffic leaves for clearnet.
    #[tokio::test]
    async fn redirect_policy_rejects_clearnet() {
        let a = onion(&[1; 32]);
        let port = serve(|_, _| redirect_to("http://example.com/")).await;

        let resp = test_client(port, &[&a])
            .get(format!("http://{a}:{port}/"))
            .send()
            .await
            .unwrap();

        assert_eq!(resp.status(), 302);
    }

    /// A custom policy replaces reqwest's default 10-hop limit outright, so a
    /// same-host loop is only stopped by whatever cap `redirect_policy` sets.
    #[tokio::test]
    async fn redirect_policy_stops_a_loop() {
        let a = onion(&[1; 32]);
        let port = serve(|_, _| redirect_to("/again")).await;

        let err = test_client(port, &[&a])
            .get(format!("http://{a}:{port}/"))
            .send()
            .await
            .unwrap_err();

        assert!(err.is_redirect(), "expected a redirect error, got: {err}");
    }
}
