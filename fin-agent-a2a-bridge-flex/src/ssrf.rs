// Copyright 2026 Salesforce, Inc. All rights reserved.
//! SSRF guard for push notification targets.
//!
//! A push notification URL is supplied by an A2A client and later fetched by the gateway, so it is
//! a server-side request forgery vector. The guard is a pure string check:
//!
//! - `https` only, no userinfo, no fragment, ASCII-only with no whitespace or control characters,
//!   at most [`MAX_URL_LEN`] bytes.
//! - Hostnames must be multi-label DNS names (`[a-z0-9-]` labels). `localhost`, `*.localhost` and
//!   other local-only names (`*.local`, `*.internal`, `*.localdomain`, `*.home.arpa`) are refused.
//! - IP literals are refused when they fall in a non-public range (loopback, private, link-local
//!   including the cloud metadata address, CGNAT, unspecified, multicast, documentation and
//!   benchmarking ranges, IPv6 unique-local, IPv6 forms that embed a refused IPv4 address, and
//!   the IPv4-translated ::ffff:0:0:0/96 and local-use NAT64 64:ff9b:1::/48 ranges outright).
//!   Any numeric host that is not a canonical dotted quad (decimal, octal, hex or short forms such
//!   as `2130706433`, `0177.0.0.1`, `0x7f.1`, `127.1`) is refused outright.
//! - A port other than 443 is accepted only when that exact `host:port` is allow-listed.
//! - When the allow-list is non-empty the host must be on it.
//!
//! **No DNS resolution.** The proxy-wasm sandbox has no resolver API, so a public hostname that
//! resolves (now or later, via DNS rebinding) to a private address is NOT caught here. The policy
//! narrows that gap by delivering only to hosts registered as gateway services from the operator's
//! `pushAllowedHosts` list; the residual risk is that an allow-listed name is repointed by whoever
//! controls its DNS.

use std::net::{Ipv4Addr, Ipv6Addr};

/// Longest push URL accepted, in bytes.
pub const MAX_URL_LEN: usize = 2048;

/// Why a push URL was refused. Messages are fixed and never echo the URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SsrfError {
    Empty,
    TooLong,
    BadCharacter,
    NotHttps,
    Userinfo,
    BadHost,
    BadPort,
    BlockedAddress,
    NotAllowListed,
}

impl SsrfError {
    /// Fixed client-facing message.
    pub fn message(self) -> &'static str {
        match self {
            SsrfError::Empty => "push notification url is required",
            SsrfError::TooLong => "push notification url is too long",
            SsrfError::BadCharacter => "push notification url contains a forbidden character",
            SsrfError::NotHttps => "push notification url must use https",
            SsrfError::Userinfo => "push notification url must not contain credentials",
            SsrfError::BadHost => "push notification url host is invalid",
            SsrfError::BadPort => "push notification url port is invalid",
            SsrfError::BlockedAddress => "push notification url host is not a public address",
            SsrfError::NotAllowListed => "push notification url host is not allowed",
        }
    }
}

/// A push URL that passed the guard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushUrl {
    /// Lowercased host; IPv6 literals keep their brackets.
    pub host: String,
    pub port: u16,
    /// Path plus query, always starting with `/`.
    pub path: String,
}

impl PushUrl {
    /// Allow-list key: `host` for port 443, else `host:port`.
    pub fn authority(&self) -> String {
        authority_key(&self.host, self.port)
    }
}

fn authority_key(host: &str, port: u16) -> String {
    if port == 443 {
        host.to_string()
    } else {
        format!("{host}:{port}")
    }
}

/// Validates a client-supplied push URL. An empty `allowed` list accepts any public https host on
/// port 443; a non-empty list must contain the host (or `host:port` for other ports).
pub fn validate_push_url(url: &str, allowed: &[String]) -> Result<(), SsrfError> {
    checked(url, allowed).map(|_| ())
}

/// [`validate_push_url`] returning the parsed URL.
pub fn checked(url: &str, allowed: &[String]) -> Result<PushUrl, SsrfError> {
    let parsed = parse(url)?;
    let key = parsed.authority();
    let listed = allowed.iter().any(|entry| normalize_entry(entry) == key);
    if listed || (allowed.is_empty() && parsed.port == 443) {
        Ok(parsed)
    } else {
        Err(SsrfError::NotAllowListed)
    }
}

