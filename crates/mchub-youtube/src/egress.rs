//! Egress hardening: SSRF-safe DNS resolution, strict upstream URL validators,
//! and the two shared HTTP clients (InnerTube JSON and googlevideo media).
//!
//! Note: reqwest only consults the resolver for hostnames. Every validator in
//! this module therefore rejects IP-literal hosts, so a URL can never bypass
//! [`FilteringResolver`].

use crate::error::YouTubeError;
use regex::Regex;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::redirect;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use url::{Host, Url};

/// Which IP family outbound YouTube traffic may use.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum EgressFamily {
    #[default]
    Ipv4,
    Ipv6,
    Any,
}

impl EgressFamily {
    /// Parse `TUBE_EGRESS_FAMILY` (`ipv4` | `ipv6` | `any`); unknown = `Ipv4`.
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "ipv6" | "v6" | "6" => Self::Ipv6,
            "any" | "dual" | "both" => Self::Any,
            _ => Self::Ipv4,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ipv4 => "ipv4",
            Self::Ipv6 => "ipv6",
            Self::Any => "any",
        }
    }

    /// Whether an address of this family may be dialled.
    pub fn permits(self, ip: &IpAddr) -> bool {
        match self {
            Self::Ipv4 => ip.is_ipv4(),
            Self::Ipv6 => ip.is_ipv6(),
            Self::Any => true,
        }
    }

    /// Local bind address pin (`0.0.0.0` / `::`), `None` for `Any`.
    pub fn local_address(self) -> Option<IpAddr> {
        match self {
            Self::Ipv4 => Some(IpAddr::V4(Ipv4Addr::UNSPECIFIED)),
            Self::Ipv6 => Some(IpAddr::V6(Ipv6Addr::UNSPECIFIED)),
            Self::Any => None,
        }
    }
}

/// True for any address outbound YouTube traffic must never reach.
pub fn is_forbidden_ip(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_forbidden_v4(v4),
        IpAddr::V6(v6) => is_forbidden_v6(v6),
    }
}

fn is_forbidden_v4(ip: &Ipv4Addr) -> bool {
    let o = ip.octets();
    ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
        || ip.is_documentation()
        // 0.0.0.0/8 "this network"
        || o[0] == 0
        // 100.64.0.0/10 CGNAT
        || (o[0] == 100 && (o[1] & 0xC0) == 64)
        // 192.0.0.0/24 IETF protocol assignments
        || (o[0] == 192 && o[1] == 0 && o[2] == 0)
        // 198.18.0.0/15 benchmarking
        || (o[0] == 198 && (o[1] & 0xFE) == 18)
        // 240.0.0.0/4 reserved
        || o[0] >= 240
}

fn is_forbidden_v6(ip: &Ipv6Addr) -> bool {
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return is_forbidden_v4(&mapped);
    }
    let seg = ip.segments();
    ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_multicast()
        // fe80::/10 link-local
        || (seg[0] & 0xffc0) == 0xfe80
        // fec0::/10 deprecated site-local
        || (seg[0] & 0xffc0) == 0xfec0
        // fc00::/7 unique local
        || (seg[0] & 0xfe00) == 0xfc00
        // 2001:db8::/32 documentation
        || (seg[0] == 0x2001 && seg[1] == 0x0db8)
        // 64:ff9b::/96 well-known NAT64 prefix (RFC 6052)
        || (seg[0] == 0x0064
            && seg[1] == 0xff9b
            && seg[2] == 0
            && seg[3] == 0
            && seg[4] == 0
            && seg[5] == 0)
        // 64:ff9b:1::/48 local-use NAT64
        || (seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2] == 0x0001)
        // 2002::/16 6to4 IPv4 translation prefix
        || seg[0] == 0x2002
        // ::/96 IPv4-compatible (deprecated) addresses
        || (seg[0..6].iter().all(|s| *s == 0))
}

/// DNS resolver that drops forbidden addresses and addresses of the wrong family.
#[derive(Clone, Copy, Debug)]
pub struct FilteringResolver {
    family: EgressFamily,
}

impl FilteringResolver {
    pub fn new(family: EgressFamily) -> Self {
        Self { family }
    }

    pub fn family(&self) -> EgressFamily {
        self.family
    }

    /// Filter a resolved address list (exposed for tests and the probe).
    pub fn filter_addrs(&self, addrs: impl IntoIterator<Item = SocketAddr>) -> Vec<SocketAddr> {
        addrs
            .into_iter()
            .filter(|a| self.family.permits(&a.ip()) && !is_forbidden_ip(&a.ip()))
            .collect()
    }

