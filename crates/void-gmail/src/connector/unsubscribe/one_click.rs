//! The one-click request (RFC 8058): an HTTPS POST to an address chosen by
//! whoever wrote the message.
//!
//! The danger is that this machine can reach what the sender cannot: its own
//! services, the local network, the metadata service of a cloud. So the host
//! is resolved once, every address it has must be a public one, and the
//! connection goes to those addresses: a second DNS answer cannot redirect it.
//!
//! Redirects are not followed. RFC 8058 forbids senders to answer with one,
//! since a redirected POST becomes a GET for most clients, and each hop would
//! be one more address chosen by a stranger.
//!
//! The request carries nothing about the user: no cookie, no proxy
//! credentials, no `User-Agent`, no `Referer`. The body of the answer is
//! never read.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use anyhow::{anyhow, bail};
use url::{Host, Url};

/// For the whole exchange, the DNS lookup included.
const TIMEOUT: Duration = Duration::from_secs(15);
const BODY: &str = "List-Unsubscribe=One-Click";

/// What became of a request that void agreed to make.
#[derive(Debug, PartialEq, Eq)]
pub enum OneClickOutcome {
    /// The server answered with a success.
    Accepted,
    /// Why it is not known to have worked.
    Failed(String),
}

/// Tests: the DNS answer, and the plain HTTP server that stands for it.
#[cfg(test)]
#[derive(Clone)]
pub(crate) struct FakeNetwork {
    pub dns: Vec<IpAddr>,
    pub server: SocketAddr,
}

/// The URL of a one-click request, or why it is not an acceptable one.
/// Contacts nothing.
pub(super) fn check_url(url: &str) -> anyhow::Result<Url> {
    let url = Url::parse(url).map_err(|e| anyhow!("its unsubscribe URL is invalid: {e}"))?;
    if url.scheme() != "https" {
        bail!("its unsubscribe URL does not use HTTPS");
    }
    if !url.username().is_empty() || url.password().is_some() {
        bail!("its unsubscribe URL contains credentials");
    }
    // The default port is `None`. Another one looks for a service that is not
    // a web site.
    if let Some(port) = url.port() {
        bail!("its unsubscribe URL uses port {port} instead of 443");
    }
    match url.host() {
        Some(Host::Domain(_)) => Ok(url),
        _ => bail!("its unsubscribe URL has an IP address instead of a host name"),
    }
}

/// Make the request. An error is a refusal: nothing was sent.
pub(super) async fn post(
    url: &Url,
    #[cfg(test)] fake: Option<&FakeNetwork>,
) -> anyhow::Result<OneClickOutcome> {
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    let url = check_url(url.as_str())?;
    let host = url
        .host_str()
        .ok_or_else(|| anyhow!("its unsubscribe URL has no host"))?;

    let lookup = async {
        #[cfg(test)]
        if let Some(fake) = fake {
            return Ok(fake.dns.iter().map(|ip| (*ip, 443).into()).collect());
        }
        Ok::<Vec<SocketAddr>, std::io::Error>(tokio::net::lookup_host((host, 443)).await?.collect())
    };
    let addresses = match tokio::time::timeout_at(deadline, lookup).await {
        Ok(Ok(addresses)) if !addresses.is_empty() => addresses,
        Ok(Ok(_)) => return Ok(OneClickOutcome::Failed(format!("{host} has no address"))),
        Ok(Err(e)) => {
            return Ok(OneClickOutcome::Failed(format!(
                "{host} was not found: {e}"
            )))
        }
        Err(_) => return Ok(OneClickOutcome::Failed(format!("{host}: DNS timeout"))),
    };
    if let Some(private) = addresses.iter().find(|a| !is_public(a.ip())) {
        bail!(
            "its unsubscribe URL leads to {host}, whose address {} is not a public one",
            private.ip()
        );
    }

    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .referer(false)
        .no_proxy();
    #[cfg(test)]
    let (client, url) = match fake {
        Some(fake) => {
            let path = &url[url::Position::BeforePath..];
            let plain = format!("http://{host}:{}{path}", fake.server.port());
            let client = client.resolve_to_addrs(host, &[fake.server]);
            (client, Url::parse(&plain)?)
        }
        None => (
            client.https_only(true).resolve_to_addrs(host, &addresses),
            url.clone(),
        ),
    };
    #[cfg(not(test))]
    let (client, url) = (
        client.https_only(true).resolve_to_addrs(host, &addresses),
        url.clone(),
    );

    let request = client
        .build()?
        .post(url)
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .body(BODY);
    let answer = tokio::time::timeout_at(deadline, request.send()).await;
    Ok(match answer {
        Ok(Ok(response)) if response.status().is_success() => OneClickOutcome::Accepted,
        Ok(Ok(response)) if response.status().is_redirection() => OneClickOutcome::Failed(format!(
            "{} answered with a redirect ({}), which void does not follow",
            response.url().host_str().unwrap_or_default(),
            response.status().as_u16()
        )),
        Ok(Ok(response)) => OneClickOutcome::Failed(format!(
            "{} answered {}",
            response.url().host_str().unwrap_or_default(),
            response.status()
        )),
        // The URL identifies the subscriber: keep it out of errors and logs.
        Ok(Err(e)) => {
            OneClickOutcome::Failed(format!("{:#}", anyhow::Error::from(e.without_url())))
        }
        Err(_) => OneClickOutcome::Failed(format!("no answer after {}s", TIMEOUT.as_secs())),
    })
}