/// Validates one `pushAllowedHosts` entry (`host` or `host:port`) and returns its normalized key.
pub fn allow_entry_key(entry: &str) -> Result<String, SsrfError> {
    let parsed = parse(&format!("https://{entry}/"))?;
    let key = parsed.authority();
    if normalize_entry(entry) == key {
        Ok(key)
    } else {
        Err(SsrfError::BadHost)
    }
}

fn normalize_entry(entry: &str) -> String {
    let lower = entry.trim().to_ascii_lowercase();
    match lower.strip_suffix(":443") {
        Some(host) => host.to_string(),
        None => lower,
    }
}

fn parse(url: &str) -> Result<PushUrl, SsrfError> {
    if url.is_empty() {
        return Err(SsrfError::Empty);
    }
    if url.len() > MAX_URL_LEN {
        return Err(SsrfError::TooLong);
    }
    if url.bytes().any(|b| !(0x21..=0x7e).contains(&b) || b == b'\\' || b == b'#') {
        return Err(SsrfError::BadCharacter);
    }
    const SCHEME: &str = "https://";
    if url.len() < SCHEME.len() || !url[..SCHEME.len()].eq_ignore_ascii_case(SCHEME) {
        return Err(SsrfError::NotHttps);
    }
    let rest = &url[SCHEME.len()..];
    let split = rest.find(['/', '?']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(split);
    let path = if tail.starts_with('/') { tail.to_string() } else { format!("/{tail}") };
    if authority.contains('@') {
        return Err(SsrfError::Userinfo);
    }
    let (host, port) = split_host_port(authority)?;
    Ok(PushUrl { host, port, path })
}

fn split_host_port(authority: &str) -> Result<(String, u16), SsrfError> {
    if let Some(bracketed) = authority.strip_prefix('[') {
        let close = bracketed.find(']').ok_or(SsrfError::BadHost)?;
        let literal = &bracketed[..close];
        let port = parse_port(&bracketed[close + 1..])?;
        let addr: Ipv6Addr = literal.parse().map_err(|_| SsrfError::BadHost)?;
        if blocked_v6(addr) {
            return Err(SsrfError::BlockedAddress);
        }
        return Ok((format!("[{}]", literal.to_ascii_lowercase()), port));
    }
    let (host, port) = match authority.rfind(':') {
        Some(i) => (&authority[..i], parse_port(&authority[i..])?),
        None => (authority, 443),
    };
    let host = host.to_ascii_lowercase();
    check_name_or_v4(&host)?;
    Ok((host, port))
}

/// `suffix` is empty or `:digits`.
fn parse_port(suffix: &str) -> Result<u16, SsrfError> {
    if suffix.is_empty() {
        return Ok(443);
    }
    let digits = suffix.strip_prefix(':').ok_or(SsrfError::BadHost)?;
    if digits.is_empty() || digits.len() > 5 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(SsrfError::BadPort);
    }
    match digits.parse::<u16>() {
        Ok(0) | Err(_) => Err(SsrfError::BadPort),
        Ok(port) => Ok(port),
    }
}

const LOCAL_SUFFIXES: [&str; 5] = [".localhost", ".local", ".internal", ".localdomain", ".home.arpa"];

fn check_name_or_v4(host: &str) -> Result<(), SsrfError> {
    if host.is_empty() || host.len() > 253 || host.contains(':') {
        return Err(SsrfError::BadHost);
    }
    let last = host.rsplit('.').next().unwrap_or(host);
    let numeric = !last.is_empty() && last.bytes().all(|b| b.is_ascii_digit());
    if numeric || last.starts_with("0x") {
        // Only a canonical dotted quad is accepted; every other numeric spelling is refused so
        // that decimal, octal, hex and short forms cannot smuggle a private address.
        return match host.parse::<Ipv4Addr>() {
            Ok(addr) if addr.to_string() == host && !blocked_v4(addr) => Ok(()),
            Ok(_) => Err(SsrfError::BlockedAddress),
            Err(_) if host.bytes().all(|b| b.is_ascii_hexdigit() || b == b'.' || b == b'x') => {
                Err(SsrfError::BlockedAddress)
            }
            Err(_) => Err(SsrfError::BadHost),
        };
    }
    let mut labels = 0;
    for label in host.split('.') {
        labels += 1;
        let bytes = label.as_bytes();
        let valid = !bytes.is_empty()
            && bytes.len() <= 63
            && bytes.iter().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
            && bytes[0] != b'-'
            && bytes[bytes.len() - 1] != b'-';
        if !valid {
            return Err(SsrfError::BadHost);
        }
    }
    if labels < 2 {
        return Err(SsrfError::BadHost);
    }
    if host == "localhost"
        || host == "metadata.google.internal"
        || LOCAL_SUFFIXES.iter().any(|suffix| host.ends_with(suffix))
    {
        return Err(SsrfError::BlockedAddress);
    }
    Ok(())
}