    /// Resolve a hostname with filtering applied.
    pub async fn lookup(&self, host: &str) -> Result<Vec<SocketAddr>, YouTubeError> {
        let resolved = tokio::net::lookup_host((host, 0))
            .await
            .map_err(|e| YouTubeError::Network(format!("dns lookup for {host} failed: {e}")))?;
        let permitted = self.filter_addrs(resolved);
        if permitted.is_empty() {
            return Err(YouTubeError::InvalidUpstreamUrl(format!(
                "{host} resolved to no permitted {} public addresses",
                self.family.as_str()
            )));
        }
        Ok(permitted)
    }
}

impl Resolve for FilteringResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let this = *self;
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addrs = this
                .lookup(&host)
                .await
                .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { Box::new(e) })?;
            let iter: Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

/// Finds no host at all.
struct NoHosts;

impl Resolve for NoHosts {
    fn resolve(&self, name: Name) -> Resolving {
        let refusal = format!("{} is out of reach", name.as_str());
        Box::pin(async move { Err(refusal.into()) })
    }
}

fn googlevideo_host_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?:[a-z0-9-]{1,63}\.)+googlevideo\.com$").expect("static regex")
    })
}

fn invalid(reason: impl Into<String>) -> YouTubeError {
    YouTubeError::InvalidUpstreamUrl(reason.into())
}

/// Shared structural checks: https, DNS hostname (no IP literal), no explicit
/// port, no userinfo, no fragment, lowercase host of at most 253 chars.
fn parse_strict_https(raw: &str) -> Result<Url, YouTubeError> {
    if raw.len() > 8192 {
        return Err(invalid("url longer than 8192 bytes"));
    }
    if raw
        .bytes()
        .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return Err(invalid("url contains whitespace or control characters"));
    }
    // A raw check before parsing: the URL parser lowercases hosts, but we
    // require upstream-provided hosts to already be canonical.
    let after_scheme = raw
        .strip_prefix("https://")
        .ok_or_else(|| invalid("scheme must be https"))?;
    let authority_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];
    if authority.contains('@') {
        return Err(invalid("userinfo is not allowed"));
    }
    if authority.contains(':') {
        return Err(invalid("explicit port is not allowed"));
    }
    if authority.bytes().any(|b| b.is_ascii_uppercase()) {
        return Err(invalid("host must be lowercase"));
    }
    let url = Url::parse(raw).map_err(|e| invalid(format!("unparseable url: {e}")))?;
    if url.scheme() != "https" {
        return Err(invalid("scheme must be https"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(invalid("userinfo is not allowed"));
    }
    if url.port().is_some() {
        return Err(invalid("explicit port is not allowed"));
    }
    if url.fragment().is_some() {
        return Err(invalid("fragment is not allowed"));
    }
    match url.host() {
        Some(Host::Domain(domain)) => {
            if domain.len() > 253 {
                return Err(invalid("host longer than 253 chars"));
            }
        }
        Some(Host::Ipv4(_)) | Some(Host::Ipv6(_)) => {
            return Err(invalid("ip-literal hosts are not allowed"))
        }
        None => return Err(invalid("missing host")),
    }
    Ok(url)
}

fn host_of(url: &Url) -> &str {
    url.host_str().unwrap_or_default()
}

/// Validate a direct media URL: `https://<label>.googlevideo.com/videoplayback?...`.
pub fn validate_googlevideo_url(raw: &str) -> Result<Url, YouTubeError> {
    let url = parse_strict_https(raw)?;
    if !googlevideo_host_re().is_match(host_of(&url)) {
        return Err(invalid(format!(
            "host {} is not *.googlevideo.com",
            host_of(&url)
        )));
    }
    if url.path() != "/videoplayback" {
        return Err(invalid("path must be exactly /videoplayback"));
    }
    Ok(url)
}

/// Validate an HLS manifest / playlist / segment URL on `*.googlevideo.com`.
pub fn validate_hls_manifest_url(raw: &str) -> Result<Url, YouTubeError> {
    let url = parse_strict_https(raw)?;
    let host = host_of(&url);
    if host != "manifest.googlevideo.com" && !googlevideo_host_re().is_match(host) {
        return Err(invalid(format!("host {host} is not *.googlevideo.com")));
    }
    Ok(url)
}

/// Hosts allowed for thumbnails, avatars, banners, album art, and storyboard sheets.
pub const YT_IMAGE_HOSTS: [&str; 5] = [
    "i.ytimg.com",
    "yt3.ggpht.com",
    "yt3.googleusercontent.com",
    "lh3.googleusercontent.com",
    "i9.ytimg.com",
];

/// Validate a YouTube image URL against the image host allowlist.
pub fn validate_yt_image_url(raw: &str) -> Result<Url, YouTubeError> {
    let url = parse_strict_https(raw)?;
    if !YT_IMAGE_HOSTS.contains(&host_of(&url)) {
        return Err(invalid(format!(
            "image host {} is not allowlisted",
            host_of(&url)
        )));
    }
    Ok(url)
}

/// Validate a caption (`/api/timedtext`) URL on `www.youtube.com`.
pub fn validate_caption_url(raw: &str) -> Result<Url, YouTubeError> {
    let url = parse_strict_https(raw)?;
    if !matches!(
        host_of(&url),
        "www.youtube.com" | "youtube.com" | "m.youtube.com"
    ) {
        return Err(invalid(format!(
            "caption host {} is not youtube.com",
            host_of(&url)
        )));
    }
    if url.path() != "/api/timedtext" {
        return Err(invalid("caption path must be /api/timedtext"));
    }
    Ok(url)
}

/// Normalise an upstream thumbnail reference (`//i.ytimg.com/...`, `http://`)
/// into a validated `https` URL, or `None` if it is not an allowlisted image.
pub fn normalize_image_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let candidate = if let Some(rest) = trimmed.strip_prefix("//") {
        format!("https://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        format!("https://{rest}")
    } else {
        trimmed.to_string()
    };
    // Legacy numbered thumbnail hosts (i1..i4.ytimg.com) all serve the same content.
    let candidate = regex_numbered_ytimg()
        .replace(&candidate, "https://i.ytimg.com/")
        .into_owned();
    validate_yt_image_url(&candidate).ok().map(String::from)
}

fn regex_numbered_ytimg() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^https://i[0-8]\.ytimg\.com/").expect("static regex"))
}