/// Whether `ip` is an address of the public Internet: none of the ranges the
/// IANA special-purpose registries reserve for something else.
fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => !SPECIAL_V4.iter().any(|(net, bits)| {
            let mask = u32::MAX << (32 - bits);
            ip.to_bits() & mask == net.to_bits() & mask
        }),
        IpAddr::V6(ip) => {
            let within = |(net, bits): &(Ipv6Addr, u32)| {
                let mask = u128::MAX << (128 - bits);
                ip.to_bits() & mask == net.to_bits() & mask
            };
            within(&GLOBAL_V6) && !SPECIAL_V6.iter().any(within)
        }
    }
}

const SPECIAL_V4: [(Ipv4Addr, u32); 17] = [
    (Ipv4Addr::new(0, 0, 0, 0), 8), // this network, unspecified
    (Ipv4Addr::new(10, 0, 0, 0), 8),
    (Ipv4Addr::new(100, 64, 0, 0), 10), // carrier-grade NAT
    (Ipv4Addr::new(127, 0, 0, 0), 8),
    (Ipv4Addr::new(169, 254, 0, 0), 16), // link-local, cloud metadata
    (Ipv4Addr::new(172, 16, 0, 0), 12),
    (Ipv4Addr::new(192, 0, 0, 0), 24),    // protocol assignments
    (Ipv4Addr::new(192, 0, 2, 0), 24),    // documentation
    (Ipv4Addr::new(192, 31, 196, 0), 24), // AS112
    (Ipv4Addr::new(192, 52, 193, 0), 24), // AMT
    (Ipv4Addr::new(192, 88, 99, 0), 24),  // 6to4 relays
    (Ipv4Addr::new(192, 168, 0, 0), 16),
    (Ipv4Addr::new(192, 175, 48, 0), 24), // AS112
    (Ipv4Addr::new(198, 18, 0, 0), 15),   // benchmarks
    (Ipv4Addr::new(198, 51, 100, 0), 24), // documentation
    (Ipv4Addr::new(203, 0, 113, 0), 24),  // documentation
    (Ipv4Addr::new(224, 0, 0, 0), 3),     // multicast, reserved, broadcast
];

/// The only IPv6 space in use on the Internet. What is outside is refused:
/// loopback, unspecified, unique local, link-local, multicast, and the forms
/// that hold an IPv4 address (`::ffff:0:0/96`, NAT64 `64:ff9b::/96`…).
const GLOBAL_V6: (Ipv6Addr, u32) = (Ipv6Addr::new(0x2000, 0, 0, 0, 0, 0, 0, 0), 3);

const SPECIAL_V6: [(Ipv6Addr, u32); 5] = [
    (Ipv6Addr::new(0x2001, 0, 0, 0, 0, 0, 0, 0), 23), // Teredo, ORCHID, benchmarks
    (Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0), 32), // documentation
    (Ipv6Addr::new(0x2002, 0, 0, 0, 0, 0, 0, 0), 16), // 6to4: holds an IPv4 address
    (Ipv6Addr::new(0x2620, 0x4f, 0x8000, 0, 0, 0, 0, 0), 48), // AS112
    (Ipv6Addr::new(0x3fff, 0, 0, 0, 0, 0, 0, 0), 20), // documentation
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_plain_https_url_is_accepted() {
        assert!(check_url("https://news.example/u?id=1").is_ok());
        assert!(check_url("https://news.example:443/u").is_ok());
        for url in [
            "http://news.example/u",
            "ftp://news.example/u",
            "file:///etc/passwd",
            "https://me@news.example/u",
            "https://me:pw@news.example/u",
            "https://:pw@news.example/u",
            "https://news.example:8443/u",
            "https://news.example:22/u",
            "https://127.0.0.1/u",
            // Other spellings of 127.0.0.1.
            "https://2130706433/u",
            "https://0x7f.1/u",
            "https://017700000001/u",
            "https://127.1/u",
            "https://%31%32%37.0.0.1/u",
            "https://93.184.216.34/u",
            "https://[::1]/u",
            "https://[::ffff:10.0.0.1]/u",
            "https:///",
            "not a url",
        ] {
            assert!(check_url(url).is_err(), "{url}");
        }
    }

    #[test]
    fn only_public_addresses_are_accepted() {
        for ip in [
            "93.184.216.34",
            "1.1.1.1",
            "100.63.255.255",
            "100.128.0.1",
            "172.15.0.1",
            "172.32.0.1",
            "223.255.255.254",
            "2606:4700:4700::1111",
            "2a00:1450:4007:80e::2004",
            "2001:4860:4860::8888",
        ] {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "0.0.0.0",
            "0.1.2.3",
            "10.0.0.1",
            "10.255.255.255",
            "100.64.0.1",
            "100.127.255.255",
            "127.0.0.1",
            "127.255.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "172.31.255.255",
            "192.0.0.8",
            "192.0.2.1",
            "192.88.99.1",
            "192.168.1.1",
            "198.18.0.1",
            "198.19.255.255",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "239.255.255.250",
            "240.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::7f00:1",
            "::ffff:127.0.0.1",
            "::ffff:93.184.216.34",
            "64:ff9b::7f00:1",
            "64:ff9b::5db8:d822",
            "64:ff9b:1::a00:1",
            "100::1",
            "2001::1",
            "2001:db8::1",
            "2002:7f00:1::1",
            "3fff::1",
            "5f00::1",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "fec0::1",
            "ff02::1",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
    }

    /// The real resolver, on a name that never leaves this machine.
    #[tokio::test]
    async fn a_name_of_this_machine_is_refused() {
        let url = Url::parse("https://localhost/u").unwrap();
        let err = post(&url, None).await.unwrap_err().to_string();
        assert!(err.contains("not a public one"), "{err}");
    }
}