fn blocked_v4(addr: Ipv4Addr) -> bool {
    let [a, b, c, _] = addr.octets();
    a == 0                                    // "this network", incl. unspecified
        || a == 10                            // private
        || (a == 100 && (64..128).contains(&b)) // CGNAT
        || a == 127                           // loopback
        || (a == 169 && b == 254)             // link-local, cloud metadata
        || (a == 172 && (16..32).contains(&b)) // private
        || (a == 192 && b == 0 && (c == 0 || c == 2)) // IETF protocol, TEST-NET-1
        || (a == 192 && b == 168)             // private
        || (a == 198 && (b == 18 || b == 19)) // benchmarking
        || (a == 198 && b == 51 && c == 100)  // TEST-NET-2
        || (a == 203 && b == 0 && c == 113)   // TEST-NET-3
        || a >= 224 // multicast, reserved, broadcast
}

fn blocked_v6(addr: Ipv6Addr) -> bool {
    let seg = addr.segments();
    if let Some(v4) = addr.to_ipv4_mapped() {
        return blocked_v4(v4); // IPv4-mapped ::ffff:0:0/96
    }
    if seg[..4].iter().all(|s| *s == 0) && seg[4] == 0xffff && seg[5] == 0 {
        return true; // IPv4-translated ::ffff:0:0:0/96 (RFC 2765), never a public destination
    }
    if seg[0] == 0x64 && seg[1] == 0xff9b && seg[2] == 1 {
        return true; // local-use NAT64 64:ff9b:1::/48 (RFC 8215)
    }
    let embedded = |hi: u16, lo: u16| Ipv4Addr::new((hi >> 8) as u8, hi as u8, (lo >> 8) as u8, lo as u8);
    if seg[0] == 0x64 && seg[1] == 0xff9b && seg[2..6].iter().all(|s| *s == 0) {
        return blocked_v4(embedded(seg[6], seg[7])); // NAT64 64:ff9b::/96
    }
    if seg[0] == 0x2002 {
        return blocked_v4(embedded(seg[1], seg[2])); // 6to4
    }
    seg[..6].iter().all(|s| *s == 0) // ::/96: unspecified, loopback, IPv4-compatible
        || (seg[0] & 0xffc0) == 0xfe80 // link-local
        || (seg[0] & 0xffc0) == 0xfec0 // site-local (deprecated)
        || (seg[0] & 0xfe00) == 0xfc00 // unique-local
        || (seg[0] & 0xff00) == 0xff00 // multicast
        || (seg[0] == 0x2001 && seg[1] == 0x0db8) // documentation
        || (seg[0] == 0x2001 && seg[1] == 0) // Teredo
        || (seg[0] == 0x0100 && seg[1..4].iter().all(|s| *s == 0)) // discard-only
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allow(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn ssrf_rejects_loopback_private_linklocal_metadata_http_userinfo_and_ip_literals() {
        let rejected = [
            // Scheme
            "http://hooks.example.com/a2a",
            "ftp://hooks.example.com/a2a",
            "hooks.example.com/a2a",
            "//hooks.example.com/a2a",
            // Userinfo
            "https://user:pass@hooks.example.com/a2a",
            "https://user@hooks.example.com/a2a",
            "https://hooks.example.com@127.0.0.1/a2a",
            // localhost names and single-label hosts
            "https://localhost/a2a",
            "https://LOCALHOST/a2a",
            "https://api.localhost/a2a",
            "https://metadata/computeMetadata",
            "https://metadata.google.internal/computeMetadata",
            "https://hooks.example.com./a2a",
            // IPv4 literals: loopback, private, link-local and metadata, CGNAT, unspecified, multicast
            "https://127.0.0.1/a2a",
            "https://127.10.20.30/a2a",
            "https://10.0.0.1/a2a",
            "https://172.16.0.1/a2a",
            "https://172.31.255.255/a2a",
            "https://192.168.1.1/a2a",
            "https://169.254.169.254/latest/meta-data/",
            "https://169.254.0.1/a2a",
            "https://100.64.0.1/a2a",
            "https://100.127.255.254/a2a",
            "https://0.0.0.0/a2a",
            "https://224.0.0.1/a2a",
            "https://255.255.255.255/a2a",
            // Encoded IPv4 forms (decimal, octal, hex, short)
            "https://2130706433/a2a",
            "https://0177.0.0.1/a2a",
            "https://0x7f.0.0.1/a2a",
            "https://0x7f000001/a2a",
            "https://127.1/a2a",
            "https://0251.0376.0251.0376/a2a",
            "https://08.8.8.8/a2a",
            "https://1.2.3.999/a2a",
            // IPv6 literals
            "https://[::1]/a2a",
            "https://[::]/a2a",
            "https://[fe80::1]/a2a",
            "https://[fc00::1]/a2a",
            "https://[fd12:3456::1]/a2a",
            "https://[ff02::1]/a2a",
            "https://[::ffff:127.0.0.1]/a2a",
            "https://[::ffff:169.254.169.254]/a2a",
            "https://[::ffff:a9fe:a9fe]/a2a",
            "https://[::ffff:10.0.0.1]/a2a",
            "https://[::127.0.0.1]/a2a",
            "https://[64:ff9b::7f00:1]/a2a",
            // IPv4-translated (::ffff:0:0:0/96) and local-use NAT64 (64:ff9b:1::/48): refused
            // whatever the embedded address.
            "https://[::ffff:0:7f00:1]/a2a",
            "https://[::ffff:0:808:808]/a2a",
            "https://[64:ff9b:1::7f00:1]/a2a",
            "https://[64:ff9b:1::808:808]/a2a",
            "https://[64:ff9b:1:ffff::1]/a2a",
            "https://[fe80::1%25eth0]/a2a",
            "https://::1/a2a",
            // Malformed or hostile
            "",
            "https://",
            "https:///a2a",
            "https://:443/a2a",
            "https://hooks.example.com:0/a2a",
            "https://hooks.example.com:99999/a2a",
            "https://hooks.example.com:/a2a",
            "https://hooks.example.com:abc/a2a",
            "https://hooks.example.com/a2a\r\nX-Injected: 1",
            "https://hooks.example.com/a\tb",
            "https://hooks.example.com/a b",
            "https://hooks.example.com\\@127.0.0.1/a2a",
            "https://hooks.exa_mple.com/a2a",
            "https://-hooks.example.com/a2a",
            "https://hooks.example.com/a2a#frag",
            "https://h\u{f6}oks.example.com/a2a",
        ];
        for url in rejected {
            assert!(validate_push_url(url, &[]).is_err(), "should reject {url:?}");
        }
        let long = format!("https://hooks.example.com/{}", "a".repeat(2100));
        assert!(validate_push_url(&long, &[]).is_err(), "over-long url");

        // Allow-listing never unlocks an IP literal in a blocked range.
        assert!(validate_push_url("https://127.0.0.1/a2a", &allow(&["127.0.0.1"])).is_err());
        assert!(validate_push_url("https://localhost/a2a", &allow(&["localhost"])).is_err());

        let accepted = [
            "https://hooks.example.com/a2a",
            "https://hooks.example.com",
            "https://HOOKS.Example.COM/a2a?x=1&y=2",
            "https://hooks.example.com:443/a2a",
            "https://8.8.8.8/a2a",
            "https://[2606:4700:4700::1111]/a2a",
        ];
        for url in accepted {
            assert_eq!(validate_push_url(url, &[]), Ok(()), "should accept {url:?}");
        }
    }

    #[test]
    fn allowlist_enforced() {
        let list = allow(&["hooks.example.com", "alt.example.com:8443"]);
        assert_eq!(validate_push_url("https://hooks.example.com/a2a", &list), Ok(()));
        assert_eq!(validate_push_url("https://Hooks.Example.com:443/a2a", &list), Ok(()));
        assert_eq!(validate_push_url("https://alt.example.com:8443/a2a", &list), Ok(()));
        for url in [
            "https://other.example.com/a2a",
            "https://evil.hooks.example.com/a2a",
            "https://hooks.example.com.evil.com/a2a",
            // Non-443 needs the explicit host:port entry.
            "https://hooks.example.com:8443/a2a",
            "https://alt.example.com/a2a",
            "https://alt.example.com:9443/a2a",
        ] {
            assert!(validate_push_url(url, &list).is_err(), "should reject {url:?}");
        }
        // With an empty list a non-443 port is still refused.
        assert!(validate_push_url("https://hooks.example.com:8443/a2a", &[]).is_err());
    }
}