/// Shared builder bits: filtering resolver + local address pin.
fn base_builder(family: EgressFamily) -> reqwest::ClientBuilder {
    let mut builder = reqwest::Client::builder()
        .dns_resolver(Arc::new(FilteringResolver::new(family)))
        .use_rustls_tls()
        .http1_only()
        .https_only(true);
    if let Some(addr) = family.local_address() {
        builder = builder.local_address(addr);
    }
    builder
}

/// HTTP client for InnerTube JSON calls, player JS, RSS, and captions.
pub fn build_innertube_client(family: EgressFamily) -> Result<reqwest::Client, YouTubeError> {
    base_builder(family)
        .timeout(Duration::from_secs(15))
        .connect_timeout(Duration::from_secs(10))
        .pool_idle_timeout(Duration::from_secs(90))
        .pool_max_idle_per_host(8)
        .tcp_keepalive(Duration::from_secs(30))
        .redirect(redirect::Policy::none())
        .build()
        .map_err(|e| YouTubeError::Network(format!("build innertube client: {e}")))
}

/// Maximum redirect hops followed by the media client.
pub const MEDIA_MAX_REDIRECTS: usize = 3;

/// Redirect decision used by the media client (exposed for tests).
pub fn media_redirect_allowed(target: &str, hops_so_far: usize) -> Result<(), YouTubeError> {
    if hops_so_far > MEDIA_MAX_REDIRECTS {
        return Err(invalid(format!(
            "more than {MEDIA_MAX_REDIRECTS} media redirects"
        )));
    }
    if validate_googlevideo_url(target).is_ok() || validate_hls_manifest_url(target).is_ok() {
        Ok(())
    } else {
        Err(invalid(
            "media redirect target is not an allowed googlevideo url",
        ))
    }
}

/// Redirects a googlevideo client may follow.
fn googlevideo_redirects() -> redirect::Policy {
    redirect::Policy::custom(|attempt| {
        let hops = attempt.previous().len();
        match media_redirect_allowed(attempt.url().as_str(), hops) {
            Ok(()) => attempt.follow(),
            Err(err) => attempt.error(err),
        }
    })
}

/// HTTP client for googlevideo media traffic. No total timeout (long
/// range reads), no transparent decompression (bytes are relayed verbatim).
pub fn build_media_client(family: EgressFamily) -> Result<reqwest::Client, YouTubeError> {
    base_builder(family)
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(20))
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .pool_idle_timeout(Duration::from_secs(90))
        .pool_max_idle_per_host(8)
        .tcp_keepalive(Duration::from_secs(30))
        .redirect(googlevideo_redirects())
        .build()
        .map_err(|e| YouTubeError::Network(format!("build media client: {e}")))
}

/// HTTP client for HLS playlists: like the media client, but compressed. A
/// live playlist is ~880 KB of nearly identical URLs and 10 KB as gzip.
pub fn build_playlist_client(family: EgressFamily) -> Result<reqwest::Client, YouTubeError> {
    base_builder(family)
        .timeout(Duration::from_secs(15))
        .connect_timeout(Duration::from_secs(10))
        .pool_idle_timeout(Duration::from_secs(90))
        .pool_max_idle_per_host(8)
        .tcp_keepalive(Duration::from_secs(30))
        .redirect(googlevideo_redirects())
        .build()
        .map_err(|e| YouTubeError::Network(format!("build playlist client: {e}")))
}

/// A client that reaches nothing, for engines with a scripted YouTube.
pub fn build_offline_client() -> Result<reqwest::Client, YouTubeError> {
    reqwest::Client::builder()
        .dns_resolver(Arc::new(NoHosts))
        .https_only(true)
        .no_proxy()
        .build()
        .map_err(|e| YouTubeError::Network(format!("build offline client: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn forbidden_ranges() {
        for bad in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "100.64.0.1",
            "100.127.255.254",
            "169.254.169.254",
            "0.0.0.0",
            "224.0.0.1",
            "255.255.255.255",
            "::1",
            "::",
            "fe80::1",
            "fc00::1",
            "fd12:3456::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:169.254.169.254",
            "::ffff:100.64.1.1",
        ] {
            assert!(is_forbidden_ip(&ip(bad)), "{bad} should be forbidden");
        }
        for good in [
            "142.250.80.46",
            "100.128.0.1",
            "172.32.0.1",
            "2607:f8b0:4005:80b::200e",
            "::ffff:142.250.80.46",
        ] {
            assert!(!is_forbidden_ip(&ip(good)), "{good} should be allowed");
        }
    }

    #[test]
    fn resolver_filters_by_family() {
        let addrs = vec![
            SocketAddr::new(ip("142.250.80.46"), 443),
            SocketAddr::new(ip("2607:f8b0:4005:80b::200e"), 443),
            SocketAddr::new(ip("10.0.0.1"), 443),
            SocketAddr::new(ip("fd00::1"), 443),
        ];
        let v4 = FilteringResolver::new(EgressFamily::Ipv4).filter_addrs(addrs.clone());
        assert_eq!(v4, vec![SocketAddr::new(ip("142.250.80.46"), 443)]);
        let v6 = FilteringResolver::new(EgressFamily::Ipv6).filter_addrs(addrs.clone());
        assert_eq!(
            v6,
            vec![SocketAddr::new(ip("2607:f8b0:4005:80b::200e"), 443)]
        );
        let any = FilteringResolver::new(EgressFamily::Any).filter_addrs(addrs);
        assert_eq!(any.len(), 2);
    }

    #[test]
    fn family_parse_and_pin() {
        assert_eq!(EgressFamily::parse("IPv6"), EgressFamily::Ipv6);
        assert_eq!(EgressFamily::parse("any"), EgressFamily::Any);
        assert_eq!(EgressFamily::parse("junk"), EgressFamily::Ipv4);
        assert_eq!(EgressFamily::Ipv4.local_address(), Some(ip("0.0.0.0")));
        assert_eq!(EgressFamily::Ipv6.local_address(), Some(ip("::")));
        assert_eq!(EgressFamily::Any.local_address(), None);
    }

    #[test]
    fn googlevideo_validator() {
        let ok = "https://rr3---sn-a5mekn6s.googlevideo.com/videoplayback?expire=1&itag=140&sig=AB";
        assert!(validate_googlevideo_url(ok).is_ok());
        for bad in [
            "http://rr3---sn-a5mekn6s.googlevideo.com/videoplayback?x=1",
            "https://rr3---sn-a5mekn6s.googlevideo.com:443/videoplayback",
            "https://user@rr3---sn-a5mekn6s.googlevideo.com/videoplayback",
            "https://rr3---sn-a5mekn6s.googlevideo.com/videoplayback#frag",
            "https://rr3---sn-a5mekn6s.googlevideo.com/videoplayback/extra",
            "https://rr3---sn-a5mekn6s.googlevideo.com/other",
            "https://googlevideo.com/videoplayback",
            "https://evil.com/videoplayback?.googlevideo.com",
            "https://rr3.googlevideo.com.evil.com/videoplayback",
            "https://RR3.googlevideo.com/videoplayback",
            "https://142.250.80.46/videoplayback",
            "https://rr3_x.googlevideo.com/videoplayback",
            "https://rr3.googlevideo.com/videoplayback?a=1 b",
        ] {
            assert!(
                validate_googlevideo_url(bad).is_err(),
                "{bad} should be rejected"
            );
        }
        let long_label = format!("https://{}.googlevideo.com/videoplayback", "a".repeat(64));
        assert!(validate_googlevideo_url(&long_label).is_err());
        let long_host = format!(
            "https://{}googlevideo.com/videoplayback",
            "abcdefghi.".repeat(25)
        );
        assert!(validate_googlevideo_url(&long_host).is_err());
    }

    #[test]
    fn hls_and_image_and_caption_validators() {
        assert!(validate_hls_manifest_url(
            "https://manifest.googlevideo.com/api/manifest/hls_variant/expire/1/file/index.m3u8"
        )
        .is_ok());
        assert!(validate_hls_manifest_url(
            "https://rr1---sn-x.googlevideo.com/videoplayback/id/abc/itag/96/file/seg.ts"
        )
        .is_ok());
        assert!(validate_hls_manifest_url("https://manifest.googlevideo.com:8443/api").is_err());
        assert!(validate_hls_manifest_url("https://manifest.youtube.com/api").is_err());

        assert!(validate_yt_image_url("https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg").is_ok());
        assert!(validate_yt_image_url("https://yt3.ggpht.com/abc=s88").is_ok());
        assert!(validate_yt_image_url("https://yt3.googleusercontent.com/abc").is_ok());
        assert!(
            validate_yt_image_url("https://lh3.googleusercontent.com/abc=w544-h544-l90-rj").is_ok()
        );
        assert!(validate_yt_image_url("https://i9.ytimg.com/sb/x/storyboard3_L1/M0.jpg").is_ok());
        assert!(validate_yt_image_url("https://img.youtube.com/vi/x/0.jpg").is_err());
        assert!(validate_yt_image_url("http://i.ytimg.com/vi/x/0.jpg").is_err());
        assert!(validate_yt_image_url("http://lh3.googleusercontent.com/abc").is_err());
        assert!(validate_yt_image_url("https://lh3.googleusercontent.com:443/abc").is_err());
        assert!(
            validate_yt_image_url("https://lh3.googleusercontent.com.evil.example/abc").is_err()
        );
        assert!(validate_yt_image_url("https://lh4.googleusercontent.com/abc").is_err());

        assert!(validate_caption_url("https://www.youtube.com/api/timedtext?v=x&lang=en").is_ok());
        assert!(validate_caption_url("https://www.youtube.com/watch?v=x").is_err());

        assert_eq!(
            normalize_image_url("//i.ytimg.com/vi/x/hq.jpg").as_deref(),
            Some("https://i.ytimg.com/vi/x/hq.jpg")
        );
        assert_eq!(
            normalize_image_url("//lh3.googleusercontent.com/art=w120-h120-l90-rj").as_deref(),
            Some("https://lh3.googleusercontent.com/art=w120-h120-l90-rj")
        );
        assert_eq!(
            normalize_image_url("http://lh3.googleusercontent.com/art=w544-h544-l90-rj").as_deref(),
            Some("https://lh3.googleusercontent.com/art=w544-h544-l90-rj")
        );
        assert_eq!(
            normalize_image_url("https://i3.ytimg.com/vi/x/hqdefault.jpg").as_deref(),
            Some("https://i.ytimg.com/vi/x/hqdefault.jpg")
        );
        assert_eq!(normalize_image_url("https://evil.example/x.jpg"), None);
    }

    #[test]
    fn media_redirect_policy() {
        let gv = "https://rr1---sn-x.googlevideo.com/videoplayback?x=1";
        assert!(media_redirect_allowed(gv, 1).is_ok());
        assert!(media_redirect_allowed(gv, 3).is_ok());
        assert!(media_redirect_allowed(gv, 4).is_err());
        assert!(media_redirect_allowed("https://evil.com/videoplayback", 1).is_err());
    }

    #[test]
    fn forbidden_v6_blocks_6to4_and_nat64() {
        assert!(is_forbidden_ip(&ip("2002:0a00:0001::1")));
        assert!(is_forbidden_ip(&ip("64:ff9b::127.0.0.1")));
        assert!(is_forbidden_ip(&ip("64:ff9b:1::1")));
        assert!(!is_forbidden_ip(&ip("2607:f8b0:4005:80b::200e")));
    }

    #[tokio::test]
    async fn clients_build_for_every_family() {
        for family in [EgressFamily::Ipv4, EgressFamily::Ipv6, EgressFamily::Any] {
            assert!(build_innertube_client(family).is_ok());
            assert!(build_media_client(family).is_ok());
        }
    }
}
